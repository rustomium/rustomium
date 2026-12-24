//! Lowers a [`DisplayList`] to a small set of raster operations shared by the
//! GPU (Vello) and CPU (Vello CPU) backends, so both paths draw the same thing.

use std::cmp::Ordering;

use vello::kurbo::{self, BezPath, Cap, Join, Shape as _, Stroke};
use vello::peniko::{self, Color as PColor, ColorStop, Extend, Fill, Gradient, Mix};

use crate::display_list::{
    BlendMode, Border, BoxShadow, Brush, DisplayItem, DisplayList, FillRule, GlyphRun,
    GradientKind, ImageSmoothing, LineCap, LineJoin, ListBounds, Shape, StrokeStyle,
};
use crate::geom::{Affine, Color, CornerRadii, Point, Rect, Vec2};
use crate::image::Image;
use crate::path::{Path, PathEl};
use crate::scroll::{ScrollerGroup, ScrollerOffsets};
use crate::sticky::StickyConstraint;

/// Raster operations implemented by each backend. All geometry is in the
/// local coordinate space mapped to device pixels by `transform`.
pub(crate) trait Backend {
    fn fill(&mut self, path: &BezPath, rule: Fill, brush: &peniko::Brush, transform: kurbo::Affine);
    fn stroke(
        &mut self,
        path: &BezPath,
        stroke: &Stroke,
        brush: &peniko::Brush,
        transform: kurbo::Affine,
    );
    /// Paints `color` with the coverage of a blurred rounded rectangle, restricted to `area`.
    /// With `invert`, the inverse coverage is painted (inset shadows).
    #[allow(clippy::too_many_arguments)]
    fn blurred_rounded_rect(
        &mut self,
        area: &BezPath,
        rect: kurbo::Rect,
        radius: f64,
        std_dev: f64,
        color: PColor,
        invert: bool,
        transform: kurbo::Affine,
    );
    fn glyphs(&mut self, run: &GlyphRun, brush: &peniko::Brush, transform: kurbo::Affine);
    /// Draws `image` with its pixel grid mapped by `transform`.
    fn image(&mut self, image: &Image, transform: kurbo::Affine);
    /// Fills `area` with `image`, repeated along the axes flagged in
    /// `repeat` (padded otherwise); `brush` maps the image's pixel grid into
    /// the local space of `area`.
    #[allow(clippy::too_many_arguments)]
    fn image_pattern(
        &mut self,
        image: &Image,
        area: &BezPath,
        brush: kurbo::Affine,
        repeat: (bool, bool),
        smoothing: ImageSmoothing,
        transform: kurbo::Affine,
    );
    /// Fills `area` with a video frame `image` (padded at its edges);
    /// `brush` maps the image's pixel grid into the local space of `area`.
    /// Like [`Backend::image_pattern`], but the image changes every frame
    /// (backends must not keep it).
    fn video(
        &mut self,
        image: &Image,
        area: &BezPath,
        brush: kurbo::Affine,
        smoothing: ImageSmoothing,
        transform: kurbo::Affine,
    );
    /// Starts a destination-in (alpha mask) layer clipped to `clip`.
    fn push_mask_layer(&mut self, clip: &BezPath, transform: kurbo::Affine);
    fn push_layer(&mut self, clip: &BezPath, rule: Fill, opacity: f32, transform: kurbo::Affine);
    /// Starts a layer clipped to `clip` that is blended with what is under
    /// it with `mode` when popped.
    fn push_blend_layer(
        &mut self,
        clip: &BezPath,
        mode: peniko::BlendMode,
        transform: kurbo::Affine,
    );
    fn pop_layer(&mut self);
}

/// An open push, with the visible area (device space) to restore at its
/// `Pop`.
enum Frame<'a> {
    Transform(kurbo::Affine),
    /// A scroll offset, sticky, fixed or scroller group: the transform
    /// and sticky context to restore.
    Sticky(kurbo::Affine, StickyCx<'a>),
    /// An isolating layer, with the visible and drawn areas to restore.
    Layer(Views, Scope),
    /// A clip (see [`Layers`]).
    Clip(Views),
    /// A group that needs no layer (an opaque group, a clip covering the
    /// visible area).
    Plain(Views),
}

/// The device areas an item is encoded for: `view`, the target (narrowed
/// by the clips around the item), decides the shape of the scene (layer
/// sizes, clips left out); `cull`, the part of it being drawn (all of it,
/// or a damaged region), only which items are left out. A region drawn
/// with a smaller `cull` gets the same layers as a whole frame, so its
/// pixels match.
#[derive(Clone, Copy, Debug)]
struct Views {
    view: kurbo::Rect,
    cull: kurbo::Rect,
}

impl Views {
    fn narrow(self, clip: kurbo::Rect, transform: kurbo::Affine) -> Views {
        Views {
            view: narrow(self.view, clip, transform),
            cull: narrow(self.cull, clip, transform),
        }
    }
}

/// A clip around the items being encoded.
struct OpenClip {
    path: BezPath,
    rule: Fill,
    transform: kurbo::Affine,
    /// The clip's shape, if a rectangle.
    rect: Option<kurbo::Rect>,
}

/// What an isolating layer restores when it ends (see [`Layers`]).
struct Scope {
    base: usize,
    open: usize,
    /// Layers of clips inside the layer itself.
    clips: usize,
}

/// The backend and the layers open in it. A clip is drawn in a layer of
/// its own, but does not isolate (Compositing and Blending 1 §3.2): a blend
/// group inside clips is drawn next to their layers, not in them, clipped
/// by them inside its own layer. The layers of the clips end before it and
/// start again when something else is drawn in them, so the cost is that of
/// the items plus the clips around each blend group.
struct Layers<'b, B: Backend> {
    backend: &'b mut B,
    /// The clips around the current item, innermost last.
    clips: Vec<OpenClip>,
    /// The first of `clips` inside the innermost isolating layer.
    base: usize,
    /// `clips[..open]` have their layer (those before `base` as the
    /// isolating layers around left them).
    open: usize,
}

impl<'b, B: Backend> Layers<'b, B> {
    fn new(backend: &'b mut B) -> Self {
        Layers {
            backend,
            clips: Vec::new(),
            base: 0,
            open: 0,
        }
    }

    /// The backend, to draw inside all the clips.
    fn draw(&mut self) -> &mut B {
        for c in &self.clips[self.open..] {
            self.backend.push_layer(&c.path, c.rule, 1.0, c.transform);
        }
        self.open = self.clips.len();
        self.backend
    }

    fn pop_clip(&mut self) {
        if self.open == self.clips.len() {
            self.backend.pop_layer();
            self.open -= 1;
        }
        self.clips.pop();
    }

    /// Whether clips have layers that a blend group would end.
    fn clipping(&self) -> bool {
        self.open > self.base
    }

    /// Ends the layers of the clips a blend group here does not blend in.
    fn leave_clips(&mut self) {
        while self.clipping() {
            self.backend.pop_layer();
            self.open -= 1;
        }
    }

    fn enter(&mut self, clips: usize) -> Scope {
        let scope = Scope {
            base: self.base,
            open: self.open,
            clips,
        };
        self.base = self.clips.len();
        self.open = self.base;
        scope
    }

    /// Starts an isolating layer inside the clips.
    fn isolate(&mut self, push: impl FnOnce(&mut B)) -> Scope {
        push(self.draw());
        self.enter(0)
    }

    /// Starts a blend group drawing in `bounds` (device space).
    fn blend(&mut self, bounds: kurbo::Rect, mode: peniko::BlendMode) -> Scope {
        self.leave_clips();
        self.backend
            .push_blend_layer(&bounds.to_path(0.1), mode, kurbo::Affine::IDENTITY);
        let mut clips = 0;
        for c in &self.clips[self.base..] {
            if !c.rect.is_some_and(|r| covers(r, c.transform, bounds)) {
                self.backend.push_layer(&c.path, c.rule, 1.0, c.transform);
                clips += 1;
            }
        }
        self.enter(clips)
    }

    /// Ends an isolating layer or blend group.
    fn end(&mut self, scope: &Scope) {
        for _ in 0..=scope.clips {
            self.backend.pop_layer();
        }
        self.base = scope.base;
        self.open = scope.open;
    }
}

/// What [`DisplayItem::PushSticky`] and [`DisplayItem::PushFixed`] groups
/// resolve against: the innermost [`DisplayItem::PushScrollOffset`]
/// (`None`: they draw as painted) and how far the enclosing sticky and
/// fixed groups moved; and the offsets [`DisplayItem::PushScroller`]
/// groups are drawn at (the innermost [`DisplayItem::PushScrollerOffsets`]),
/// which sticky groups of scrollers resolve against, with how far the
/// sticky groups inside the innermost scroller group moved.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StickyCx<'a> {
    scroll: Option<Vec2>,
    moved: Vec2,
    scrollers: Option<&'a ScrollerOffsets>,
    scroller_moved: Vec2,
}

impl StickyCx<'_> {
    /// The translation of a scroller group (zero without offsets for it).
    fn scroller_delta(&self, g: &ScrollerGroup) -> Vec2 {
        self.scrollers.map_or(Vec2::ZERO, |o| o.delta(g))
    }

    /// The translation of a sticky group (zero without a scroll offset
    /// for its scroller).
    fn delta(&self, c: &StickyConstraint) -> Vec2 {
        match c.scroller {
            None => match self.scroll {
                Some(scroll) => c.delta(scroll, self.moved),
                None => Vec2::ZERO,
            },
            Some(id) => match self.scrollers.and_then(|o| o.get(id)) {
                Some(now) => c.delta(now, self.scroller_moved),
                None => Vec2::ZERO,
            },
        }
    }

    /// Enters a group translated by `d`.
    fn moved_by(&mut self, d: Vec2) {
        self.moved = Vec2::new(self.moved.x + d.x, self.moved.y + d.y);
        self.scroller_moved = Vec2::new(self.scroller_moved.x + d.x, self.scroller_moved.y + d.y);
    }

    /// Enters scroller group `g`; returns its translation.
    fn enter_scroller(&mut self, g: &ScrollerGroup) -> Vec2 {
        let d = self.scroller_delta(g);
        self.moved_by(d);
        self.scroller_moved = Vec2::ZERO;
        d
    }

    /// Enters a sticky group; returns its translation.
    fn enter_sticky(&mut self, c: &StickyConstraint) -> Vec2 {
        let d = self.delta(c);
        self.moved_by(d);
        d
    }

    /// Enters a fixed group; returns its translation.
    fn enter_fixed(&mut self, painted: Vec2) -> Vec2 {
        let d = self.fixed_delta(painted);
        self.moved_by(d);
        d
    }

    /// The translation of a fixed group painted at document scroll offset
    /// `painted` (zero without a scroll offset): the scroll since then,
    /// less what the enclosing groups moved.
    fn fixed_delta(&self, painted: Vec2) -> Vec2 {
        match self.scroll {
            Some(scroll) => crate::sticky::fixed_delta(scroll, painted, self.moved),
            None => Vec2::ZERO,
        }
    }
}

pub(crate) fn to_kurbo_affine(a: Affine) -> kurbo::Affine {
    kurbo::Affine::new(a.0)
}

fn kp(p: Point) -> kurbo::Point {
    kurbo::Point::new(f64::from(p.x), f64::from(p.y))
}

fn kr(r: Rect) -> kurbo::Rect {
    kurbo::Rect::new(
        f64::from(r.x0),
        f64::from(r.y0),
        f64::from(r.x1),
        f64::from(r.y1),
    )
}

pub(crate) fn to_color(c: Color) -> PColor {
    PColor::from_rgba8(c.r, c.g, c.b, c.a)
}

pub(crate) fn to_bez(path: &Path) -> BezPath {
    let mut b = BezPath::new();
    for el in path.elements() {
        match *el {
            PathEl::MoveTo(p) => b.move_to(kp(p)),
            PathEl::LineTo(p) => b.line_to(kp(p)),
            PathEl::QuadTo(c, p) => b.quad_to(kp(c), kp(p)),
            PathEl::CurveTo(c1, c2, p) => b.curve_to(kp(c1), kp(c2), kp(p)),
            PathEl::Close => b.close_path(),
        }
    }
    b
}

fn shape_bez(shape: &Shape) -> BezPath {
    match shape {
        Shape::Rect(r) => {
            let mut b = BezPath::new();
            let r = kr(*r);
            b.move_to((r.x0, r.y0));
            b.line_to((r.x1, r.y0));
            b.line_to((r.x1, r.y1));
            b.line_to((r.x0, r.y1));
            b.close_path();
            b
        }
        other => to_bez(&other.to_path()),
    }
}

fn stops(stops: &[crate::display_list::GradientStop]) -> Vec<ColorStop> {
    stops
        .iter()
        .map(|s| ColorStop::from((s.offset, to_color(s.color))))
        .collect()
}

pub(crate) fn to_brush(brush: &Brush) -> peniko::Brush {
    match brush {
        Brush::Solid(c) => peniko::Brush::Solid(to_color(*c)),
        Brush::LinearGradient {
            start,
            end,
            stops: s,
        } => peniko::Brush::Gradient(
            Gradient::new_linear(kp(*start), kp(*end)).with_stops(stops(s).as_slice()),
        ),
        Brush::RadialGradient {
            center,
            radius,
            stops: s,
        } => peniko::Brush::Gradient(
            Gradient::new_radial(kp(*center), *radius).with_stops(stops(s).as_slice()),
        ),
        Brush::Gradient(g) => {
            let base = match g.kind {
                GradientKind::Linear { start, end } => Gradient::new_linear(kp(start), kp(end)),
                GradientKind::Radial { center, radius } => {
                    Gradient::new_radial(kp(center), radius.max(1e-3))
                }
                GradientKind::Sweep {
                    center,
                    start_angle,
                    end_angle,
                } => Gradient::new_sweep(kp(center), start_angle, end_angle),
            };
            peniko::Brush::Gradient(
                base.with_extend(if g.repeat {
                    Extend::Repeat
                } else {
                    Extend::Pad
                })
                .with_stops(stops(&g.stops).as_slice()),
            )
        }
    }
}

fn to_stroke(style: &StrokeStyle) -> Stroke {
    let mut s = Stroke::new(f64::from(style.width))
        .with_caps(match style.cap {
            LineCap::Butt => Cap::Butt,
            LineCap::Round => Cap::Round,
            LineCap::Square => Cap::Square,
        })
        .with_join(match style.join {
            LineJoin::Miter => Join::Miter,
            LineJoin::Round => Join::Round,
            LineJoin::Bevel => Join::Bevel,
        });
    if style.miter_limit.is_finite() && style.miter_limit >= 1.0 {
        s = s.with_miter_limit(f64::from(style.miter_limit));
    }
    if !style.dashes.is_empty() {
        let offset = if style.dash_offset.is_finite() {
            f64::from(style.dash_offset)
        } else {
            0.0
        };
        s = s.with_dashes(offset, style.dashes.iter().map(|&d| f64::from(d)));
    }
    s
}

/// Vello's blend mode of a blend mode (the separable and non-separable
/// mixes in source-over, `plus-lighter` as its composition).
pub(crate) fn blend_mode(m: BlendMode) -> peniko::BlendMode {
    let mix = match m {
        BlendMode::PlusLighter => {
            return peniko::BlendMode::new(Mix::Normal, peniko::Compose::PlusLighter);
        }
        BlendMode::Normal => Mix::Normal,
        BlendMode::Multiply => Mix::Multiply,
        BlendMode::Screen => Mix::Screen,
        BlendMode::Overlay => Mix::Overlay,
        BlendMode::Darken => Mix::Darken,
        BlendMode::Lighten => Mix::Lighten,
        BlendMode::ColorDodge => Mix::ColorDodge,
        BlendMode::ColorBurn => Mix::ColorBurn,
        BlendMode::HardLight => Mix::HardLight,
        BlendMode::SoftLight => Mix::SoftLight,
        BlendMode::Difference => Mix::Difference,
        BlendMode::Exclusion => Mix::Exclusion,
        BlendMode::Hue => Mix::Hue,
        BlendMode::Saturation => Mix::Saturation,
        BlendMode::Color => Mix::Color,
        BlendMode::Luminosity => Mix::Luminosity,
    };
    peniko::BlendMode::new(mix, peniko::Compose::SrcOver)
}

fn rule(r: FillRule) -> Fill {
    match r {
        FillRule::NonZero => Fill::NonZero,
        FillRule::EvenOdd => Fill::EvenOdd,
    }
}

/// Finds the image a `Video` item of a player draws (`None`: nothing).
/// Called only for items that can show.
pub(crate) type VideoResolver<'a> = dyn FnMut(u64) -> Option<Image> + 'a;

/// Encodes `list` into `backend`. `root` maps logical to device pixels and
/// `device_size` is the target size in device pixels. `Video` items draw
/// nothing.
pub(crate) fn encode(
    list: &DisplayList,
    root: kurbo::Affine,
    device_size: (u32, u32),
    backend: &mut impl Backend,
) {
    encode_with_videos(list, root, device_size, backend, &mut |_| None);
}

/// [`encode`], with `videos` giving the image of each `Video` item.
pub(crate) fn encode_with_videos(
    list: &DisplayList,
    root: kurbo::Affine,
    device_size: (u32, u32),
    backend: &mut impl Backend,
    videos: &mut VideoResolver<'_>,
) {
    let (w, h) = (f64::from(device_size.0), f64::from(device_size.1));
    let view = kurbo::Rect::new(-1.0, -1.0, w + 1.0, h + 1.0);
    let views = Views { view, cull: view };
    let layers = &mut Layers::new(backend);
    encode_list(list, root, views, layers, videos, 0, StickyCx::default());
}

/// [`encode_with_videos`] for the part `region` (device pixels, in the
/// space `root` maps to) of a `device_size` target that starts at
/// `origin`: what may show in `region` is encoded, translated by
/// `-origin`, with the layers a whole frame has (so the pixels of the
/// region are those of a whole frame).
pub(crate) fn encode_region(
    list: &DisplayList,
    root: kurbo::Affine,
    device_size: (u32, u32),
    region: kurbo::Rect,
    origin: kurbo::Vec2,
    backend: &mut impl Backend,
    videos: &mut VideoResolver<'_>,
) {
    let (w, h) = (f64::from(device_size.0), f64::from(device_size.1));
    let view = kurbo::Rect::new(-1.0, -1.0, w + 1.0, h + 1.0) - origin;
    let cull = region.inflate(1.0, 1.0).intersect(view + origin) - origin;
    let root = kurbo::Affine::translate(-origin) * root;
    encode_list(
        list,
        root,
        Views { view, cull },
        &mut Layers::new(backend),
        videos,
        0,
        StickyCx::default(),
    );
}

/// Maps a frame `image` (of a video laid out at `natural` size) so that
/// `src` (in `natural` space) lands on `dest`; `None` if degenerate.
pub(crate) fn video_brush(
    image: &Image,
    dest: Rect,
    src: Rect,
    natural: (u32, u32),
) -> Option<kurbo::Affine> {
    if natural.0 == 0 || natural.1 == 0 || image.width() == 0 || image.height() == 0 {
        return None;
    }
    let sx = f64::from(image.width()) / f64::from(natural.0);
    let sy = f64::from(image.height()) / f64::from(natural.1);
    let (fx, fy) = (f64::from(src.x0) * sx, f64::from(src.y0) * sy);
    let (fw, fh) = (f64::from(src.width()) * sx, f64::from(src.height()) * sy);
    let (dw, dh) = (f64::from(dest.width()), f64::from(dest.height()));
    let ok = |v: f64| v.is_finite() && v > 0.0;
    if !(ok(fw) && ok(fh) && ok(dw) && ok(dh) && fx.is_finite() && fy.is_finite()) {
        return None;
    }
    Some(
        kurbo::Affine::translate((f64::from(dest.x0), f64::from(dest.y0)))
            * kurbo::Affine::scale_non_uniform(dw / fw, dh / fh)
            * kurbo::Affine::translate((-fx, -fy)),
    )
}

/// Deepest nesting of [`DisplayItem::List`] that is drawn.
/// (Frames in frames, each with up to two runs around: see
/// [`DisplayList::fold_run`].)
const MAX_LIST_NESTING: usize = 24;

/// Whether `bounds` (local coordinates, mapped by `transform`) may touch
/// the device area `view`: items entirely outside it are not encoded (a
/// display list covers the whole document; only the viewport is drawn).
/// Non-finite bounds count as visible.
fn may_show(bounds: kurbo::Rect, transform: kurbo::Affine, view: kurbo::Rect) -> bool {
    let b = transform.transform_rect_bbox(bounds);
    if !(b.x0.is_finite() && b.y0.is_finite() && b.x1.is_finite() && b.y1.is_finite()) {
        return true;
    }
    b.x1 >= view.x0 && b.x0 <= view.x1 && b.y1 >= view.y0 && b.y0 <= view.y1
}

/// Conservative local bounds of a glyph run: its glyph origins, widened by
/// a few ems (glyph outlines extend from their origins).
fn run_bounds(run: &GlyphRun) -> kurbo::Rect {
    let (mut x0, mut y0, mut x1, mut y1) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for g in &run.glyphs {
        x0 = x0.min(g.x);
        y0 = y0.min(g.y);
        x1 = x1.max(g.x);
        y1 = y1.max(g.y);
    }
    let m = f64::from(run.size.abs()) * 3.0 + 8.0;
    let (ox, oy) = (f64::from(run.origin.x), f64::from(run.origin.y));
    kurbo::Rect::new(
        ox + f64::from(x0) - m,
        oy + f64::from(y0) - m,
        ox + f64::from(x1) + m,
        oy + f64::from(y1) + m,
    )
}

/// Conservative local bounds of a display item that draws (`None` for the
/// stack items and nested lists).
fn item_bounds(item: &DisplayItem) -> Option<kurbo::Rect> {
    Some(match item {
        DisplayItem::Fill { shape, .. } => shape_bez(shape).bounding_box(),
        DisplayItem::Stroke { shape, style, .. } => {
            let w = f64::from(style.width.abs()) * f64::from(style.miter_limit.max(1.0)) + 2.0;
            shape_bez(shape).bounding_box().inflate(w, w)
        }
        DisplayItem::Border(b) => kr(b.rect).inflate(1.0, 1.0),
        DisplayItem::BoxShadow(s) => {
            let m = f64::from(s.blur.abs()) * 3.0
                + f64::from(s.spread.abs())
                + f64::from(s.offset.x.abs().max(s.offset.y.abs()))
                + 2.0;
            kr(s.rect).inflate(m, m)
        }
        DisplayItem::Glyphs(run) => run_bounds(run),
        DisplayItem::Image { dest, .. } => kr(*dest),
        DisplayItem::TiledImage { area, .. } => kr(*area),
        DisplayItem::Video { dest, .. } => kr(*dest),
        _ => return None,
    })
}

/// `view` narrowed to a clip with local bounds `clip` (mapped by
/// `transform`); unchanged if those are not finite.
fn narrow(view: kurbo::Rect, clip: kurbo::Rect, transform: kurbo::Affine) -> kurbo::Rect {
    let b = transform.transform_rect_bbox(clip);
    if b.x0.is_finite() && b.y0.is_finite() && b.x1.is_finite() && b.y1.is_finite() {
        view.intersect(b)
    } else {
        view
    }
}

/// Whether the axis-aligned rectangle `r` (local, mapped by `transform`)
/// contains all of `view`: as a clip it changes nothing.
fn covers(r: kurbo::Rect, transform: kurbo::Affine, view: kurbo::Rect) -> bool {
    let [_, b, c, _, _, _] = transform.as_coeffs();
    if b != 0.0 || c != 0.0 {
        return false;
    }
    let d = transform.transform_rect_bbox(r);
    d.x0 <= view.x0 && d.y0 <= view.y0 && d.x1 >= view.x1 && d.y1 >= view.y1
}

/// Which of `items` (whose coordinates `root` maps to those of `area`) can
/// show in `area`: an item that draws only outside it is left out, and so
/// is a group with nothing left inside. Pushes left open at the end and
/// their `Pop`s stay matched: a group is kept or left out as a whole.
/// Conservative: a group that moves with a scroll offset is kept whole.
pub fn items_showing_in(items: &[DisplayItem], root: Affine, area: Rect) -> Vec<bool> {
    let mut keep = vec![true; items.len()];
    showing(items, to_kurbo_affine(root), kr(area), 0, Some(&mut keep));
    keep
}

/// The items of `items` that [`items_showing_in`] keeps, those of runs
/// (see [`DisplayList::fold_run`]) in their place.
pub fn clone_items_showing_in(items: &[DisplayItem], root: Affine, area: Rect) -> Vec<DisplayItem> {
    let kept = |items: &[DisplayItem]| -> Vec<DisplayItem> {
        let keep = items_showing_in(items, root, area);
        let items = items.iter().zip(keep);
        items.filter(|(_, k)| *k).map(|(i, _)| i.clone()).collect()
    };
    let out = kept(items);
    let is_run = |i: &DisplayItem| matches!(i, DisplayItem::List(l) if l.is_run());
    if out.iter().any(is_run) {
        kept(&crate::display_list::expand_runs(&out))
    } else {
        out
    }
}

/// A group open in [`showing`].
struct ShowingGroup {
    start: usize,
    /// The transform and view to go back to at its `Pop`.
    transform: kurbo::Affine,
    view: kurbo::Rect,
    /// Whether something in it can show.
    shows: bool,
    mask: bool,
}

/// Whether any of `items` can show in `view`; `keep` gets which.
fn showing(
    items: &[DisplayItem],
    root: kurbo::Affine,
    view: kurbo::Rect,
    nesting: usize,
    mut keep: Option<&mut Vec<bool>>,
) -> bool {
    let (mut transform, mut view) = (root, view);
    let mut stack: Vec<ShowingGroup> = Vec::new();
    let mut any = false;
    // Groups open that move with a scroll offset: all in them is kept.
    let mut moving: Vec<usize> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        if *item == DisplayItem::Pop {
            let Some(g) = stack.pop() else { continue };
            (transform, view) = (g.transform, g.view);
            if moving.last() == Some(&stack.len()) {
                moving.pop();
            }
            if g.mask {
                // It only takes away from its group: kept if that is.
                continue;
            }
            if g.shows {
                match stack.last_mut() {
                    Some(outer) => outer.shows = true,
                    None => any = true,
                }
            } else if let Some(keep) = keep.as_deref_mut() {
                keep[g.start..=i].fill(false);
            }
            continue;
        }
        if item.is_push() {
            let moves = matches!(
                item,
                DisplayItem::PushSticky(_)
                    | DisplayItem::PushFixed(_)
                    | DisplayItem::PushScroller(_)
                    | DisplayItem::PushScrollOffset(_)
                    | DisplayItem::PushScrollerOffsets(_)
            );
            if moves {
                moving.push(stack.len());
            }
            stack.push(ShowingGroup {
                start: i,
                transform,
                view,
                shows: moves,
                mask: matches!(item, DisplayItem::PushMask(_)),
            });
            match item {
                DisplayItem::PushTransform(t) => transform *= to_kurbo_affine(*t),
                DisplayItem::PushClip(shape, _) => {
                    let clip = shape_bez(shape).bounding_box();
                    view = narrow(view, clip, transform);
                }
                _ => {}
            }
            continue;
        }
        // (An empty view: clipped away.)
        let clipped = view.x1 <= view.x0 || view.y1 <= view.y0;
        let shows = !moving.is_empty()
            || !clipped
                && match item {
                    DisplayItem::List(l) => match l.bounds() {
                        ListBounds::Nowhere => false,
                        ListBounds::Within(b) if !may_show(b, transform, view) => false,
                        _ => {
                            nesting >= MAX_LIST_NESTING
                                || showing(l.items(), transform, view, nesting + 1, None)
                        }
                    },
                    DisplayItem::RemoteFrame { rect, .. } => may_show(kr(*rect), transform, view),
                    other => item_bounds(other).is_none_or(|b| may_show(b, transform, view)),
                };
        if shows {
            match stack.last_mut() {
                Some(g) => g.shows = true,
                None => any = true,
            }
        } else if let Some(keep) = keep.as_deref_mut() {
            keep[i] = false;
        }
        if any && keep.is_none() {
            return true;
        }
    }
    // Groups the list leaves open (their `Pop`s come from the caller).
    any || stack.iter().any(|g| g.shows)
}

/// Where two display lists can draw differently within `area` (both in
/// the coordinates `area` is in).
#[derive(Clone, Debug, PartialEq)]
pub enum Difference {
    /// Only inside these rectangles (which may overlap); none: nowhere in
    /// the area.
    Within(Vec<Rect>),
    /// The lists are built differently: anywhere.
    Anywhere,
}

/// Most rectangles of a [`Difference`]: more become one around them all.
const MAX_DIFFERENCES: usize = 32;

/// Compares two display lists that mostly hold the same items (a page
/// before and after an animation frame), see [`Difference`].
pub fn difference(a: &DisplayList, b: &DisplayList, area: Rect) -> Difference {
    let mut found = Vec::new();
    let view = kr(area);
    if !differing(
        a.items(),
        b.items(),
        kurbo::Affine::IDENTITY,
        view,
        0,
        &mut found,
    ) {
        return Difference::Anywhere;
    }
    Difference::Within(
        found
            .into_iter()
            .map(|r| {
                // (Outwards when rounding to f32.)
                let r = r.inflate(0.01, 0.01).intersect(view);
                Rect::new(r.x0 as f32, r.y0 as f32, r.x1 as f32, r.y1 as f32)
            })
            .collect(),
    )
}

/// Where the items of a list draw (see [`DisplayList::bounds`]).
pub(crate) fn list_bounds(items: &[DisplayItem]) -> ListBounds {
    let everywhere = kurbo::Rect::new(-1e30, -1e30, 1e30, 1e30);
    let mut bounds = None;
    if !add_drawn(items, kurbo::Affine::IDENTITY, everywhere, 1, &mut bounds) {
        return ListBounds::Unknown;
    }
    bounds.map_or(ListBounds::Nowhere, ListBounds::Within)
}

/// Adds where `items` draw within `view` to `bounds`; false if unknown.
fn add_drawn(
    items: &[DisplayItem],
    root: kurbo::Affine,
    view: kurbo::Rect,
    nesting: usize,
    bounds: &mut Option<kurbo::Rect>,
) -> bool {
    let (mut transform, mut view) = (root, view);
    let mut stack = Vec::new();
    for item in items {
        let local = match item {
            DisplayItem::Pop => {
                (transform, view) = stack.pop().unwrap_or((root, view));
                continue;
            }
            DisplayItem::PushTransform(t) => {
                stack.push((transform, view));
                transform *= to_kurbo_affine(*t);
                continue;
            }
            DisplayItem::PushClip(shape, _) => {
                stack.push((transform, view));
                view = narrow(view, shape_bez(shape).bounding_box(), transform);
                continue;
            }
            DisplayItem::PushOpacity(_) | DisplayItem::PushBlend(_) | DisplayItem::PushMask(_) => {
                stack.push((transform, view));
                continue;
            }
            DisplayItem::List(l) if nesting < MAX_LIST_NESTING => {
                if !add_drawn(l.items(), transform, view, nesting + 1, bounds) {
                    return false;
                }
                continue;
            }
            other => item_bounds(other),
        };
        let Some(local) = local else { return false };
        let d = transform.transform_rect_bbox(local);
        if !(d.x0.is_finite() && d.y0.is_finite() && d.x1.is_finite() && d.y1.is_finite()) {
            return false;
        }
        let d = d.intersect(view);
        if d.width() > 0.0 && d.height() > 0.0 {
            *bounds = Some(bounds.map_or(d, |u| u.union(d)));
        }
    }
    true
}

/// The index of the `Pop` that ends the group starting at `start`.
fn group_end(items: &[DisplayItem], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, item) in items.iter().enumerate().skip(start) {
        if item.is_push() {
            depth += 1;
        } else if *item == DisplayItem::Pop {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

/// Most items or groups in a row that one of two lists has and the other
/// does not, for [`differing`] to find where they go on alike.
const MAX_INSERTED: usize = 32;

/// The end of the item or group at `start` (`None`: the end of the list or
/// of the group around, or a mask, which changes what is around it).
fn unit_end(items: &[DisplayItem], start: usize) -> Option<usize> {
    match items.get(start)? {
        DisplayItem::Pop | DisplayItem::PushMask(_) => None,
        i if i.is_push() => group_end(items, start).map(|e| e + 1),
        _ => Some(start + 1),
    }
}

/// How alike two items are for [`differing`].
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Alike {
    No,
    /// Groups of one kind with as many items.
    Similar,
    /// The same item, the end of both lists, or groups of the same items
    /// under another transform, clip or opacity.
    Same,
}

fn alike(a: &[DisplayItem], i: usize, b: &[DisplayItem], j: usize) -> Alike {
    use DisplayItem as I;
    let (x, y) = (a.get(i), b.get(j));
    if x == y {
        return Alike::Same;
    }
    let (
        (Some(I::PushTransform(_)), Some(I::PushTransform(_)))
        | (Some(I::PushClip(..)), Some(I::PushClip(..)))
        | (Some(I::PushOpacity(_)), Some(I::PushOpacity(_))),
        Some(p),
        Some(q),
    ) = ((x, y), unit_end(a, i), unit_end(b, j))
    else {
        return Alike::No;
    };
    if p - i != q - j {
        Alike::No
    } else if a[i + 1..p] == b[j + 1..q] {
        Alike::Same
    } else {
        Alike::Similar
    }
}

/// Where the items and groups end that `long` has from `i` on before it
/// goes on like `short` does from `j` on. (`i` itself if the groups there
/// changed only inside, and nothing later is the same.)
fn inserted(long: &[DisplayItem], i: usize, short: &[DisplayItem], j: usize) -> Option<usize> {
    let mut best = (alike(long, i, short, j), i);
    let mut end = i;
    for _ in 0..MAX_INSERTED {
        let Some(e) = unit_end(long, end) else {
            break;
        };
        end = e;
        let found = alike(long, end, short, j);
        if found > best.0 {
            best = (found, end);
        }
        if found == Alike::Same {
            break;
        }
    }
    (best.0 != Alike::No).then_some(best.1)
}

/// Adds where `a` and `b` draw differently to `found`; false when they
/// are built differently.
fn differing(
    a: &[DisplayItem],
    b: &[DisplayItem],
    root: kurbo::Affine,
    view: kurbo::Rect,
    nesting: usize,
    found: &mut Vec<kurbo::Rect>,
) -> bool {
    let (mut transform, mut view) = (root, view);
    let mut stack = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        let (x, y) = (a.get(i), b.get(j));
        if let (Some(DisplayItem::List(p)), Some(DisplayItem::List(q))) = (x, y)
            && a.len() - i == b.len() - j
        {
            if !std::sync::Arc::ptr_eq(p, q)
                && !(nesting < MAX_LIST_NESTING
                    && differing(p.items(), q.items(), transform, view, nesting + 1, found))
            {
                return false;
            }
            (i, j) = (i + 1, j + 1);
            continue;
        }
        if let (Some(x), true) = (x, x == y) {
            if *x == DisplayItem::Pop {
                (transform, view) = stack.pop().unwrap_or((root, view));
            } else if x.is_push() {
                stack.push((transform, view));
                match x {
                    DisplayItem::PushTransform(t) => transform *= to_kurbo_affine(*t),
                    DisplayItem::PushClip(shape, _) => {
                        view = narrow(view, shape_bez(shape).bounding_box(), transform);
                    }
                    _ => {}
                }
            }
            (i, j) = (i + 1, j + 1);
            continue;
        }
        // Items or groups that only the longer list has, or an item or
        // group drawn otherwise: where they draw in either list.
        let more = match (a.len() - i).cmp(&(b.len() - j)) {
            Ordering::Greater => inserted(a, i, b, j).map(|end| (end, j)),
            Ordering::Less => inserted(b, j, a, i).map(|end| (i, end)),
            Ordering::Equal => None,
        }
        .filter(|&end| end != (i, j));
        let changed = || unit_end(a, i).zip(unit_end(b, j));
        let Some((p, q)) = more.or_else(changed) else {
            return false;
        };
        let mut bounds = None;
        if !(add_drawn(&a[i..p], transform, view, nesting, &mut bounds)
            && add_drawn(&b[j..q], transform, view, nesting, &mut bounds))
        {
            return false;
        }
        found.extend(bounds);
        if found.len() > MAX_DIFFERENCES
            && let Some(all) = found.drain(..).reduce(|a, b| a.union(b))
        {
            found.push(all);
        }
        (i, j) = (p, q);
    }
    true
}

/// The part of `view` (device space) that the group starting after a push
/// draws into: the bounds of its items up to the matching `Pop`, or `None`
/// if it draws nothing there.
fn group_bounds(
    items: &[DisplayItem],
    root: kurbo::Affine,
    view: kurbo::Rect,
    nesting: usize,
) -> Option<kurbo::Rect> {
    // A pixel of margin for antialiasing.
    drawn_bounds(items, root, view, nesting).map(|b| b.inflate(1.0, 1.0).intersect(view))
}

/// [`group_bounds`] without a margin.
fn drawn_bounds(
    items: &[DisplayItem],
    root: kurbo::Affine,
    view: kurbo::Rect,
    nesting: usize,
) -> Option<kurbo::Rect> {
    let mut transform = root;
    // Per open push: the transform to restore at its `Pop` (if any).
    let mut stack: Vec<Option<kurbo::Affine>> = Vec::new();
    let mut bounds: Option<kurbo::Rect> = None;
    let add = |b: kurbo::Rect, bounds: &mut Option<kurbo::Rect>| {
        let b = b.intersect(view);
        if b.width() > 0.0 && b.height() > 0.0 {
            *bounds = Some(bounds.map_or(b, |u| u.union(b)));
        }
    };
    for item in items {
        match item {
            DisplayItem::Pop => match stack.pop() {
                None => break,
                Some(Some(t)) => transform = t,
                Some(None) => {}
            },
            DisplayItem::PushTransform(t) => {
                stack.push(Some(transform));
                transform *= to_kurbo_affine(*t);
            }
            DisplayItem::PushClip(..)
            | DisplayItem::PushMask(_)
            | DisplayItem::PushOpacity(_)
            | DisplayItem::PushBlend(_)
            | DisplayItem::PushScrollOffset(_)
            | DisplayItem::PushScrollerOffsets(_) => {
                stack.push(None);
            }
            // Moves with the scroll offset: may draw anywhere.
            DisplayItem::PushSticky(_)
            | DisplayItem::PushFixed(_)
            | DisplayItem::PushScroller(_) => {
                stack.push(None);
                add(view, &mut bounds);
            }
            DisplayItem::List(l) => {
                if nesting < MAX_LIST_NESTING {
                    match l.bounds() {
                        ListBounds::Unknown => add(view, &mut bounds),
                        ListBounds::Nowhere => {}
                        ListBounds::Within(b) => {
                            add(transform.transform_rect_bbox(b), &mut bounds);
                        }
                    }
                }
            }
            other => {
                if let Some(b) = item_bounds(other) {
                    let d = transform.transform_rect_bbox(b);
                    if d.x0.is_finite() && d.y0.is_finite() && d.x1.is_finite() && d.y1.is_finite()
                    {
                        add(d, &mut bounds);
                    } else {
                        add(view, &mut bounds);
                    }
                }
            }
        }
    }
    bounds
}

/// `view`: the device area that can still show (the target, narrowed by
/// the clips open around `list`).
#[derive(Clone, Copy, PartialEq)]
enum GroupKind {
    /// Opacity and blend groups.
    Isolating,
    /// Clips.
    Clip,
    /// Transforms and scroll groups.
    Moving,
    Mask,
}

/// The kind of group a push starts (`None`: not a push).
fn group_kind(item: &DisplayItem) -> Option<GroupKind> {
    Some(match item {
        DisplayItem::PushMask(_) => GroupKind::Mask,
        DisplayItem::PushBlend(_) | DisplayItem::PushOpacity(_) => GroupKind::Isolating,
        DisplayItem::PushClip(..) => GroupKind::Clip,
        i if i.is_push() => GroupKind::Moving,
        _ => return None,
    })
}

/// The indices of the `PushClip` items whose group directly contains a
/// `PushMask`: they isolate what the mask applies to.
fn clips_hosting_masks(items: &[DisplayItem]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut stack: Vec<(usize, GroupKind)> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        if *item == DisplayItem::Pop {
            stack.pop();
        } else if let Some(kind) = group_kind(item) {
            if kind == GroupKind::Mask
                && let Some(&(host, GroupKind::Clip)) = stack.last()
            {
                out.push(host);
            }
            stack.push((i, kind));
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// The indices of the `PushOpacity` and `PushBlend` items whose group
/// directly contains a `PushMask`, or a `PushBlend` that is not normal
/// (with only clips, transforms and embedded lists in between): they
/// isolate what the mask applies to, or what the blend group blends with,
/// so they need a layer even when they fade nothing.
fn groups_needing_layers(items: &[DisplayItem]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut stack: Vec<(usize, GroupKind)> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        match item {
            DisplayItem::PushMask(_) => {
                if let Some(&(host, GroupKind::Isolating)) = stack.last() {
                    out.push(host);
                }
            }
            DisplayItem::PushBlend(mode) if *mode != BlendMode::Normal => {
                out.extend(blend_host(&stack));
            }
            // An embedded list draws in the group around it: one that
            // blends there needs that group to be a layer as well.
            DisplayItem::List(sub) => {
                if let Some(host) = blend_host(&stack)
                    && items_blend(sub.items(), 1)
                {
                    out.push(host);
                }
            }
            DisplayItem::Pop => {
                stack.pop();
            }
            _ => {}
        }
        if let Some(kind) = group_kind(item) {
            stack.push((i, kind));
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// The opacity or blend group of `stack` (innermost last) that a blend
/// group opened inside them blends in.
fn blend_host(stack: &[(usize, GroupKind)]) -> Option<usize> {
    let (host, kind) = stack
        .iter()
        .rev()
        .find(|(_, k)| matches!(k, GroupKind::Isolating | GroupKind::Mask))?;
    (*kind == GroupKind::Isolating).then_some(*host)
}

/// Whether `items` (up to a `Pop` of a group opened before them) have a
/// blend group that is not normal outside the opacity, blend and mask
/// groups they open (in lists they embed too): it then blends with what is
/// drawn before them.
fn items_blend(items: &[DisplayItem], nesting: usize) -> bool {
    // Open groups that isolate what they contain.
    let mut isolating = 0usize;
    let mut stack: Vec<bool> = Vec::new();
    for item in items {
        match item {
            DisplayItem::PushBlend(m) if *m != BlendMode::Normal && isolating == 0 => return true,
            DisplayItem::List(sub)
                if isolating == 0
                    && nesting < MAX_LIST_NESTING
                    && items_blend(sub.items(), nesting + 1) =>
            {
                return true;
            }
            DisplayItem::Pop => match stack.pop() {
                Some(true) => isolating -= 1,
                Some(false) => {}
                None => return false,
            },
            i if i.is_push() => {
                let isolates =
                    matches!(group_kind(i), Some(GroupKind::Isolating | GroupKind::Mask));
                isolating += usize::from(isolates);
                stack.push(isolates);
            }
            _ => {}
        }
    }
    false
}

/// Encodes `list` into `layers` (groups left open at the end are closed).
fn encode_list<'a>(
    list: &'a DisplayList,
    root: kurbo::Affine,
    mut views: Views,
    layers: &mut Layers<'_, impl Backend>,
    videos: &mut VideoResolver<'_>,
    nesting: usize,
    mut sticky: StickyCx<'a>,
) {
    let items = list.items();
    let mut transform = root;
    let mut stack: Vec<Frame<'a>> = Vec::new();
    // While > 0: inside a clipped group entirely outside the view, skipped
    // up to its `Pop` (counts the group's open pushes).
    let mut skip_depth = 0usize;
    // Clips isolating a mask, and opacity and blend groups that need a
    // layer (computed when first needed).
    let mut mask_clips: Option<Vec<usize>> = None;
    let mut layer_groups: Option<Vec<usize>> = None;
    for (index, item) in items.iter().enumerate() {
        if skip_depth > 0 {
            match item {
                DisplayItem::PushClip(..)
                | DisplayItem::PushMask(_)
                | DisplayItem::PushOpacity(_)
                | DisplayItem::PushBlend(_)
                | DisplayItem::PushTransform(_)
                | DisplayItem::PushScrollOffset(_)
                | DisplayItem::PushSticky(_)
                | DisplayItem::PushFixed(_)
                | DisplayItem::PushScroller(_)
                | DisplayItem::PushScrollerOffsets(_) => skip_depth += 1,
                DisplayItem::Pop => skip_depth -= 1,
                _ => {}
            }
            continue;
        }
        if let Some(bounds) = item_bounds(item)
            && !may_show(bounds, transform, views.cull)
        {
            continue;
        }
        if let DisplayItem::PushClip(shape, _) | DisplayItem::PushMask(shape) = item
            && !may_show(shape_bez(shape).bounding_box(), transform, views.cull)
        {
            // A blend group ends the layers of the clips around it whether
            // or not it shows in the region drawn: its pixels then match
            // those of a whole frame at the edges of the clips too.
            if matches!(item, DisplayItem::PushClip(..))
                && layers.clipping()
                && items_blend(&items[index + 1..], nesting)
            {
                layers.leave_clips();
            }
            skip_depth = 1;
            continue;
        }
        // Layers are what the GPU rasterizer pays for per covered tile
        // (and nested ones spill its blend stack): an opacity group gets a
        // layer only as large as what it draws, and none if it is opaque;
        // invisible groups and clips covering the whole view are dropped.
        if let DisplayItem::PushOpacity(opacity) = item {
            let bounds = if *opacity > 0.0 {
                group_bounds(&items[index + 1..], transform, views.view, nesting)
                    .filter(|b| b.overlaps(views.cull))
            } else {
                None
            };
            match bounds {
                None => {
                    skip_depth = 1;
                }
                Some(_)
                    if *opacity >= 1.0
                        && layer_groups
                            .get_or_insert_with(|| groups_needing_layers(items))
                            .binary_search(&index)
                            .is_err() =>
                {
                    stack.push(Frame::Plain(views));
                }
                Some(b) => {
                    let scope = layers.isolate(|backend| {
                        backend.push_layer(
                            &b.to_path(0.1),
                            Fill::NonZero,
                            opacity.clamp(0.0, 1.0),
                            kurbo::Affine::IDENTITY,
                        );
                    });
                    stack.push(Frame::Layer(views, scope));
                }
            }
            continue;
        }
        // A blend group, like an opacity group, gets a layer as large as
        // what it draws (none for normal blending: an isolated group in
        // source-over draws the same as its items).
        if let DisplayItem::PushBlend(mode) = item {
            if *mode != BlendMode::Normal {
                layers.leave_clips();
            }
            match group_bounds(&items[index + 1..], transform, views.view, nesting)
                .filter(|b| b.overlaps(views.cull))
            {
                None => skip_depth = 1,
                Some(_)
                    if *mode == BlendMode::Normal
                        && layer_groups
                            .get_or_insert_with(|| groups_needing_layers(items))
                            .binary_search(&index)
                            .is_err() =>
                {
                    stack.push(Frame::Plain(views));
                }
                Some(b) => {
                    // (A normal group stays inside the clips around it.)
                    let scope = if *mode == BlendMode::Normal {
                        layers.isolate(|backend| {
                            backend.push_blend_layer(
                                &b.to_path(0.1),
                                blend_mode(*mode),
                                kurbo::Affine::IDENTITY,
                            );
                        })
                    } else {
                        layers.blend(b, blend_mode(*mode))
                    };
                    stack.push(Frame::Layer(views, scope));
                }
            }
            continue;
        }
        if let DisplayItem::PushClip(Shape::Rect(r), _) = item
            && covers(kr(*r), transform, views.view)
            && mask_clips
                .get_or_insert_with(|| clips_hosting_masks(items))
                .binary_search(&index)
                .is_err()
        {
            stack.push(Frame::Plain(views));
            continue;
        }
        match item {
            DisplayItem::Fill {
                shape,
                brush,
                rule: r,
            } => layers
                .draw()
                .fill(&shape_bez(shape), rule(*r), &to_brush(brush), transform),
            DisplayItem::Stroke {
                shape,
                brush,
                style,
            } => {
                if style.width > 0.0 {
                    layers.draw().stroke(
                        &shape_bez(shape),
                        &to_stroke(style),
                        &to_brush(brush),
                        transform,
                    );
                }
            }
            DisplayItem::Border(border) => encode_border(border, transform, layers.draw()),
            DisplayItem::BoxShadow(shadow) => encode_shadow(shadow, transform, layers.draw()),
            DisplayItem::Glyphs(run) => {
                let t = transform
                    * kurbo::Affine::translate((f64::from(run.origin.x), f64::from(run.origin.y)));
                layers.draw().glyphs(run, &to_brush(&run.brush), t);
            }
            DisplayItem::Image { image, dest } => {
                if image.width() == 0 || image.height() == 0 || dest.is_empty() {
                    continue;
                }
                let t = transform
                    * kurbo::Affine::translate((f64::from(dest.x0), f64::from(dest.y0)))
                    * kurbo::Affine::scale_non_uniform(
                        f64::from(dest.width()) / f64::from(image.width()),
                        f64::from(dest.height()) / f64::from(image.height()),
                    );
                layers.draw().image(image, t);
            }
            DisplayItem::TiledImage {
                image,
                tile,
                area,
                smoothing,
            } => {
                if image.width() == 0
                    || image.height() == 0
                    || tile.is_empty()
                    || area.is_empty()
                    || !(tile.width().is_finite() && tile.height().is_finite())
                {
                    continue;
                }
                let brush = kurbo::Affine::translate((f64::from(tile.x0), f64::from(tile.y0)))
                    * kurbo::Affine::scale_non_uniform(
                        f64::from(tile.width()) / f64::from(image.width()),
                        f64::from(tile.height()) / f64::from(image.height()),
                    );
                // Repeat only along axes where the area leaves the tile.
                const EPS: f32 = 0.01;
                let repeat = (
                    area.x0 < tile.x0 - EPS || area.x1 > tile.x1 + EPS,
                    area.y0 < tile.y0 - EPS || area.y1 > tile.y1 + EPS,
                );
                layers.draw().image_pattern(
                    image,
                    &shape_bez(&Shape::Rect(*area)),
                    brush,
                    repeat,
                    *smoothing,
                    transform,
                );
            }
            // Replaced by the browser before compositing (out-of-process
            // iframes); one left over draws nothing.
            DisplayItem::RemoteFrame { .. } => {}
            // The player's current frame, from the compositor's frame store.
            DisplayItem::Video {
                player,
                dest,
                src,
                natural,
                smoothing,
            } => {
                if dest.is_empty() || src.is_empty() {
                    continue;
                }
                let Some(image) = videos(*player) else {
                    continue;
                };
                let Some(brush) = video_brush(&image, *dest, *src, *natural) else {
                    continue;
                };
                layers.draw().video(
                    &image,
                    &shape_bez(&Shape::Rect(*dest)),
                    brush,
                    *smoothing,
                    transform,
                );
            }
            DisplayItem::PushClip(shape, r) => {
                let path = shape_bez(shape);
                let clipped = views.narrow(path.bounding_box(), transform);
                let isolates = mask_clips
                    .get_or_insert_with(|| clips_hosting_masks(items))
                    .binary_search(&index)
                    .is_ok();
                if isolates {
                    let scope = layers
                        .isolate(|backend| backend.push_layer(&path, rule(*r), 1.0, transform));
                    stack.push(Frame::Layer(views, scope));
                } else {
                    layers.clips.push(OpenClip {
                        path,
                        rule: rule(*r),
                        transform,
                        rect: match shape {
                            Shape::Rect(r) => Some(kr(*r)),
                            _ => None,
                        },
                    });
                    stack.push(Frame::Clip(views));
                }
                views = clipped;
            }
            DisplayItem::PushMask(shape) => {
                let path = shape_bez(shape);
                let scope = layers.isolate(|backend| backend.push_mask_layer(&path, transform));
                stack.push(Frame::Layer(views, scope));
                views = views.narrow(path.bounding_box(), transform);
            }
            DisplayItem::PushOpacity(_) | DisplayItem::PushBlend(_) => {
                unreachable!("handled above")
            }
            DisplayItem::PushTransform(t) => {
                stack.push(Frame::Transform(transform));
                transform *= to_kurbo_affine(*t);
            }
            DisplayItem::PushScrollOffset(scroll) => {
                stack.push(Frame::Sticky(transform, sticky));
                sticky = StickyCx {
                    scroll: Some(*scroll),
                    moved: Vec2::ZERO,
                    ..sticky
                };
            }
            DisplayItem::PushScrollerOffsets(offsets) => {
                stack.push(Frame::Sticky(transform, sticky));
                sticky.scrollers = Some(offsets);
            }
            DisplayItem::PushScroller(g) => {
                stack.push(Frame::Sticky(transform, sticky));
                let d = sticky.enter_scroller(g);
                transform *= kurbo::Affine::translate((f64::from(d.x), f64::from(d.y)));
            }
            DisplayItem::PushSticky(c) => {
                stack.push(Frame::Sticky(transform, sticky));
                let d = sticky.enter_sticky(c);
                transform *= kurbo::Affine::translate((f64::from(d.x), f64::from(d.y)));
            }
            DisplayItem::PushFixed(painted) => {
                stack.push(Frame::Sticky(transform, sticky));
                let d = sticky.enter_fixed(*painted);
                transform *= kurbo::Affine::translate((f64::from(d.x), f64::from(d.y)));
            }
            DisplayItem::List(sub) => {
                if nesting < MAX_LIST_NESTING {
                    encode_list(sub, transform, views, layers, videos, nesting + 1, sticky);
                }
            }
            DisplayItem::Pop => match stack.pop() {
                Some(Frame::Transform(prev)) => transform = prev,
                Some(Frame::Sticky(prev, cx)) => {
                    transform = prev;
                    sticky = cx;
                }
                Some(Frame::Layer(v, scope)) => {
                    layers.end(&scope);
                    views = v;
                }
                Some(Frame::Clip(v)) => {
                    layers.pop_clip();
                    views = v;
                }
                Some(Frame::Plain(v)) => views = v,
                None => {}
            },
        }
    }
    // Close anything left open so backends always see balanced layers.
    while let Some(frame) = stack.pop() {
        match frame {
            Frame::Layer(_, scope) => layers.end(&scope),
            Frame::Clip(_) => layers.pop_clip(),
            _ => {}
        }
    }
}

fn ring(outer: Rect, radii: CornerRadii, widths: crate::geom::Insets) -> BezPath {
    let mut path = to_bez(&Path::rounded_rect(outer, radii));
    let inner = outer.inset(widths);
    if !inner.is_empty() {
        path.extend(to_bez(&Path::rounded_rect(inner, radii.shrink(widths))));
    }
    path
}

fn encode_border(border: &Border, transform: kurbo::Affine, backend: &mut impl Backend) {
    let w = border.widths;
    if w.top <= 0.0 && w.right <= 0.0 && w.bottom <= 0.0 && w.left <= 0.0 {
        return;
    }
    let ring = ring(border.rect, border.radii, w);
    let [top, right, bottom, left] = border.colors;
    // One colour for the sides that are there (a side of no width, as the
    // bottom of a box broken across columns, has none): one fill, without
    // seams at the corners.
    let widths = [w.top, w.right, w.bottom, w.left];
    let mut present = border
        .colors
        .iter()
        .zip(widths)
        .filter(|&(_, width)| width > 0.0)
        .map(|(c, _)| *c);
    let first = present.next();
    if let Some(c) = first
        && present.all(|x| x == c)
    {
        backend.fill(
            &ring,
            Fill::EvenOdd,
            &peniko::Brush::Solid(to_color(c)),
            transform,
        );
        return;
    }
    // Different colours: clip the ring to one trapezoid per side.
    let o = border.rect;
    let i = o.inset(w);
    let sides = [
        (
            top,
            w.top,
            [
                o.origin(),
                Point::new(o.x1, o.y0),
                Point::new(i.x1, i.y0),
                i.origin(),
            ],
        ),
        (
            right,
            w.right,
            [
                Point::new(o.x1, o.y0),
                Point::new(o.x1, o.y1),
                Point::new(i.x1, i.y1),
                Point::new(i.x1, i.y0),
            ],
        ),
        (
            bottom,
            w.bottom,
            [
                Point::new(o.x1, o.y1),
                Point::new(o.x0, o.y1),
                Point::new(i.x0, i.y1),
                Point::new(i.x1, i.y1),
            ],
        ),
        (
            left,
            w.left,
            [
                Point::new(o.x0, o.y1),
                o.origin(),
                i.origin(),
                Point::new(i.x0, i.y1),
            ],
        ),
    ];
    for (color, width, quad) in sides {
        if width <= 0.0 || color.a == 0 {
            continue;
        }
        backend.push_layer(
            &to_bez(&Path::polygon(&quad)),
            Fill::NonZero,
            1.0,
            transform,
        );
        backend.fill(
            &ring,
            Fill::EvenOdd,
            &peniko::Brush::Solid(to_color(color)),
            transform,
        );
        backend.pop_layer();
    }
}

fn encode_shadow(shadow: &BoxShadow, transform: kurbo::Affine, backend: &mut impl Backend) {
    if shadow.color.a == 0 {
        return;
    }
    let std_dev = f64::from(shadow.blur.max(0.0)) / 2.0;
    let box_path = to_bez(&Path::rounded_rect(shadow.rect, shadow.radii));
    if shadow.inset {
        let inner = shadow
            .rect
            .translate(shadow.offset)
            .inflate(-shadow.spread, -shadow.spread);
        let radius = shadow.radii.grow(-shadow.spread).max();
        backend.push_layer(&box_path, Fill::NonZero, 1.0, transform);
        backend.blurred_rounded_rect(
            &box_path,
            kr(inner),
            f64::from(radius),
            std_dev.max(0.01),
            to_color(shadow.color),
            true,
            transform,
        );
        backend.pop_layer();
        return;
    }
    let rect = shadow
        .rect
        .translate(shadow.offset)
        .inflate(shadow.spread, shadow.spread);
    let radius = shadow.radii.grow(shadow.spread).max();
    // Clip out the box itself: a drop shadow is only visible outside it.
    let extent = (std_dev * 3.0) as f32 + 2.0;
    let outer = rect.union(&shadow.rect).inflate(extent, extent);
    let mut clip = to_bez(&Path::rect(outer));
    clip.extend(box_path.iter());
    backend.push_layer(&clip, Fill::EvenOdd, 1.0, transform);
    if std_dev <= 0.0 {
        let path = to_bez(&Path::rounded_rect(rect, CornerRadii::uniform(radius)));
        backend.fill(
            &path,
            Fill::NonZero,
            &peniko::Brush::Solid(to_color(shadow.color)),
            transform,
        );
    } else {
        let area = to_bez(&Path::rect(rect.inflate(extent, extent)));
        backend.blurred_rounded_rect(
            &area,
            kr(rect),
            f64::from(radius),
            std_dev,
            to_color(shadow.color),
            false,
            transform,
        );
    }
    backend.pop_layer();
}

/// What a display list costs the GPU rasterizer at one size (see
/// [`scene_stats`]).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SceneStats {
    /// Filled or stroked paths (shapes, shadows, images).
    pub paths: u32,
    /// Glyphs.
    pub glyphs: u32,
    /// Layers (clips, masks, opacity groups).
    pub layers: u32,
    /// Deepest layer nesting.
    pub max_depth: u32,
    /// 16×16 tiles that paths and layers cover on screen (summed).
    pub tiles: u64,
    /// 256×256 bins that paths and layers cover on screen (summed).
    pub bins: u64,
    /// Tiles covered by layers nested deeper than the GPU blend stack
    /// (summed per level beyond it): each needs a spill slot.
    pub spilled_tiles: u64,
}

/// Vello's blend stack depth before layers spill to memory.
const BLEND_STACK: u32 = 4;
/// Spill slots Vello has (its blend spill buffer: 2^20 words, 256 a tile).
const BLEND_SPILL_SLOTS: u64 = 1 << 12;
/// Tiles Vello can allocate per frame.
const VELLO_TILES: u64 = 1 << 21;
/// Words of per-tile commands Vello can write per frame.
const VELLO_PTCL: u64 = 1 << 23;
/// Binning entries Vello can write per frame.
const VELLO_BIN_DATA: u64 = 1 << 18;
/// Flattened line segments Vello can hold per frame.
const VELLO_LINES: u64 = 1 << 21;

impl SceneStats {
    /// Whether the scene fits the fixed buffers of the Vello GPU
    /// rasterizer (with a margin). A frame that does not fit is not drawn
    /// at all by Vello: the window would keep showing the previous one.
    pub fn fits_gpu(&self) -> bool {
        // Every covered tile costs a few commands, every glyph a few
        // tiles and commands.
        let glyphs = u64::from(self.glyphs);
        let tiles = self.tiles + glyphs * 4;
        let ptcl = self.tiles * 4 + glyphs * 16;
        let bins = self.bins + glyphs;
        let lines = glyphs * 64 + u64::from(self.paths + self.layers) * 32;
        self.spilled_tiles < BLEND_SPILL_SLOTS * 3 / 4
            && tiles < VELLO_TILES * 3 / 4
            && ptcl < VELLO_PTCL * 3 / 4
            && bins < VELLO_BIN_DATA * 3 / 4
            && lines < VELLO_LINES * 3 / 4
    }
}

/// A backend that counts what it is given (and forwards it to `inner`).
pub(crate) struct Counting<'a, B: Backend> {
    pub(crate) inner: &'a mut B,
    pub(crate) stats: SceneStats,
    depth: u32,
    view: kurbo::Rect,
}

impl<'a, B: Backend> Counting<'a, B> {
    pub(crate) fn new(inner: &'a mut B, size: (u32, u32)) -> Self {
        Counting {
            inner,
            stats: SceneStats::default(),
            depth: 0,
            view: kurbo::Rect::new(0.0, 0.0, f64::from(size.0), f64::from(size.1)),
        }
    }

    fn cover(&mut self, path: &BezPath, transform: kurbo::Affine) -> u64 {
        let b = transform
            .transform_rect_bbox(path.bounding_box())
            .intersect(self.view);
        if b.width() > 0.0 && b.height() > 0.0 {
            let t = ((b.width() / 16.0).ceil() * (b.height() / 16.0).ceil()) as u64;
            self.stats.tiles += t;
            self.stats.bins += ((b.width() / 256.0).ceil() * (b.height() / 256.0).ceil()) as u64;
            t
        } else {
            0
        }
    }

    fn layer(&mut self, clip: &BezPath, transform: kurbo::Affine) {
        self.stats.layers += 1;
        self.depth += 1;
        self.stats.max_depth = self.stats.max_depth.max(self.depth);
        let t = self.cover(clip, transform);
        if self.depth > BLEND_STACK {
            self.stats.spilled_tiles += t;
        }
    }
}

impl<B: Backend> Backend for Counting<'_, B> {
    fn fill(
        &mut self,
        path: &BezPath,
        rule: Fill,
        brush: &peniko::Brush,
        transform: kurbo::Affine,
    ) {
        self.stats.paths += 1;
        self.cover(path, transform);
        self.inner.fill(path, rule, brush, transform);
    }
    fn stroke(
        &mut self,
        path: &BezPath,
        stroke: &Stroke,
        brush: &peniko::Brush,
        transform: kurbo::Affine,
    ) {
        self.stats.paths += 1;
        self.cover(path, transform);
        self.inner.stroke(path, stroke, brush, transform);
    }
    fn blurred_rounded_rect(
        &mut self,
        area: &BezPath,
        rect: kurbo::Rect,
        radius: f64,
        std_dev: f64,
        color: PColor,
        invert: bool,
        transform: kurbo::Affine,
    ) {
        self.stats.paths += 1;
        self.cover(area, transform);
        self.inner
            .blurred_rounded_rect(area, rect, radius, std_dev, color, invert, transform);
    }
    fn glyphs(&mut self, run: &GlyphRun, brush: &peniko::Brush, transform: kurbo::Affine) {
        self.stats.glyphs += run.glyphs.len() as u32;
        self.inner.glyphs(run, brush, transform);
    }
    fn image(&mut self, image: &Image, transform: kurbo::Affine) {
        self.stats.paths += 1;
        let r = kurbo::Rect::new(
            0.0,
            0.0,
            f64::from(image.width()),
            f64::from(image.height()),
        );
        self.cover(&r.to_path(0.1), transform);
        self.inner.image(image, transform);
    }
    fn image_pattern(
        &mut self,
        image: &Image,
        area: &BezPath,
        brush: kurbo::Affine,
        repeat: (bool, bool),
        smoothing: ImageSmoothing,
        transform: kurbo::Affine,
    ) {
        self.stats.paths += 1;
        self.cover(area, transform);
        self.inner
            .image_pattern(image, area, brush, repeat, smoothing, transform);
    }
    fn video(
        &mut self,
        image: &Image,
        area: &BezPath,
        brush: kurbo::Affine,
        smoothing: ImageSmoothing,
        transform: kurbo::Affine,
    ) {
        self.stats.paths += 1;
        self.cover(area, transform);
        self.inner.video(image, area, brush, smoothing, transform);
    }
    fn push_mask_layer(&mut self, clip: &BezPath, transform: kurbo::Affine) {
        self.layer(clip, transform);
        self.inner.push_mask_layer(clip, transform);
    }
    fn push_layer(&mut self, clip: &BezPath, rule: Fill, opacity: f32, transform: kurbo::Affine) {
        self.layer(clip, transform);
        self.inner.push_layer(clip, rule, opacity, transform);
    }
    fn push_blend_layer(
        &mut self,
        clip: &BezPath,
        mode: peniko::BlendMode,
        transform: kurbo::Affine,
    ) {
        self.layer(clip, transform);
        self.inner.push_blend_layer(clip, mode, transform);
    }
    fn pop_layer(&mut self) {
        self.depth = self.depth.saturating_sub(1);
        self.inner.pop_layer();
    }
}

/// A backend that draws nothing.
struct Nothing;

impl Backend for Nothing {
    fn fill(&mut self, _: &BezPath, _: Fill, _: &peniko::Brush, _: kurbo::Affine) {}
    fn stroke(&mut self, _: &BezPath, _: &Stroke, _: &peniko::Brush, _: kurbo::Affine) {}
    fn blurred_rounded_rect(
        &mut self,
        _: &BezPath,
        _: kurbo::Rect,
        _: f64,
        _: f64,
        _: PColor,
        _: bool,
        _: kurbo::Affine,
    ) {
    }
    fn glyphs(&mut self, _: &GlyphRun, _: &peniko::Brush, _: kurbo::Affine) {}
    fn image(&mut self, _: &Image, _: kurbo::Affine) {}
    fn image_pattern(
        &mut self,
        _: &Image,
        _: &BezPath,
        _: kurbo::Affine,
        _: (bool, bool),
        _: ImageSmoothing,
        _: kurbo::Affine,
    ) {
    }
    fn video(
        &mut self,
        _: &Image,
        _: &BezPath,
        _: kurbo::Affine,
        _: ImageSmoothing,
        _: kurbo::Affine,
    ) {
    }
    fn push_mask_layer(&mut self, _: &BezPath, _: kurbo::Affine) {}
    fn push_layer(&mut self, _: &BezPath, _: Fill, _: f32, _: kurbo::Affine) {}
    fn push_blend_layer(&mut self, _: &BezPath, _: peniko::BlendMode, _: kurbo::Affine) {}
    fn pop_layer(&mut self) {}
}

/// Counts what drawing `list` at `scale` into a `size` target costs (what
/// the window and texture renderers hand to Vello).
pub fn scene_stats(list: &DisplayList, scale: f32, size: (u32, u32)) -> SceneStats {
    let mut nothing = Nothing;
    let mut counting = Counting::new(&mut nothing, size);
    encode(
        list,
        kurbo::Affine::scale(f64::from(scale)),
        size,
        &mut counting,
    );
    counting.stats
}

/// The scrollers under document point `point` of a page's display list
/// as the browser's compositor draws it (with the document scrolled to
/// `scroll` and the scrollers to `offsets`), outermost first: the scroller
/// groups ([`DisplayItem::PushScroller`]) around the topmost item drawn
/// there, or the innermost scroller whose clipped area contains the point
/// if nothing is drawn above it. Empty: no scroller there. A
/// [`DisplayItem::PushScrollerOffsets`] inside `list` starts another
/// document's scrollers (an out-of-process frame composited in): hits
/// inside it end with [`crate::scroll::FOREIGN_SCROLLER`] and its ids.
pub fn scroller_chain_at(
    list: &DisplayList,
    point: Point,
    scroll: Vec2,
    offsets: &ScrollerOffsets,
) -> Vec<u64> {
    let cx = StickyCx {
        scroll: Some(scroll),
        scrollers: Some(offsets),
        ..StickyCx::default()
    };
    let mut hit = Hit {
        point: kp(point),
        chain: Vec::new(),
        best: None,
    };
    hit.list(list, kurbo::Affine::IDENTITY, cx, 0);
    hit.best.unwrap_or_default()
}

/// The state of [`scroller_chain_at`].
struct Hit {
    point: kurbo::Point,
    /// The scroller groups open at the current item.
    chain: Vec<u64>,
    /// The chain of the topmost hit so far.
    best: Option<Vec<u64>>,
}

/// An open push while hit testing: what to restore at its `Pop`.
struct HitFrame<'a> {
    transform: kurbo::Affine,
    cx: StickyCx<'a>,
    /// The point was outside an enclosing clip.
    clipped: bool,
    chain: usize,
}

impl Hit {
    fn list<'a>(
        &mut self,
        list: &'a DisplayList,
        root: kurbo::Affine,
        mut cx: StickyCx<'a>,
        nesting: usize,
    ) {
        let mut transform = root;
        let mut local = transform.inverse() * self.point;
        let mut clipped = false;
        let mut stack: Vec<HitFrame<'a>> = Vec::new();
        let base = self.chain.len();
        let translate = |transform: &mut kurbo::Affine, d: Vec2| {
            *transform *= kurbo::Affine::translate((f64::from(d.x), f64::from(d.y)));
        };
        for item in list.items() {
            let frame = HitFrame {
                transform,
                cx,
                clipped,
                chain: self.chain.len(),
            };
            match item {
                DisplayItem::Pop => {
                    if let Some(f) = stack.pop() {
                        transform = f.transform;
                        cx = f.cx;
                        clipped = f.clipped;
                        self.chain.truncate(f.chain);
                        local = transform.inverse() * self.point;
                    }
                    continue;
                }
                DisplayItem::PushClip(shape, rule) => {
                    stack.push(frame);
                    if !clipped {
                        let w = shape_bez(shape).winding(local);
                        clipped = match rule {
                            FillRule::NonZero => w == 0,
                            FillRule::EvenOdd => w % 2 == 0,
                        };
                    }
                }
                // A mask's items are not drawn.
                DisplayItem::PushMask(_) => {
                    stack.push(frame);
                    clipped = true;
                }
                DisplayItem::PushOpacity(_) | DisplayItem::PushBlend(_) => stack.push(frame),
                DisplayItem::PushTransform(t) => {
                    stack.push(frame);
                    transform *= to_kurbo_affine(*t);
                }
                DisplayItem::PushScrollOffset(scroll) => {
                    stack.push(frame);
                    cx = StickyCx {
                        scroll: Some(*scroll),
                        moved: Vec2::ZERO,
                        ..cx
                    };
                }
                DisplayItem::PushScrollerOffsets(offsets) => {
                    stack.push(frame);
                    cx.scrollers = Some(offsets);
                    self.chain.push(crate::scroll::FOREIGN_SCROLLER);
                }
                DisplayItem::PushSticky(c) => {
                    stack.push(frame);
                    let d = cx.enter_sticky(c);
                    translate(&mut transform, d);
                }
                DisplayItem::PushFixed(painted) => {
                    stack.push(frame);
                    let d = cx.enter_fixed(*painted);
                    translate(&mut transform, d);
                }
                DisplayItem::PushScroller(g) => {
                    stack.push(frame);
                    let d = cx.enter_scroller(g);
                    translate(&mut transform, d);
                    self.chain.push(g.id);
                    // Inside the scroller's clip: over its scrollport.
                    if !clipped {
                        self.best = Some(self.chain.clone());
                    }
                }
                DisplayItem::List(sub) => {
                    if !clipped && nesting < MAX_LIST_NESTING {
                        self.list(sub, transform, cx, nesting + 1);
                    }
                    continue;
                }
                other => {
                    if !clipped
                        && let Some(b) = hit_bounds(other)
                        && b.contains(local)
                    {
                        self.best = Some(self.chain.clone());
                    }
                    continue;
                }
            }
            local = transform.inverse() * self.point;
        }
        self.chain.truncate(base);
    }
}

/// Where a scroller's scrollport is drawn (see [`scroller_ports`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollerPort {
    /// The scroller's id.
    pub id: u64,
    /// Its scrollport (the clip around its first scroller group), as an
    /// axis-aligned box.
    pub rect: Rect,
    /// The part of it the enclosing clips leave visible.
    pub visible: Rect,
}

/// The scrollports of the scrollers of a page's display list as the
/// browser's compositor draws it (as [`scroller_chain_at`]: document
/// scrolled to `scroll`, scrollers at `offsets`), in the list's
/// coordinates, in paint order; one per scroller (its first group).
/// Scrollers of other documents' lists (out-of-process frames) and those
/// clipped away are left out. For browser-drawn scrollbars.
pub fn scroller_ports(
    list: &DisplayList,
    scroll: Vec2,
    offsets: &ScrollerOffsets,
) -> Vec<ScrollerPort> {
    let cx = StickyCx {
        scroll: Some(scroll),
        scrollers: Some(offsets),
        ..StickyCx::default()
    };
    let mut out = Vec::new();
    let all = kurbo::Rect::new(-1.0e9, -1.0e9, 1.0e9, 1.0e9);
    ports(list, kurbo::Affine::IDENTITY, all, cx, 0, &mut out);
    out
}

fn ports<'a>(
    list: &'a DisplayList,
    root: kurbo::Affine,
    view: kurbo::Rect,
    mut cx: StickyCx<'a>,
    nesting: usize,
    out: &mut Vec<ScrollerPort>,
) {
    let mut transform = root;
    let mut visible = view;
    // (transform, cx, visible) to restore at each `Pop`; `None` for a
    // group whose items are not drawn (masks, other documents).
    let mut stack: Vec<(kurbo::Affine, StickyCx<'a>, kurbo::Rect)> = Vec::new();
    let mut hidden = 0usize;
    let items = list.items();
    for (i, item) in items.iter().enumerate() {
        if hidden > 0 {
            match item {
                DisplayItem::Pop => hidden -= 1,
                DisplayItem::PushClip(..)
                | DisplayItem::PushMask(_)
                | DisplayItem::PushOpacity(_)
                | DisplayItem::PushBlend(_)
                | DisplayItem::PushTransform(_)
                | DisplayItem::PushScrollOffset(_)
                | DisplayItem::PushSticky(_)
                | DisplayItem::PushFixed(_)
                | DisplayItem::PushScroller(_)
                | DisplayItem::PushScrollerOffsets(_) => hidden += 1,
                _ => {}
            }
            continue;
        }
        let frame = (transform, cx, visible);
        match item {
            DisplayItem::Pop => {
                if let Some((t, c, v)) = stack.pop() {
                    transform = t;
                    cx = c;
                    visible = v;
                }
            }
            DisplayItem::PushClip(shape, _) => {
                stack.push(frame);
                let b = transform.transform_rect_bbox(shape_bez(shape).bounding_box());
                visible = visible.intersect(b);
            }
            // A mask's items are not drawn; another document's scrollers
            // are not ours.
            DisplayItem::PushMask(_) | DisplayItem::PushScrollerOffsets(_) => hidden = 1,
            DisplayItem::PushOpacity(_) | DisplayItem::PushBlend(_) => stack.push(frame),
            DisplayItem::PushTransform(t) => {
                stack.push(frame);
                transform *= to_kurbo_affine(*t);
            }
            DisplayItem::PushScrollOffset(scroll) => {
                stack.push(frame);
                cx = StickyCx {
                    scroll: Some(*scroll),
                    moved: Vec2::ZERO,
                    ..cx
                };
            }
            DisplayItem::PushSticky(c) => {
                stack.push(frame);
                let d = cx.enter_sticky(c);
                transform *= kurbo::Affine::translate((f64::from(d.x), f64::from(d.y)));
            }
            DisplayItem::PushFixed(painted) => {
                stack.push(frame);
                let d = cx.enter_fixed(*painted);
                transform *= kurbo::Affine::translate((f64::from(d.x), f64::from(d.y)));
            }
            DisplayItem::PushScroller(g) => {
                stack.push(frame);
                if let Some(DisplayItem::PushClip(shape, _)) = i.checked_sub(1).map(|j| &items[j])
                    && !out.iter().any(|p: &ScrollerPort| p.id == g.id)
                    && visible.area() > 0.0
                {
                    let r = transform.transform_rect_bbox(shape_bez(shape).bounding_box());
                    let f = |r: kurbo::Rect| {
                        Rect::new(r.x0 as f32, r.y0 as f32, r.x1 as f32, r.y1 as f32)
                    };
                    out.push(ScrollerPort {
                        id: g.id,
                        rect: f(r),
                        visible: f(visible),
                    });
                }
                let d = cx.enter_scroller(g);
                transform *= kurbo::Affine::translate((f64::from(d.x), f64::from(d.y)));
            }
            DisplayItem::List(sub) if nesting < MAX_LIST_NESTING && visible.area() > 0.0 => {
                ports(sub, transform, visible, cx, nesting + 1, out);
            }
            _ => {}
        }
    }
}

/// The local area an item covers for hit testing (`None`: nothing).
fn hit_bounds(item: &DisplayItem) -> Option<kurbo::Rect> {
    match item {
        // Glyph boxes: from an ascent above to a descent below the
        // baseline (tighter than the drawing bounds).
        DisplayItem::Glyphs(run) => {
            let first = run.glyphs.first()?;
            let size = f64::from(run.size.abs());
            let (mut x0, mut x1) = (f64::from(first.x), f64::from(first.x));
            let (mut y0, mut y1) = (f64::from(first.y), f64::from(first.y));
            for g in &run.glyphs {
                x0 = x0.min(f64::from(g.x));
                x1 = x1.max(f64::from(g.x));
                y0 = y0.min(f64::from(g.y));
                y1 = y1.max(f64::from(g.y));
            }
            let (ox, oy) = (f64::from(run.origin.x), f64::from(run.origin.y));
            Some(kurbo::Rect::new(
                ox + x0,
                oy + y0 - size,
                ox + x1 + size * 0.6,
                oy + y1 + size * 0.3,
            ))
        }
        DisplayItem::RemoteFrame { rect, .. } => Some(kr(*rect)),
        other => item_bounds(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_showing_in_an_area() {
        let area = Rect::new(0.0, 0.0, 10.0, 10.0);
        let near = Rect::new(5.0, 5.0, 20.0, 20.0);
        let far = Rect::new(100.0, 100.0, 120.0, 120.0);
        let shows = |l: &DisplayList| items_showing_in(l.items(), Affine::IDENTITY, area);
        let mut l = DisplayList::new();
        l.fill_rect(far, Color::BLACK);
        l.fill_rect(near, Color::BLACK);
        assert_eq!(shows(&l), [false, true]);
        // A group with nothing left goes with its push and pop; a
        // transform counts.
        let mut l = DisplayList::new();
        l.push_transform(Affine::translate(200.0, 0.0));
        l.fill_rect(near, Color::BLACK);
        l.pop();
        l.push_transform(Affine::translate(-100.0, -100.0));
        l.fill_rect(far, Color::BLACK);
        l.fill_rect(near, Color::BLACK);
        l.pop();
        assert_eq!(shows(&l), [false, false, false, true, true, false, true]);
        // Clipped away.
        let mut l = DisplayList::new();
        l.push_clip(Shape::Rect(far));
        l.fill_rect(Rect::new(0.0, 0.0, 200.0, 200.0), Color::BLACK);
        l.pop();
        assert_eq!(shows(&l), [false; 3]);
        // A mask stays while its group does, though it draws elsewhere.
        let mask = |inside: Rect| {
            let mut l = DisplayList::new();
            l.push_opacity(0.5);
            l.fill_rect(inside, Color::BLACK);
            l.push(DisplayItem::PushMask(Shape::Rect(near)));
            l.fill_rect(far, Color::BLACK);
            l.pop();
            l.pop();
            l
        };
        assert_eq!(shows(&mask(near)), [true, true, true, false, true, true]);
        assert_eq!(shows(&mask(far)), [false; 6]);
        // What moves with the scroll offset is kept.
        let mut l = DisplayList::new();
        l.push(DisplayItem::PushFixed(crate::Vec2::new(0.0, 0.0)));
        l.fill_rect(far, Color::BLACK);
        l.pop();
        assert_eq!(shows(&l), [true; 3]);
        // Nested lists by what they draw.
        let mut sub = DisplayList::new();
        sub.fill_rect(far, Color::BLACK);
        let mut l = DisplayList::new();
        l.push_list(std::sync::Arc::new(sub));
        assert_eq!(shows(&l), [false]);
    }

    #[test]
    fn differences_between_lists() {
        let area = Rect::new(0.0, 0.0, 100.0, 100.0);
        let page = |scale: f32, dot: Color, extra: bool| {
            let mut inner = DisplayList::new();
            inner.fill_rect(Rect::new(0.0, 0.0, 90.0, 90.0), Color::BLACK);
            inner.push_transform(Affine::translate(20.0, 30.0));
            inner.push_transform(Affine::scale(scale));
            inner.fill_rect(Rect::new(0.0, 0.0, 10.0, 10.0), dot);
            inner.pop();
            inner.pop();
            if extra {
                inner.fill_rect(Rect::new(0.0, 0.0, 1.0, 1.0), dot);
            }
            let mut l = DisplayList::new();
            l.push_clip(Shape::Rect(area));
            l.push_list(std::sync::Arc::new(inner));
            l.pop();
            l
        };
        let base = page(1.0, Color::WHITE, false);
        let nowhere = Difference::Within(Vec::new());
        assert_eq!(difference(&base, &base.clone(), area), nowhere);
        let within = |other: &DisplayList| match difference(&base, other, area) {
            Difference::Within(r) if r.len() == 1 => {
                [r[0].x0, r[0].y0, r[0].x1, r[0].y1].map(f32::round)
            }
            d => panic!("{d:?}"),
        };
        assert_eq!(
            within(&page(1.0, Color::BLACK, false)),
            [20.0, 30.0, 30.0, 40.0]
        );
        // A transform: where the group was and is.
        assert_eq!(
            within(&page(2.0, Color::WHITE, false)),
            [20.0, 30.0, 40.0, 50.0]
        );
        // An item more, or less, at the end of a list.
        let more = page(1.0, Color::WHITE, true);
        assert_eq!(within(&more), [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(
            difference(&base, &more, area),
            difference(&more, &base, area)
        );
        // Outside the area.
        assert_eq!(
            difference(
                &base,
                &page(1.0, Color::BLACK, false),
                Rect::new(50.0, 50.0, 60.0, 60.0)
            ),
            nowhere
        );
        // Clipped away, and two changes apart.
        let page = |clip: Rect, dot: Color| {
            let mut l = DisplayList::new();
            l.push_clip(Shape::Rect(clip));
            l.fill_rect(Rect::new(0.0, 0.0, 10.0, 10.0), dot);
            l.fill_rect(Rect::new(80.0, 80.0, 90.0, 90.0), dot);
            l.pop();
            l
        };
        for (clip, changes) in [
            (area, 2),
            (Rect::new(0.0, 0.0, 50.0, 50.0), 1),
            (Rect::new(20.0, 20.0, 50.0, 50.0), 0),
        ] {
            match difference(&page(clip, Color::BLACK), &page(clip, Color::WHITE), area) {
                Difference::Within(r) => assert_eq!(r.len(), changes, "{clip:?}: {r:?}"),
                d => panic!("{d:?}"),
            }
        }
    }

    /// Items and groups that one of two lists has more are found, next to
    /// others that changed.
    #[test]
    fn differences_of_lists_with_inserted_items() {
        let area = Rect::new(0.0, 0.0, 200.0, 100.0);
        let square = |x: f32| Rect::new(x, 10.0, x + 10.0, 20.0);
        let page = |inserted: usize, opacity: f32, mask: bool| {
            let mut l = DisplayList::new();
            l.fill_rect(area, Color::WHITE);
            l.push_clip(Shape::Rect(Rect::new(0.0, 0.0, 190.0, 90.0)));
            for i in 0..inserted {
                l.push_clip(Shape::Rect(square(20.0)));
                l.push_opacity(0.1 * i as f32);
                l.fill_rect(area, Color::BLACK);
                l.pop();
                l.pop();
                l.fill_rect(square(40.0), Color::BLACK);
            }
            if mask {
                l.push_mask(Shape::Rect(area));
                l.pop();
            }
            for i in 0..3 {
                l.push_opacity(opacity);
                l.fill_rect(square(100.0 + 20.0 * i as f32), Color::BLACK);
                l.pop();
            }
            l.pop();
            l
        };
        let base = page(0, 0.5, false);
        for (other, want) in [
            (page(2, 0.5, false), vec![20.0]),
            (page(1, 0.7, false), vec![20.0, 100.0, 120.0, 140.0]),
        ] {
            for (a, b) in [(&base, &other), (&other, &base)] {
                let Difference::Within(r) = difference(a, b, area) else {
                    panic!("anywhere");
                };
                let left: Vec<f32> = r.iter().map(|r| r.x0.round()).collect();
                assert_eq!(left, want);
                assert_eq!((r[0].x1.round(), r[0].y1.round()), (50.0, 20.0));
            }
        }
        // A mask changes what is around it.
        assert_eq!(
            difference(&base, &page(0, 0.5, true), area),
            Difference::Anywhere
        );
    }

    /// Counts what reaches the backend.
    #[derive(Default)]
    struct Count {
        fills: usize,
        layers: usize,
    }

    impl Backend for Count {
        fn fill(&mut self, _: &BezPath, _: Fill, _: &peniko::Brush, _: kurbo::Affine) {
            self.fills += 1;
        }
        fn stroke(&mut self, _: &BezPath, _: &Stroke, _: &peniko::Brush, _: kurbo::Affine) {}
        fn blurred_rounded_rect(
            &mut self,
            _: &BezPath,
            _: kurbo::Rect,
            _: f64,
            _: f64,
            _: PColor,
            _: bool,
            _: kurbo::Affine,
        ) {
        }
        fn glyphs(&mut self, _: &GlyphRun, _: &peniko::Brush, _: kurbo::Affine) {}
        fn image(&mut self, _: &Image, _: kurbo::Affine) {}
        fn image_pattern(
            &mut self,
            _: &Image,
            _: &BezPath,
            _: kurbo::Affine,
            _: (bool, bool),
            _: ImageSmoothing,
            _: kurbo::Affine,
        ) {
        }
        fn video(
            &mut self,
            _: &Image,
            _: &BezPath,
            _: kurbo::Affine,
            _: ImageSmoothing,
            _: kurbo::Affine,
        ) {
            self.fills += 1;
        }
        fn push_mask_layer(&mut self, _: &BezPath, _: kurbo::Affine) {
            self.layers += 1;
        }
        fn push_layer(&mut self, _: &BezPath, _: Fill, _: f32, _: kurbo::Affine) {
            self.layers += 1;
        }
        fn push_blend_layer(&mut self, _: &BezPath, _: peniko::BlendMode, _: kurbo::Affine) {
            self.layers += 1;
        }
        fn pop_layer(&mut self) {
            self.layers -= 1;
        }
    }

    /// Opacity groups get layers only where they draw; invisible and
    /// opaque groups and clips covering the view get none.
    #[test]
    fn layers_are_only_as_large_as_needed() {
        let mut list = DisplayList::new();
        // A page-wide clip (no layer) around an opacity group with a small
        // box (a layer of that size), an invisible group and an opaque one.
        list.push_clip(Shape::Rect(Rect::new(-10.0, -10.0, 5000.0, 5000.0)));
        list.push_opacity(0.5);
        list.fill_rect(Rect::new(10.0, 10.0, 26.0, 26.0), Color::BLACK);
        list.pop();
        list.push_opacity(0.0);
        list.fill_rect(Rect::new(0.0, 0.0, 100.0, 100.0), Color::BLACK);
        list.pop();
        list.push_opacity(1.0);
        list.fill_rect(Rect::new(0.0, 0.0, 100.0, 100.0), Color::BLACK);
        list.pop();
        // An opacity group drawing only outside the view: nothing.
        list.push_opacity(0.5);
        list.fill_rect(Rect::new(0.0, 900.0, 100.0, 1000.0), Color::BLACK);
        list.pop();
        list.pop();
        let stats = scene_stats(&list, 1.0, (200, 100));
        assert_eq!((stats.paths, stats.layers), (2, 1), "{stats:?}");
        // The layer covers the box (plus a pixel), not the whole view.
        assert!(stats.tiles <= 4 + 4 + 49, "{stats:?}");
        assert!(stats.fits_gpu());
    }

    /// Deeply nested full-view layers overflow Vello's blend spill buffer:
    /// such scenes are reported as not fitting (the window draws them on
    /// the CPU instead of showing nothing).
    #[test]
    fn scenes_too_complex_for_vello_are_detected() {
        let mut list = DisplayList::new();
        for i in 0..8 {
            let o = 0.9 - i as f32 * 0.01;
            list.push_opacity(o);
            list.fill_rect(Rect::new(0.0, 0.0, 1920.0, 1200.0), Color::BLACK);
        }
        for _ in 0..8 {
            list.pop();
        }
        let stats = scene_stats(&list, 1.0, (1920, 1200));
        assert_eq!((stats.layers, stats.max_depth), (8, 8));
        assert!(!stats.fits_gpu(), "{stats:?}");
        let small = scene_stats(&list, 1.0, (300, 200));
        assert!(small.fits_gpu(), "{small:?}");
    }

    /// Only what can show in the viewport is encoded: a document's display
    /// list covers the whole page.
    #[test]
    fn items_outside_the_viewport_are_not_encoded() {
        let mut list = DisplayList::new();
        list.fill_rect(Rect::new(0.0, 0.0, 10.0, 10.0), Color::BLACK);
        list.fill_rect(Rect::new(0.0, 5000.0, 10.0, 5010.0), Color::BLACK);
        // A clipped group far below: skipped whole, its pushes balanced.
        list.push_clip(Shape::Rect(Rect::new(0.0, 3000.0, 100.0, 3100.0)));
        list.push_transform(Affine::translate(0.0, -2990.0));
        list.fill_rect(Rect::new(0.0, 3000.0, 10.0, 3010.0), Color::BLACK);
        list.pop();
        list.pop();
        // Scrolled into view by a transform: drawn.
        list.push_transform(Affine::translate(0.0, -4000.0));
        list.fill_rect(Rect::new(0.0, 4060.0, 10.0, 4070.0), Color::BLACK);
        list.pop();
        let mut count = Count::default();
        encode(&list, kurbo::Affine::IDENTITY, (200, 100), &mut count);
        assert_eq!((count.fills, count.layers), (2, 0));
        // At twice the scale the viewport covers half as much.
        let mut count = Count::default();
        encode(&list, kurbo::Affine::scale(2.0), (200, 100), &mut count);
        assert_eq!(count.fills, 1);
    }
}
