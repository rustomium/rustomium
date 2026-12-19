//! Immediate-mode raster surfaces for the Canvas 2D API (`<canvas>`,
//! `OffscreenCanvas`).
//!
//! A [`CanvasSurface`] owns a premultiplied RGBA8 bitmap. Drawing commands
//! are rasterized into it with Vello CPU:
//!
//! - `source-over` drawing without a shadow (nearly all drawing) is queued
//!   in a Vello CPU render context and rasterized onto the bitmap in one
//!   pass when the pixels are next needed (read back, painted, drawn
//!   elsewhere or composited in another mode). Clipping uses clip layers,
//!   one set per draw; under rectangular clips they are limited to the
//!   pixels the draw can touch, and left out where the clip covers all of
//!   them (see `Clipping`).
//! - Every other composite operation and shadows rasterize the source
//!   (the shape with its paint) into a transparent layer, which is then
//!   composited onto the bitmap pixel by pixel with the Porter-Duff /
//!   blend formulas of Compositing and Blending 1, across the whole clip
//!   region as the canvas specification requires, with the clip as an
//!   anti-aliased coverage mask.
//!
//! Geometry is given as plain data ([`CanvasPath`], [`Matrix`]); the
//! state machine of the 2D context (paths, styles, text layout) lives in
//! the engine's canvas crate.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use vello::kurbo::{self, BezPath, Cap, Join, Shape as _, Stroke};
use vello::peniko::{
    self, Color as PColor, ColorStop, Extend, Fill, ImageAlphaType, ImageBrush, ImageQuality,
    ImageSampler, InterpolationAlphaSpace,
};
use vello_cpu::{
    ImageSource, Level, PixelMetadata, Pixmap, RasterizerSettings, RenderContext, RenderSettings,
    Resources, TargetInit,
};

use crate::display_list::{FillRule, GlyphRun, LineCap, LineJoin};
use crate::image::{Image, RgbaImage};

pub use crate::canvas_filter::{FilterOp, TransferFn};

/// A 2D affine matrix `[a, b, c, d, e, f]` (the canvas `transform()` order):
/// `x' = a·x + c·y + e`, `y' = b·x + d·y + f`.
pub type Matrix = [f64; 6];

/// The identity matrix.
pub const IDENTITY: Matrix = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// Largest width or height of a canvas bitmap.
pub const MAX_SIDE: u32 = 32_767;

/// Largest number of pixels of a canvas bitmap (256 MiB of RGBA).
pub const MAX_AREA: u64 = 64 * 1024 * 1024;

/// `a · b` (apply `b` first).
pub fn multiply(a: &Matrix, b: &Matrix) -> Matrix {
    [
        a[0] * b[0] + a[2] * b[1],
        a[1] * b[0] + a[3] * b[1],
        a[0] * b[2] + a[2] * b[3],
        a[1] * b[2] + a[3] * b[3],
        a[0] * b[4] + a[2] * b[5] + a[4],
        a[1] * b[4] + a[3] * b[5] + a[5],
    ]
}

/// The inverse of `m`, if it is invertible.
pub fn invert(m: &Matrix) -> Option<Matrix> {
    let det = m[0] * m[3] - m[1] * m[2];
    if det == 0.0 || !det.is_finite() {
        return None;
    }
    let inv = [
        m[3] / det,
        -m[1] / det,
        -m[2] / det,
        m[0] / det,
        (m[2] * m[5] - m[3] * m[4]) / det,
        (m[1] * m[4] - m[0] * m[5]) / det,
    ];
    inv.iter().all(|v| v.is_finite()).then_some(inv)
}

/// Applies `m` to a point.
pub fn apply(m: &Matrix, x: f64, y: f64) -> (f64, f64) {
    (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
}

fn affine(m: &Matrix) -> kurbo::Affine {
    kurbo::Affine::new(*m)
}

/// A path element (absolute coordinates).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PathEl {
    /// Starts a subpath.
    MoveTo(f64, f64),
    /// A straight line.
    LineTo(f64, f64),
    /// A quadratic Bézier curve (control point, end point).
    QuadTo(f64, f64, f64, f64),
    /// A cubic Bézier curve (two control points, end point).
    CubicTo(f64, f64, f64, f64, f64, f64),
    /// Closes the current subpath.
    Close,
}

/// A path: a list of subpaths.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CanvasPath {
    /// The elements.
    pub els: Vec<PathEl>,
}

impl CanvasPath {
    /// An empty path.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the path has no elements.
    pub fn is_empty(&self) -> bool {
        self.els.is_empty()
    }

    /// The path with every point mapped by `m`.
    pub fn transformed(&self, m: &Matrix) -> CanvasPath {
        let p = |x: f64, y: f64| apply(m, x, y);
        let els = self
            .els
            .iter()
            .map(|el| match *el {
                PathEl::MoveTo(x, y) => {
                    let (x, y) = p(x, y);
                    PathEl::MoveTo(x, y)
                }
                PathEl::LineTo(x, y) => {
                    let (x, y) = p(x, y);
                    PathEl::LineTo(x, y)
                }
                PathEl::QuadTo(x1, y1, x, y) => {
                    let (x1, y1) = p(x1, y1);
                    let (x, y) = p(x, y);
                    PathEl::QuadTo(x1, y1, x, y)
                }
                PathEl::CubicTo(x1, y1, x2, y2, x, y) => {
                    let (x1, y1) = p(x1, y1);
                    let (x2, y2) = p(x2, y2);
                    let (x, y) = p(x, y);
                    PathEl::CubicTo(x1, y1, x2, y2, x, y)
                }
                PathEl::Close => PathEl::Close,
            })
            .collect();
        CanvasPath { els }
    }

    fn to_bez(&self) -> BezPath {
        let mut b = BezPath::new();
        let mut open = false;
        for el in &self.els {
            match *el {
                PathEl::MoveTo(x, y) => {
                    b.move_to((x, y));
                    open = true;
                }
                PathEl::LineTo(x, y) if open => b.line_to((x, y)),
                PathEl::QuadTo(x1, y1, x, y) if open => b.quad_to((x1, y1), (x, y)),
                PathEl::CubicTo(x1, y1, x2, y2, x, y) if open => {
                    b.curve_to((x1, y1), (x2, y2), (x, y));
                }
                PathEl::Close if open => b.close_path(),
                _ => {}
            }
        }
        b
    }

    /// The path with every subpath closed (as filling treats it).
    fn to_closed_bez(&self) -> BezPath {
        let mut b = BezPath::new();
        let mut open = false;
        for el in &self.els {
            match *el {
                PathEl::MoveTo(x, y) => {
                    if open {
                        b.close_path();
                    }
                    b.move_to((x, y));
                    open = true;
                }
                PathEl::LineTo(x, y) if open => b.line_to((x, y)),
                PathEl::QuadTo(x1, y1, x, y) if open => b.quad_to((x1, y1), (x, y)),
                PathEl::CubicTo(x1, y1, x2, y2, x, y) if open => {
                    b.curve_to((x1, y1), (x2, y2), (x, y));
                }
                PathEl::Close if open => {
                    b.close_path();
                    open = false;
                }
                _ => {}
            }
        }
        if open {
            b.close_path();
        }
        b
    }

    /// Whether `(x, y)` is inside the path filled with `rule`.
    pub fn contains(&self, x: f64, y: f64, rule: FillRule) -> bool {
        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        let b = self.to_closed_bez();
        let w = b.winding(kurbo::Point::new(x, y));
        let inside = match rule {
            FillRule::NonZero => w != 0,
            FillRule::EvenOdd => w % 2 != 0,
        };
        // Points exactly on an edge count as inside (the winding test
        // alone is ambiguous there).
        inside || on_outline(&b, x, y)
    }

    /// Whether `(x, y)` is inside the stroke of the path drawn with `style`
    /// (all in the same coordinate space).
    pub fn stroke_contains(&self, x: f64, y: f64, style: &StrokeParams) -> bool {
        if !x.is_finite() || !y.is_finite() || style.width.is_nan() || style.width <= 0.0 {
            return false;
        }
        let outline = kurbo::stroke(
            self.to_bez(),
            &style.to_kurbo(),
            &kurbo::StrokeOpts::default(),
            0.01,
        );
        let p = kurbo::Point::new(x, y);
        outline.winding(p) != 0 || on_outline(&outline, x, y)
    }

    /// The bounding box `(x0, y0, x1, y1)` of the control points.
    pub fn bounds(&self) -> Option<(f64, f64, f64, f64)> {
        let b = self.to_bez();
        if b.elements().is_empty() {
            return None;
        }
        let r = b.bounding_box();
        Some((r.x0, r.y0, r.x1, r.y1))
    }
}

fn on_outline(b: &BezPath, x: f64, y: f64) -> bool {
    use kurbo::ParamCurveNearest as _;
    let p = kurbo::Point::new(x, y);
    b.segments().any(|s| s.nearest(p, 1e-9).distance_sq < 1e-12)
}

/// Stroke parameters of the 2D context.
#[derive(Clone, Debug, PartialEq)]
pub struct StrokeParams {
    /// `lineWidth`.
    pub width: f64,
    /// `lineCap`.
    pub cap: LineCap,
    /// `lineJoin`.
    pub join: LineJoin,
    /// `miterLimit`.
    pub miter_limit: f64,
    /// The dash list (already doubled to an even length), empty for solid.
    pub dashes: Vec<f64>,
    /// `lineDashOffset`.
    pub dash_offset: f64,
}

impl Default for StrokeParams {
    fn default() -> Self {
        Self {
            width: 1.0,
            cap: LineCap::Butt,
            join: LineJoin::Miter,
            miter_limit: 10.0,
            dashes: Vec::new(),
            dash_offset: 0.0,
        }
    }
}

impl StrokeParams {
    fn to_kurbo(&self) -> Stroke {
        let mut s = Stroke::new(self.width)
            .with_caps(match self.cap {
                LineCap::Butt => Cap::Butt,
                LineCap::Round => Cap::Round,
                LineCap::Square => Cap::Square,
            })
            .with_join(match self.join {
                LineJoin::Miter => Join::Miter,
                LineJoin::Round => Join::Round,
                LineJoin::Bevel => Join::Bevel,
            })
            .with_miter_limit(self.miter_limit);
        if !self.dashes.is_empty() && self.dashes.iter().any(|&d| d > 0.0) {
            s = s.with_dashes(self.dash_offset, self.dashes.iter().copied());
        }
        s
    }
}

/// A colour: non-premultiplied sRGB components and alpha in 0–1.
pub type Rgba = [f32; 4];

/// The geometry of a [`CanvasGradient`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GradientGeometry {
    /// `createLinearGradient(x0, y0, x1, y1)`.
    Linear {
        /// Start x.
        x0: f64,
        /// Start y.
        y0: f64,
        /// End x.
        x1: f64,
        /// End y.
        y1: f64,
    },
    /// `createRadialGradient(x0, y0, r0, x1, y1, r1)`.
    Radial {
        /// Start circle centre x.
        x0: f64,
        /// Start circle centre y.
        y0: f64,
        /// Start radius.
        r0: f64,
        /// End circle centre x.
        x1: f64,
        /// End circle centre y.
        y1: f64,
        /// End radius.
        r1: f64,
    },
    /// `createConicGradient(angle, x, y)`.
    Conic {
        /// Start angle in radians (clockwise from the positive x axis).
        angle: f64,
        /// Centre x.
        x: f64,
        /// Centre y.
        y: f64,
    },
}

/// A gradient: geometry and colour stops in insertion order.
#[derive(Clone, Debug, PartialEq)]
pub struct CanvasGradient {
    /// Geometry.
    pub geometry: GradientGeometry,
    /// `(offset, colour)` stops, sorted by offset (stable).
    pub stops: Vec<(f32, Rgba)>,
}

/// A pattern: an image repeated in user space.
#[derive(Clone, Debug)]
pub struct CanvasPattern {
    /// The image.
    pub image: CanvasImage,
    /// Repeat horizontally.
    pub repeat_x: bool,
    /// Repeat vertically.
    pub repeat_y: bool,
    /// The pattern matrix (`setTransform()`).
    pub transform: Matrix,
}

/// How shapes are painted.
#[derive(Clone, Debug)]
pub enum CanvasPaint {
    /// A solid colour.
    Solid(Rgba),
    /// A gradient.
    Gradient(Arc<CanvasGradient>),
    /// A pattern.
    Pattern(Arc<CanvasPattern>),
}

/// An image that can be drawn into a canvas (decoded images, other
/// canvases, `ImageBitmap`s). Cheap to clone.
#[derive(Clone)]
pub struct CanvasImage {
    source: ImageSource,
    width: u32,
    height: u32,
}

impl std::fmt::Debug for CanvasImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CanvasImage")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

thread_local! {
    /// Decoded images converted for drawing, by [`Image::id`].
    static IMAGE_CACHE: RefCell<HashMap<u64, CanvasImage>> = RefCell::new(HashMap::new());
}

impl CanvasImage {
    /// The canvas form of a decoded image (converted once per image).
    pub fn from_image(image: &Image) -> Option<CanvasImage> {
        let (w, h) = (image.width(), image.height());
        if w == 0 || h == 0 || w > u32::from(u16::MAX) || h > u32::from(u16::MAX) {
            return None;
        }
        let id = image.id();
        if let Some(c) = IMAGE_CACHE.with(|c| c.borrow().get(&id).cloned()) {
            return Some(c);
        }
        let c = CanvasImage {
            source: ImageSource::from_peniko_image_data(&image.data),
            width: w,
            height: h,
        };
        IMAGE_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            if cache.len() >= 64 {
                cache.clear();
            }
            cache.insert(id, c.clone());
        });
        Some(c)
    }

    /// An image from premultiplied RGBA8 pixels.
    pub fn from_premultiplied(width: u32, height: u32, data: Vec<u8>) -> Option<CanvasImage> {
        let (w, h) = (u16::try_from(width).ok()?, u16::try_from(height).ok()?);
        if w == 0 || h == 0 || data.len() != width as usize * height as usize * 4 {
            return None;
        }
        let pixmap = Pixmap::from_parts(
            data,
            w,
            h,
            PixelMetadata {
                may_have_transparency: true,
                alpha_type: ImageAlphaType::AlphaPremultiplied,
            },
        );
        Some(CanvasImage {
            source: ImageSource::Pixmap(Arc::new(pixmap)),
            width,
            height,
        })
    }

    /// Width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// The premultiplied RGBA8 pixels (`None` for sources without CPU
    /// pixels).
    pub fn premultiplied_pixels(&self) -> Option<&[u8]> {
        match &self.source {
            ImageSource::Pixmap(p) => Some(p.data_as_u8_slice()),
            _ => None,
        }
    }
}

/// Composite operations (`globalCompositeOperation`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub enum CompositeOp {
    #[default]
    SourceOver,
    Clear,
    SourceIn,
    SourceOut,
    SourceAtop,
    DestinationOver,
    DestinationIn,
    DestinationOut,
    DestinationAtop,
    Lighter,
    Copy,
    Xor,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    Hue,
    Saturation,
    Color,
    Luminosity,
}

impl CompositeOp {
    /// Parses a `globalCompositeOperation` keyword.
    pub fn parse(s: &str) -> Option<CompositeOp> {
        use CompositeOp as C;
        Some(match s {
            "source-over" => C::SourceOver,
            "clear" => C::Clear,
            "source-in" => C::SourceIn,
            "source-out" => C::SourceOut,
            "source-atop" => C::SourceAtop,
            "destination-over" => C::DestinationOver,
            "destination-in" => C::DestinationIn,
            "destination-out" => C::DestinationOut,
            "destination-atop" => C::DestinationAtop,
            "lighter" => C::Lighter,
            "copy" => C::Copy,
            "xor" => C::Xor,
            "multiply" => C::Multiply,
            "screen" => C::Screen,
            "overlay" => C::Overlay,
            "darken" => C::Darken,
            "lighten" => C::Lighten,
            "color-dodge" => C::ColorDodge,
            "color-burn" => C::ColorBurn,
            "hard-light" => C::HardLight,
            "soft-light" => C::SoftLight,
            "difference" => C::Difference,
            "exclusion" => C::Exclusion,
            "hue" => C::Hue,
            "saturation" => C::Saturation,
            "color" => C::Color,
            "luminosity" => C::Luminosity,
            _ => return None,
        })
    }

    /// The keyword.
    pub fn name(self) -> &'static str {
        use CompositeOp as C;
        match self {
            C::SourceOver => "source-over",
            C::Clear => "clear",
            C::SourceIn => "source-in",
            C::SourceOut => "source-out",
            C::SourceAtop => "source-atop",
            C::DestinationOver => "destination-over",
            C::DestinationIn => "destination-in",
            C::DestinationOut => "destination-out",
            C::DestinationAtop => "destination-atop",
            C::Lighter => "lighter",
            C::Copy => "copy",
            C::Xor => "xor",
            C::Multiply => "multiply",
            C::Screen => "screen",
            C::Overlay => "overlay",
            C::Darken => "darken",
            C::Lighten => "lighten",
            C::ColorDodge => "color-dodge",
            C::ColorBurn => "color-burn",
            C::HardLight => "hard-light",
            C::SoftLight => "soft-light",
            C::Difference => "difference",
            C::Exclusion => "exclusion",
            C::Hue => "hue",
            C::Saturation => "saturation",
            C::Color => "color",
            C::Luminosity => "luminosity",
        }
    }

    /// Whether the operation changes destination pixels where the source
    /// is transparent (so it applies to the whole clip region).
    fn unbounded(self) -> bool {
        matches!(
            self,
            CompositeOp::Clear
                | CompositeOp::SourceIn
                | CompositeOp::SourceOut
                | CompositeOp::DestinationIn
                | CompositeOp::DestinationAtop
                | CompositeOp::Copy
        )
    }
}

/// A shadow (`shadowColor`, `shadowOffsetX/Y`, `shadowBlur`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shadow {
    /// Colour.
    pub color: Rgba,
    /// Horizontal offset in device pixels.
    pub offset_x: f64,
    /// Vertical offset in device pixels.
    pub offset_y: f64,
    /// Blur radius (`shadowBlur`).
    pub blur: f64,
}

impl Shadow {
    /// Whether shadows are drawn (canvas spec: a non-transparent colour
    /// and a blur or offset).
    pub fn visible(&self) -> bool {
        self.color[3] > 0.0 && (self.blur > 0.0 || self.offset_x != 0.0 || self.offset_y != 0.0)
    }
}

/// Image sampling (`imageSmoothingEnabled` / `imageSmoothingQuality`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Smoothing {
    /// Nearest neighbour.
    Off,
    /// Bilinear (`low`, `medium`).
    #[default]
    Bilinear,
    /// Bicubic (`high`).
    Bicubic,
}

impl Smoothing {
    fn quality(self) -> ImageQuality {
        match self {
            Smoothing::Off => ImageQuality::Low,
            Smoothing::Bilinear => ImageQuality::Medium,
            Smoothing::Bicubic => ImageQuality::High,
        }
    }
}

/// One clip path, in device space.
#[derive(Clone, Debug, PartialEq)]
pub struct ClipPath {
    /// The path.
    pub path: CanvasPath,
    /// The fill rule.
    pub rule: FillRule,
}

/// The clipping region: the intersection of its paths. `id` identifies the
/// list (equal ids must mean equal paths; 0 is the empty list).
#[derive(Clone, Debug, Default)]
pub struct Clip {
    /// Identity of this clip list.
    pub id: u64,
    /// The paths.
    pub paths: Arc<Vec<ClipPath>>,
}

/// The drawing state a command uses.
#[derive(Clone, Debug)]
pub struct DrawState<'a> {
    /// Current transformation matrix.
    pub transform: Matrix,
    /// `globalAlpha`.
    pub alpha: f32,
    /// `globalCompositeOperation`.
    pub op: CompositeOp,
    /// The clipping region.
    pub clip: &'a Clip,
    /// The shadow, if any.
    pub shadow: Option<Shadow>,
    /// Image sampling.
    pub smoothing: Smoothing,
    /// The filter (`ctx.filter`), applied before the shadow.
    pub filter: &'a [FilterOp],
}

/// What a command draws.
enum Cmd<'a> {
    /// Fill a device-space path.
    Fill(&'a BezPath, Fill),
    /// Stroke a user-space path.
    Stroke(&'a BezPath, &'a Stroke),
    /// Glyph runs placed by `text` (a user-space matrix), filled or
    /// stroked.
    Glyphs(&'a [GlyphRun], &'a Matrix, Option<&'a Stroke>),
    /// An image: source rectangle mapped onto a user-space destination.
    Image(&'a CanvasImage, kurbo::Rect, kurbo::Rect),
}

/// A device-space box `[x0, y0, x1, y1]` on whole pixels (infinite when
/// the extent is unknown).
type PixelBox = [f64; 4];

const UNBOUNDED: PixelBox = [
    f64::NEG_INFINITY,
    f64::NEG_INFINITY,
    f64::INFINITY,
    f64::INFINITY,
];

/// How a queued (`source-over`) draw is clipped.
///
/// The clip is part of the drawing state and applies to each drawing
/// operation: a draw with coverage `a` under clip coverage `c` leaves
/// `1 - c·a` of the backdrop. One clip layer per clip path and draw does
/// exactly that, but a layer costs in proportion to the clip's area, and a
/// chart draws thousands of points inside one chart-area clip. Leaving the
/// layers open across draws is not the same thing: two draws that overlap
/// on an anti-aliased clip edge leave `(1 - c·a1)(1 - c·a2)` one by one
/// but `1 - c·(a1 + a2 - a1·a2)` as a group.
///
/// What is the same thing, for a clip made of axis-aligned rectangles and
/// a draw whose pixels are known:
///
/// - where the clip covers every pixel of the draw fully, `c` is 1 and no
///   layer is needed;
/// - elsewhere, each rectangle can be cut down to the pixels of the draw:
///   the cut is on pixel boundaries, so `c` stays what it was on every
///   pixel the draw has coverage on.
#[derive(Debug, PartialEq)]
enum Clipping {
    /// Nothing of the draw is inside the clip.
    Skip,
    /// The clip covers every pixel of the draw fully.
    Unclipped,
    /// Rectangular clip paths, each limited to the pixels of the draw
    /// (this box).
    Local(PixelBox),
    /// The clip paths as they are.
    Full,
}

impl Clipping {
    /// The way to clip a draw that touches at most the pixels of `draw`.
    fn of(clip: &Clip, draw: impl FnOnce() -> PixelBox) -> Clipping {
        if clip.paths.is_empty() {
            return Clipping::Unclipped;
        }
        if !clip.paths.iter().all(|c| is_axis_aligned_rect(&c.path)) {
            return Clipping::Full;
        }
        let draw = draw();
        if draw == UNBOUNDED {
            return Clipping::Full;
        }
        let mut inside = true;
        for c in clip.paths.iter() {
            let Some(r) = axis_aligned_rect(&c.path) else {
                return Clipping::Full;
            };
            if local_clip(&r, &draw).is_none() {
                return Clipping::Skip;
            }
            // The pixels the rectangle covers fully.
            inside &= draw[0] >= r[0].ceil()
                && draw[1] >= r[1].ceil()
                && draw[2] <= r[2].floor()
                && draw[3] <= r[3].floor();
        }
        if inside {
            Clipping::Unclipped
        } else {
            Clipping::Local(draw)
        }
    }
}

/// The clip rectangle `r` cut down to the pixels of `draw` (`None` if
/// they share no area).
fn local_clip(r: &PixelBox, draw: &PixelBox) -> Option<kurbo::Rect> {
    let (x0, y0) = (r[0].max(draw[0]), r[1].max(draw[1]));
    let (x1, y1) = (r[2].min(draw[2]), r[3].min(draw[3]));
    (x0 < x1 && y0 < y1).then(|| kurbo::Rect::new(x0, y0, x1, y1))
}

fn is_axis_aligned_rect(path: &CanvasPath) -> bool {
    // Rectangles have a handful of elements; anything long is not one.
    path.els.len() <= 8 && axis_aligned_rect(path).is_some()
}

/// The rectangle `[x0, y0, x1, y1]` a path fills, if it is a single
/// axis-aligned rectangle (as `rect()` builds it).
fn axis_aligned_rect(path: &CanvasPath) -> Option<PixelBox> {
    let mut corners = [(0.0, 0.0); 5];
    let mut n = 0;
    let mut closed = false;
    let mut els = path.els.iter().peekable();
    while let Some(el) = els.next() {
        match *el {
            // A subpath of one point fills nothing.
            PathEl::MoveTo(..) if matches!(els.peek(), None | Some(PathEl::MoveTo(..))) => {}
            PathEl::MoveTo(x, y) if n == 0 => {
                corners[0] = (x, y);
                n = 1;
            }
            PathEl::LineTo(x, y) if (1..5).contains(&n) && !closed => {
                corners[n] = (x, y);
                n += 1;
            }
            PathEl::Close if n > 0 && !closed => closed = true,
            _ => return None,
        }
    }
    if n == 5 && corners[4] == corners[0] {
        n = 4;
    }
    let pts = &corners[..4];
    if n != 4 || !pts.iter().all(|p| p.0.is_finite() && p.1.is_finite()) {
        return None;
    }
    let axis = (pts[0].1 == pts[1].1
        && pts[1].0 == pts[2].0
        && pts[2].1 == pts[3].1
        && pts[3].0 == pts[0].0)
        || (pts[0].0 == pts[1].0
            && pts[1].1 == pts[2].1
            && pts[2].0 == pts[3].0
            && pts[3].1 == pts[0].1);
    if !axis {
        return None;
    }
    let xs = pts.iter().map(|p| p.0);
    let ys = pts.iter().map(|p| p.1);
    Some([
        xs.clone().fold(f64::INFINITY, f64::min),
        ys.clone().fold(f64::INFINITY, f64::min),
        xs.fold(f64::NEG_INFINITY, f64::max),
        ys.fold(f64::NEG_INFINITY, f64::max),
    ])
}

/// The pixels a command can touch, before clipping (with a pixel to spare
/// on each side).
fn cmd_bounds(cmd: &Cmd<'_>, st: &DrawState<'_>) -> PixelBox {
    let control_box = |path: &BezPath| {
        let mut r: Option<kurbo::Rect> = None;
        let mut add = |p: kurbo::Point| {
            r = Some(match r {
                None => kurbo::Rect::from_points(p, p),
                Some(r) => r.union_pt(p),
            });
        };
        for el in path.elements() {
            match *el {
                kurbo::PathEl::MoveTo(p) | kurbo::PathEl::LineTo(p) => add(p),
                kurbo::PathEl::QuadTo(a, p) => {
                    add(a);
                    add(p);
                }
                kurbo::PathEl::CurveTo(a, b, p) => {
                    add(a);
                    add(b);
                    add(p);
                }
                kurbo::PathEl::ClosePath => {}
            }
        }
        r
    };
    // How far a stroke reaches beyond the control box of its path.
    let reach = |stroke: &Stroke| {
        let mut k: f64 = 1.0;
        if stroke.join == Join::Miter {
            k = k.max(stroke.miter_limit);
        }
        if stroke.start_cap == Cap::Square || stroke.end_cap == Cap::Square {
            k = k.max(std::f64::consts::SQRT_2);
        }
        // Half a unit more for the tolerance of the stroker.
        stroke.width / 2.0 * k + 0.5
    };
    let r = match cmd {
        Cmd::Fill(path, _) => control_box(path),
        Cmd::Stroke(path, stroke) => control_box(path).map(|r| {
            let reach = reach(stroke);
            affine(&st.transform).transform_rect_bbox(r.inflate(reach, reach))
        }),
        Cmd::Image(_, _, d) => Some(affine(&st.transform).transform_rect_bbox(*d)),
        Cmd::Glyphs(runs, text, stroke) => {
            let mut all: Option<kurbo::Rect> = None;
            for run in runs.iter() {
                let (ox, oy) = (run.origin.x, run.origin.y);
                let glyphs = run.glyphs.iter().map(|g| (g.id, g.x + ox, g.y + oy));
                // Unknown extent (colour or bitmap glyphs): unbounded.
                let Some(b) = run.font.ink_bounds(run.size, glyphs) else {
                    return UNBOUNDED;
                };
                if let Some(b) = b {
                    let r = kurbo::Rect::new(
                        f64::from(b[0]),
                        f64::from(b[1]),
                        f64::from(b[2]),
                        f64::from(b[3]),
                    );
                    all = Some(all.map_or(r, |a| a.union(r)));
                }
            }
            let Some(mut r) = all else {
                // Nothing has an outline: nothing is drawn.
                return [0.0; 4];
            };
            if let Some(s) = stroke {
                let reach = reach(s);
                r = r.inflate(reach, reach);
            }
            Some((affine(&st.transform) * affine(text)).transform_rect_bbox(r))
        }
    };
    match r {
        Some(r) if r.x0.is_finite() && r.y0.is_finite() && r.x1.is_finite() && r.y1.is_finite() => {
            [
                r.x0.floor() - 1.0,
                r.y0.floor() - 1.0,
                r.x1.ceil() + 1.0,
                r.y1.ceil() + 1.0,
            ]
        }
        _ => UNBOUNDED,
    }
}

/// A canvas bitmap with its pending drawing.
pub struct CanvasSurface {
    width: u32,
    height: u32,
    pixmap: Pixmap,
    batch: Option<RenderContext>,
    pending: bool,
    /// Tests: clip every draw with the clip paths as they are (the
    /// reference for [`Clipping`]).
    #[cfg(test)]
    clip_per_draw: bool,
    /// Tests: shadows, filters and other composite operations over the
    /// whole bitmap (the reference for the bounded layers).
    #[cfg(test)]
    full_canvas: bool,
    resources: Resources,
    level: Level,
    version: u64,
    snapshot: Option<(u64, Image)>,
    shared: Option<(u64, CanvasImage)>,
    clip_mask: Option<(u64, Vec<u8>)>,
}

impl std::fmt::Debug for CanvasSurface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CanvasSurface")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

/// Whether a bitmap of `width` × `height` can be allocated.
pub fn size_ok(width: u32, height: u32) -> bool {
    width <= MAX_SIDE && height <= MAX_SIDE && u64::from(width) * u64::from(height) <= MAX_AREA
}

impl CanvasSurface {
    /// A transparent black bitmap, or `None` if the size is too large
    /// (zero sizes are allowed: nothing is drawn).
    pub fn new(width: u32, height: u32) -> Option<CanvasSurface> {
        if !size_ok(width, height) {
            return None;
        }
        Some(CanvasSurface {
            width,
            height,
            pixmap: Pixmap::new(width as u16, height as u16),
            batch: None,
            pending: false,
            #[cfg(test)]
            clip_per_draw: false,
            #[cfg(test)]
            full_canvas: false,
            resources: Resources::new(),
            level: Level::try_detect().unwrap_or(Level::baseline()),
            version: 0,
            snapshot: None,
            shared: None,
            clip_mask: None,
        })
    }

    /// Width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Changes with every modification of the pixels.
    pub fn version(&self) -> u64 {
        self.version
    }

    fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    fn touch(&mut self) {
        self.version += 1;
    }

    /// Clears to transparent black (dropping pending drawing).
    pub fn clear(&mut self) {
        if let Some(b) = self.batch.as_mut() {
            b.reset();
        }
        self.pending = false;
        self.pixmap.data_as_u8_slice_mut().fill(0);
        self.pixmap.set_may_have_transparency(true);
        self.touch();
    }

    fn batch(&mut self) -> &mut RenderContext {
        let (w, h, level) = (self.width as u16, self.height as u16, self.level);
        self.batch.get_or_insert_with(|| {
            RenderContext::new_with(
                w,
                h,
                RenderSettings {
                    level,
                    num_threads: 0,
                },
            )
        })
    }

    /// Rasterizes pending drawing into the bitmap.
    pub fn flush(&mut self) {
        if !self.pending {
            return;
        }
        self.pending = false;
        let Some(ctx) = self.batch.as_mut() else {
            return;
        };
        ctx.flush();
        ctx.render_with(
            &mut self.pixmap,
            &mut self.resources,
            RasterizerSettings {
                target_init: TargetInit::SrcOver,
                ..RasterizerSettings::default()
            },
        );
        ctx.reset();
        self.pixmap.set_may_have_transparency(true);
    }

    /// Fills a device-space path.
    pub fn fill_path(
        &mut self,
        path: &CanvasPath,
        rule: FillRule,
        paint: &CanvasPaint,
        st: &DrawState<'_>,
    ) {
        let b = path.to_bez();
        if b.elements().is_empty() {
            return;
        }
        self.draw(&Cmd::Fill(&b, fill_rule(rule)), paint, st);
    }

    /// Strokes a user-space path (drawn through `st.transform`).
    pub fn stroke_path(
        &mut self,
        path: &CanvasPath,
        style: &StrokeParams,
        paint: &CanvasPaint,
        st: &DrawState<'_>,
    ) {
        if style.width.is_nan() || style.width <= 0.0 || !style.width.is_finite() {
            return;
        }
        let b = path.to_bez();
        if b.elements().is_empty() {
            return;
        }
        let stroke = style.to_kurbo();
        self.draw(&Cmd::Stroke(&b, &stroke), paint, st);
    }

    /// Draws glyph runs (positioned in user space by `text`, then
    /// `st.transform`), filled or, with `stroke`, stroked.
    pub fn draw_glyphs(
        &mut self,
        runs: &[GlyphRun],
        text: &Matrix,
        stroke: Option<&StrokeParams>,
        paint: &CanvasPaint,
        st: &DrawState<'_>,
    ) {
        if runs.iter().all(|r| r.glyphs.is_empty()) {
            return;
        }
        match stroke {
            Some(s) => {
                if s.width.is_nan() || s.width <= 0.0 {
                    return;
                }
                let k = s.to_kurbo();
                self.draw(&Cmd::Glyphs(runs, text, Some(&k)), paint, st);
            }
            None => self.draw(&Cmd::Glyphs(runs, text, None), paint, st),
        }
    }

    /// Draws the `src` rectangle `(x, y, w, h)` of `image` into the
    /// user-space `dst` rectangle.
    pub fn draw_image(
        &mut self,
        image: &CanvasImage,
        src: [f64; 4],
        dst: [f64; 4],
        st: &DrawState<'_>,
    ) {
        let s = kurbo::Rect::new(src[0], src[1], src[0] + src[2], src[1] + src[3]);
        let d = kurbo::Rect::new(dst[0], dst[1], dst[0] + dst[2], dst[1] + dst[3]);
        if s.width() == 0.0 || s.height() == 0.0 || d.width() == 0.0 || d.height() == 0.0 {
            return;
        }
        // Drawn with an opaque white paint whose alpha is replaced by the
        // image (see `emit`).
        self.draw(&Cmd::Image(image, s, d), &CanvasPaint::Solid([1.0; 4]), st);
    }

    /// `clearRect()`: clears a user-space rectangle (within the clip).
    pub fn clear_rect(&mut self, x: f64, y: f64, w: f64, h: f64, transform: &Matrix, clip: &Clip) {
        if self.is_empty() {
            return;
        }
        let rect = CanvasPath {
            els: vec![
                PathEl::MoveTo(x, y),
                PathEl::LineTo(x + w, y),
                PathEl::LineTo(x + w, y + h),
                PathEl::LineTo(x, y + h),
                PathEl::Close,
            ],
        }
        .transformed(transform);
        let st = DrawState {
            transform: *transform,
            alpha: 1.0,
            op: CompositeOp::DestinationOut,
            clip,
            shadow: None,
            smoothing: Smoothing::Bilinear,
            filter: &[],
        };
        // The whole bitmap: drop everything.
        if clip.paths.is_empty() && covers_all(&rect, self.width, self.height) {
            self.clear();
            return;
        }
        self.fill_path(
            &rect,
            FillRule::NonZero,
            &CanvasPaint::Solid([0.0, 0.0, 0.0, 1.0]),
            &st,
        );
    }

    fn draw(&mut self, cmd: &Cmd<'_>, paint: &CanvasPaint, st: &DrawState<'_>) {
        if self.is_empty() || st.alpha.is_nan() || st.alpha <= 0.0 {
            return;
        }
        if !st.transform.iter().all(|v| v.is_finite()) || invert(&st.transform).is_none() {
            return;
        }
        let shadow = st.shadow.filter(Shadow::visible);
        if st.op == CompositeOp::SourceOver && shadow.is_none() && st.filter.is_empty() {
            let clipping = Clipping::of(st.clip, || cmd_bounds(cmd, st));
            #[cfg(test)]
            let clipping = if self.clip_per_draw && !st.clip.paths.is_empty() {
                Clipping::Full
            } else {
                clipping
            };
            if clipping == Clipping::Skip {
                // Nothing to draw, but still a drawing call for observers.
                self.touch();
                return;
            }
            let mut resources = std::mem::take(&mut self.resources);
            let ctx = self.batch();
            let mut layers = 0;
            if clipping != Clipping::Unclipped {
                for c in st.clip.paths.iter() {
                    ctx.set_transform(kurbo::Affine::IDENTITY);
                    let local = match &clipping {
                        Clipping::Local(draw) => {
                            axis_aligned_rect(&c.path).and_then(|r| local_clip(&r, draw))
                        }
                        _ => None,
                    };
                    match local {
                        Some(r) => {
                            ctx.set_fill_rule(Fill::NonZero);
                            ctx.push_clip_layer(&r.to_path(0.1));
                        }
                        None => {
                            ctx.set_fill_rule(fill_rule(c.rule));
                            ctx.push_clip_layer(&c.path.to_bez());
                        }
                    }
                    layers += 1;
                }
            }
            emit(ctx, &mut resources, cmd, paint, st, kurbo::Affine::IDENTITY);
            for _ in 0..layers {
                ctx.pop_layer();
            }
            self.resources = resources;
            self.pending = true;
            self.touch();
            return;
        }
        self.flush();
        let mask = self.clip_coverage(st.clip);
        #[cfg(test)]
        if self.full_canvas {
            self.draw_full(cmd, paint, st, shadow, mask.as_deref());
            return;
        }
        if st.filter.is_empty() {
            self.draw_layered(cmd, paint, st, shadow, mask.as_deref());
        } else {
            self.draw_filtered(cmd, paint, st, shadow, mask.as_deref());
        }
        self.pixmap.set_may_have_transparency(true);
        self.touch();
    }

    /// The reference for [`Self::draw_layered`] and
    /// [`Self::draw_filtered`]: every layer covers the whole bitmap.
    #[cfg(test)]
    fn draw_full(
        &mut self,
        cmd: &Cmd<'_>,
        paint: &CanvasPaint,
        st: &DrawState<'_>,
        shadow: Option<Shadow>,
        mask: Option<&[u8]>,
    ) {
        let (w, h) = (self.width, self.height);
        if !st.filter.is_empty() {
            self.draw_filtered_full(cmd, paint, st, shadow, mask);
            return;
        }
        let layer = self.render_layer(w, h, |ctx, res| {
            emit(ctx, res, cmd, paint, st, kurbo::Affine::IDENTITY);
        });
        if let Some(sh) = shadow {
            // The shadow is rendered offset, with room for the blur, so
            // shapes outside the bitmap still cast it.
            let sigma = sh.blur / 2.0;
            let pad = ((sigma * 3.0).ceil() as u32 + 1).min(4096);
            let (pw, ph) = (w + 2 * pad, h + 2 * pad);
            if pw <= u32::from(u16::MAX) && ph <= u32::from(u16::MAX) {
                let (ox, oy) = (sh.offset_x.round(), sh.offset_y.round());
                let device = kurbo::Affine::translate((f64::from(pad) + ox, f64::from(pad) + oy));
                let padded = self.render_layer(pw, ph, |ctx, res| {
                    emit(ctx, res, cmd, paint, st, device);
                });
                let s = shadow_layer(&padded, pw, ph, pad, w, h, &sh, (0, 0));
                composite(&mut self.pixmap, &s, st.op, mask);
            }
        }
        composite(&mut self.pixmap, &layer, st.op, mask);
        self.pixmap.set_may_have_transparency(true);
        self.touch();
    }

    /// The reference for [`Self::draw_filtered`].
    #[cfg(test)]
    fn draw_filtered_full(
        &mut self,
        cmd: &Cmd<'_>,
        paint: &CanvasPaint,
        st: &DrawState<'_>,
        shadow: Option<Shadow>,
        mask: Option<&[u8]>,
    ) {
        let (w, h) = (self.width, self.height);
        let mut pad = crate::canvas_filter::filter_extent(st.filter);
        if let Some(sh) = &shadow {
            let s = (sh.blur / 2.0 * 3.0).ceil() + sh.offset_x.abs().max(sh.offset_y.abs());
            pad += if s.is_finite() {
                (s as u32).min(1024)
            } else {
                1024
            };
        }
        if w + 2 * pad > u32::from(u16::MAX) || h + 2 * pad > u32::from(u16::MAX) {
            pad = 0;
        }
        let (pw, ph) = (w + 2 * pad, h + 2 * pad);
        let opaque = DrawState {
            alpha: 1.0,
            ..st.clone()
        };
        let device = kurbo::Affine::translate((f64::from(pad), f64::from(pad)));
        let mut padded = self.render_layer(pw, ph, |ctx, res| {
            emit(ctx, res, cmd, paint, &opaque, device);
        });
        crate::canvas_filter::apply_filters(&mut padded, pw, ph, st.filter);
        if st.alpha < 1.0 {
            for v in &mut padded {
                *v = (f32::from(*v) * st.alpha).round() as u8;
            }
        }
        if let Some(sh) = shadow {
            let offset = (sh.offset_x.round() as i64, sh.offset_y.round() as i64);
            let s = shadow_layer(&padded, pw, ph, pad, w, h, &sh, offset);
            composite(&mut self.pixmap, &s, st.op, mask);
        }
        let (pw, pad) = (pw as usize, pad as usize);
        let mut layer = Vec::with_capacity(w as usize * h as usize * 4);
        for y in 0..h as usize {
            let start = ((y + pad) * pw + pad) * 4;
            layer.extend_from_slice(&padded[start..start + w as usize * 4]);
        }
        composite(&mut self.pixmap, &layer, st.op, mask);
        self.pixmap.set_may_have_transparency(true);
        self.touch();
    }

    /// Draws with a shadow or a composite operation other than
    /// `source-over` (HTML canvas drawing model: the shadow, then the
    /// shape, each composited within the clip).
    ///
    /// Layers cover only the pixels the draw can reach: the bounds of the
    /// command on the bitmap, and for the shadow those bounds offset and
    /// widened by the blur (rendered from wherever the shape lies, on the
    /// bitmap or not). An unbounded operation still applies to the whole
    /// bitmap, where the layer is transparent.
    fn draw_layered(
        &mut self,
        cmd: &Cmd<'_>,
        paint: &CanvasPaint,
        st: &DrawState<'_>,
        shadow: Option<Shadow>,
        mask: Option<&[u8]>,
    ) {
        let canvas = IBox::new(0, 0, i64::from(self.width), i64::from(self.height));
        let bounds = IBox::from_pixel_box(cmd_bounds(cmd, st));
        let within = |b: IBox| bounds.map_or(b, |c| b.intersect(c));
        let plan = shadow.and_then(|sh| {
            // The shadow is rendered offset, with room for the blur, so
            // shapes outside the bitmap still cast it.
            let sigma = sh.blur / 2.0;
            let pad = ((sigma * 3.0).ceil() as u32 + 1).min(4096);
            let (pw, ph) = (self.width + 2 * pad, self.height + 2 * pad);
            if pw > u32::from(u16::MAX) || ph > u32::from(u16::MAX) {
                return None;
            }
            let plan = ShadowPlan::new(sh, pw.max(ph))?;
            let (ox, oy) = plan.offset;
            // The shape pixels the shadow comes from.
            Some((plan, canvas.inflate(i64::from(pad)).translate(-ox, -oy)))
        });
        let shape_box = within(canvas);
        // Where the shadow lands, and the shape pixels it comes from.
        let shadow_boxes = plan.as_ref().map(|(p, limit)| {
            let r = p.reach();
            let (ox, oy) = p.offset;
            let out = within(*limit)
                .translate(ox, oy)
                .inflate(r)
                .intersect(canvas);
            let src = within(out.translate(-ox, -oy).inflate(r).intersect(*limit));
            (out, src)
        });
        let render = |this: &mut Self, at: IBox| {
            let px = this.render_box(at, |ctx, res, device| {
                emit(ctx, res, cmd, paint, st, device);
            });
            Layer { px, at }
        };
        // One layer for the shape and its shadow when the two overlap
        // enough, else one each.
        let (layer, source) = match shadow_boxes {
            Some((_, src)) if src.is_empty() || shape_box.contains_box(src) => {
                (render(self, shape_box), None)
            }
            Some((_, src)) => {
                let hull = shape_box.hull(src);
                let fits = hull.w() <= i64::from(u16::MAX) && hull.h() <= i64::from(u16::MAX);
                if shape_box.is_empty() || (fits && hull.area() <= shape_box.area() + src.area()) {
                    let hull = if shape_box.is_empty() { src } else { hull };
                    (render(self, hull), None)
                } else {
                    (render(self, shape_box), Some(render(self, src)))
                }
            }
            None => (render(self, shape_box), None),
        };
        if let (Some((plan, limit)), Some((out, _))) = (&plan, shadow_boxes) {
            let src = source.as_ref().unwrap_or(&layer);
            let s = shadow_box(src, *limit, plan, out);
            composite_box(&mut self.pixmap, canvas, &s, out, st.op, mask);
        }
        composite_box(&mut self.pixmap, canvas, &layer.px, layer.at, st.op, mask);
    }

    /// Draws with a filter (HTML canvas drawing model): the shape is
    /// rendered with room around the bitmap for what the filter pulls in,
    /// filtered, multiplied by `globalAlpha`, shadowed and composited.
    ///
    /// When the filter leaves transparent pixels transparent beyond a known
    /// reach, the layer covers only the bounds of the command widened by
    /// that reach.
    fn draw_filtered(
        &mut self,
        cmd: &Cmd<'_>,
        paint: &CanvasPaint,
        st: &DrawState<'_>,
        shadow: Option<Shadow>,
        mask: Option<&[u8]>,
    ) {
        let (w, h) = (self.width, self.height);
        let canvas = IBox::new(0, 0, i64::from(w), i64::from(h));
        let mut pad = crate::canvas_filter::filter_extent(st.filter);
        if let Some(sh) = &shadow {
            let s = (sh.blur / 2.0 * 3.0).ceil() + sh.offset_x.abs().max(sh.offset_y.abs());
            pad += if s.is_finite() {
                (s as u32).min(1024)
            } else {
                1024
            };
        }
        if w + 2 * pad > u32::from(u16::MAX) || h + 2 * pad > u32::from(u16::MAX) {
            pad = 0;
        }
        let (pw, ph) = (w + 2 * pad, h + 2 * pad);
        // What the filter can see: the bitmap and the room around it.
        let limit = canvas.inflate(i64::from(pad));
        let at = match (
            IBox::from_pixel_box(cmd_bounds(cmd, st)),
            crate::canvas_filter::filter_reach(st.filter),
        ) {
            (Some(b), Some(reach)) => b.inflate(i64::from(reach)).intersect(limit),
            _ => limit,
        };
        let opaque = DrawState {
            alpha: 1.0,
            ..st.clone()
        };
        let mut px = self.render_box(at, |ctx, res, device| {
            emit(ctx, res, cmd, paint, &opaque, device);
        });
        if !at.is_empty() {
            crate::canvas_filter::apply_filters(&mut px, at.w() as u32, at.h() as u32, st.filter);
        }
        if st.alpha < 1.0 {
            for v in &mut px {
                *v = (f32::from(*v) * st.alpha).round() as u8;
            }
        }
        let layer = Layer { px, at };
        if let Some(plan) = shadow.and_then(|sh| ShadowPlan::new(sh, pw.max(ph))) {
            let (ox, oy) = plan.offset;
            let out = at.translate(ox, oy).inflate(plan.reach()).intersect(canvas);
            let s = shadow_box(&layer, limit, &plan, out);
            composite_box(&mut self.pixmap, canvas, &s, out, st.op, mask);
        }
        composite_box(&mut self.pixmap, canvas, &layer.px, layer.at, st.op, mask);
    }

    /// Renders the bitmap box `at` (which may extend past the bitmap) into
    /// a fresh transparent layer; `f` draws through the device transform
    /// it is given.
    fn render_box(
        &mut self,
        at: IBox,
        f: impl FnOnce(&mut RenderContext, &mut Resources, kurbo::Affine),
    ) -> Vec<u8> {
        if at.is_empty() {
            return Vec::new();
        }
        let device = kurbo::Affine::translate((-at.x0 as f64, -at.y0 as f64));
        self.render_layer(at.w() as u32, at.h() as u32, |ctx, res| f(ctx, res, device))
    }

    /// Renders into a fresh transparent layer of `w` × `h`.
    fn render_layer(
        &mut self,
        w: u32,
        h: u32,
        f: impl FnOnce(&mut RenderContext, &mut Resources),
    ) -> Vec<u8> {
        let (w, h) = (w as u16, h as u16);
        let mut ctx = RenderContext::new_with(
            w,
            h,
            RenderSettings {
                level: self.level,
                num_threads: 0,
            },
        );
        f(&mut ctx, &mut self.resources);
        ctx.flush();
        let mut pixmap = Pixmap::new(w, h);
        ctx.render_with(
            &mut pixmap,
            &mut self.resources,
            RasterizerSettings {
                target_init: TargetInit::Clear(PColor::TRANSPARENT),
                ..RasterizerSettings::default()
            },
        );
        pixmap.data_as_u8_slice().to_vec()
    }

    /// The anti-aliased coverage (0–255 per pixel) of the clip region, or
    /// `None` when nothing is clipped.
    fn clip_coverage(&mut self, clip: &Clip) -> Option<Vec<u8>> {
        if clip.paths.is_empty() {
            return None;
        }
        if let Some((id, m)) = &self.clip_mask
            && *id == clip.id
        {
            return Some(m.clone());
        }
        let mut mask: Option<Vec<u8>> = None;
        for c in clip.paths.iter() {
            let b = c.path.to_bez();
            let (w, h) = (self.width, self.height);
            let layer = self.render_layer(w, h, |ctx, _| {
                ctx.set_fill_rule(fill_rule(c.rule));
                ctx.set_paint(PColor::WHITE);
                ctx.fill_path(&b);
            });
            let cov: Vec<u8> = layer.as_chunks::<4>().0.iter().map(|p| p[3]).collect();
            mask = Some(match mask {
                None => cov,
                Some(m) => m.iter().zip(&cov).map(|(&a, &b)| mul255(a, b)).collect(),
            });
        }
        let mask = mask.unwrap_or_default();
        self.clip_mask = Some((clip.id, mask.clone()));
        Some(mask)
    }

    /// `getImageData()`: the non-premultiplied RGBA pixels of a rectangle
    /// (pixels outside the bitmap are transparent black).
    pub fn get_image_data(&mut self, x: i64, y: i64, w: u32, h: u32) -> Vec<u8> {
        self.flush();
        let mut out = vec![0u8; w as usize * h as usize * 4];
        let data = self.pixmap.data_as_u8_slice();
        let (bw, bh) = (i64::from(self.width), i64::from(self.height));
        for row in 0..i64::from(h) {
            let sy = y + row;
            if sy < 0 || sy >= bh {
                continue;
            }
            let x0 = x.max(0);
            let x1 = (x + i64::from(w)).min(bw);
            for sx in x0..x1 {
                let si = ((sy * bw + sx) * 4) as usize;
                let di = ((row * i64::from(w) + (sx - x)) * 4) as usize;
                let px = unpremultiply([data[si], data[si + 1], data[si + 2], data[si + 3]]);
                out[di..di + 4].copy_from_slice(&px);
            }
        }
        out
    }

    /// `putImageData()`: writes non-premultiplied RGBA `data` (`w` × `h`)
    /// with its origin at `(dx, dy)`, limited to the dirty rectangle
    /// `(x, y, w, h)` in data coordinates.
    #[allow(clippy::too_many_arguments)]
    pub fn put_image_data(
        &mut self,
        data: &[u8],
        w: u32,
        h: u32,
        dx: i64,
        dy: i64,
        dirty: (i64, i64, i64, i64),
    ) {
        if data.len() < w as usize * h as usize * 4 {
            return;
        }
        self.flush();
        let (mut x0, mut y0, mut dw, mut dh) = dirty;
        if dw < 0 {
            x0 += dw;
            dw = -dw;
        }
        if dh < 0 {
            y0 += dh;
            dh = -dh;
        }
        let x1 = (x0 + dw).min(i64::from(w));
        let y1 = (y0 + dh).min(i64::from(h));
        let x0 = x0.max(0);
        let y0 = y0.max(0);
        let (bw, bh) = (i64::from(self.width), i64::from(self.height));
        let px = self.pixmap.data_as_u8_slice_mut();
        let mut any = false;
        for sy in y0..y1 {
            let ty = dy + sy;
            if ty < 0 || ty >= bh {
                continue;
            }
            for sx in x0..x1 {
                let tx = dx + sx;
                if tx < 0 || tx >= bw {
                    continue;
                }
                let si = ((sy * i64::from(w) + sx) * 4) as usize;
                let di = ((ty * bw + tx) * 4) as usize;
                let p = premultiply([data[si], data[si + 1], data[si + 2], data[si + 3]]);
                px[di..di + 4].copy_from_slice(&p);
                any = true;
            }
        }
        if any {
            self.pixmap.set_may_have_transparency(true);
            self.touch();
        }
    }

    /// The pixels as an image for display (non-premultiplied, cached per
    /// version).
    pub fn snapshot(&mut self) -> Option<Image> {
        if self.is_empty() {
            return None;
        }
        self.flush();
        if let Some((v, i)) = &self.snapshot
            && *v == self.version
        {
            return Some(i.clone());
        }
        // The bitmap as the rasterizer left it (premultiplied): a copy, no
        // conversion per pixel.
        let image = Image::from_premultiplied_rgba(RgbaImage {
            width: self.width,
            height: self.height,
            data: self.pixmap.data_as_u8_slice().to_vec(),
        });
        self.snapshot = Some((self.version, image.clone()));
        Some(image)
    }

    /// The pixels as a drawable image (premultiplied, cached per version).
    pub fn as_canvas_image(&mut self) -> Option<CanvasImage> {
        if self.is_empty() {
            return None;
        }
        self.flush();
        if let Some((v, i)) = &self.shared
            && *v == self.version
        {
            return Some(i.clone());
        }
        let image = CanvasImage::from_premultiplied(
            self.width,
            self.height,
            self.pixmap.data_as_u8_slice().to_vec(),
        )?;
        self.shared = Some((self.version, image.clone()));
        Some(image)
    }

    /// The non-premultiplied RGBA pixels.
    pub fn unpremultiplied(&mut self) -> Vec<u8> {
        self.flush();
        self.pixmap
            .data_as_u8_slice()
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|&p| unpremultiply(p))
            .collect()
    }

    /// Replaces the pixels with premultiplied RGBA8 `data` of the same size
    /// (`transferFromImageBitmap()`, copies between canvases).
    pub fn set_premultiplied(&mut self, data: &[u8]) {
        if data.len() != self.width as usize * self.height as usize * 4 {
            return;
        }
        if let Some(b) = self.batch.as_mut() {
            b.reset();
        }
        self.pending = false;
        self.pixmap.data_as_u8_slice_mut().copy_from_slice(data);
        self.pixmap.set_may_have_transparency(true);
        self.touch();
    }

    /// Encodes the pixels as PNG.
    pub fn to_png(&mut self) -> Option<Vec<u8>> {
        if self.is_empty() {
            return None;
        }
        let data = self.unpremultiplied();
        RgbaImage {
            width: self.width,
            height: self.height,
            data,
        }
        .to_png()
        .ok()
    }
}

fn covers_all(rect: &CanvasPath, w: u32, h: u32) -> bool {
    // An axis-aligned rectangle containing the whole bitmap.
    let pts: Vec<(f64, f64)> = rect
        .els
        .iter()
        .filter_map(|e| match *e {
            PathEl::MoveTo(x, y) | PathEl::LineTo(x, y) => Some((x, y)),
            _ => None,
        })
        .collect();
    if pts.len() != 4 {
        return false;
    }
    let axis = (pts[0].1 == pts[1].1
        && pts[1].0 == pts[2].0
        && pts[2].1 == pts[3].1
        && pts[3].0 == pts[0].0)
        || (pts[0].0 == pts[1].0
            && pts[1].1 == pts[2].1
            && pts[2].0 == pts[3].0
            && pts[3].1 == pts[0].1);
    if !axis {
        return false;
    }
    let xs = pts.iter().map(|p| p.0);
    let ys = pts.iter().map(|p| p.1);
    let x0 = xs.clone().fold(f64::INFINITY, f64::min);
    let x1 = xs.fold(f64::NEG_INFINITY, f64::max);
    let y0 = ys.clone().fold(f64::INFINITY, f64::min);
    let y1 = ys.fold(f64::NEG_INFINITY, f64::max);
    x0 <= 0.0 && y0 <= 0.0 && x1 >= f64::from(w) && y1 >= f64::from(h)
}

fn fill_rule(r: FillRule) -> Fill {
    match r {
        FillRule::NonZero => Fill::NonZero,
        FillRule::EvenOdd => Fill::EvenOdd,
    }
}

fn pcolor(c: Rgba, alpha: f32) -> PColor {
    PColor::new([c[0], c[1], c[2], (c[3] * alpha).clamp(0.0, 1.0)])
}

/// Sets the paint (defined in user space mapped by `paint_tf`), or returns
/// false when nothing is painted. Patterns that do not repeat on an axis
/// push a clip layer (returned true in the second element; pop it after
/// drawing).
fn set_paint(
    ctx: &mut RenderContext,
    paint: &CanvasPaint,
    alpha: f32,
    paint_tf: kurbo::Affine,
    geom_tf: kurbo::Affine,
    smoothing: Smoothing,
) -> Option<bool> {
    match paint {
        CanvasPaint::Solid(c) => {
            ctx.set_paint(pcolor(*c, alpha));
            ctx.reset_paint_transform();
            Some(false)
        }
        CanvasPaint::Gradient(g) => {
            if g.stops.is_empty() {
                return None;
            }
            let mut grad = match g.geometry {
                GradientGeometry::Linear { x0, y0, x1, y1 } => {
                    if x0 == x1 && y0 == y1 {
                        return None;
                    }
                    peniko::Gradient::new_linear((x0, y0), (x1, y1))
                }
                GradientGeometry::Radial {
                    x0,
                    y0,
                    r0,
                    x1,
                    y1,
                    r1,
                } => {
                    if x0 == x1 && y0 == y1 && r0 == r1 {
                        return None;
                    }
                    peniko::Gradient::new_two_point_radial((x0, y0), r0 as f32, (x1, y1), r1 as f32)
                }
                GradientGeometry::Conic { .. } => {
                    peniko::Gradient::new_sweep((0.0, 0.0), 0.0, std::f32::consts::TAU)
                }
            };
            grad.extend = Extend::Pad;
            grad.interpolation_alpha_space = InterpolationAlphaSpace::Unpremultiplied;
            let mut stops: Vec<ColorStop> = Vec::with_capacity(g.stops.len().max(2));
            for &(o, c) in &g.stops {
                stops.push(ColorStop::from((o.clamp(0.0, 1.0), pcolor(c, alpha))));
            }
            if stops.len() == 1 {
                stops.push(stops[0]);
            }
            grad.stops = stops.as_slice().into();
            ctx.set_paint(grad);
            let tf = match g.geometry {
                GradientGeometry::Conic { angle, x, y } => {
                    paint_tf
                        * kurbo::Affine::translate((x, y))
                        * kurbo::Affine::rotate(angle.rem_euclid(std::f64::consts::TAU))
                }
                _ => paint_tf,
            };
            ctx.set_paint_transform(tf);
            Some(false)
        }
        CanvasPaint::Pattern(p) => {
            let extend = |r: bool| if r { Extend::Repeat } else { Extend::Pad };
            let brush = ImageBrush {
                image: p.image.source.clone(),
                sampler: ImageSampler {
                    x_extend: extend(p.repeat_x),
                    y_extend: extend(p.repeat_y),
                    quality: smoothing.quality(),
                    alpha: alpha.clamp(0.0, 1.0),
                },
            };
            let ptf = paint_tf * affine(&p.transform);
            let clipped = !(p.repeat_x && p.repeat_y);
            if clipped {
                // `no-repeat` axes paint nothing outside the image.
                const FAR: f64 = 1e7;
                let (w, h) = (f64::from(p.image.width), f64::from(p.image.height));
                let (x0, x1) = if p.repeat_x { (-FAR, FAR) } else { (0.0, w) };
                let (y0, y1) = if p.repeat_y { (-FAR, FAR) } else { (0.0, h) };
                ctx.set_transform(geom_tf * ptf);
                ctx.set_fill_rule(Fill::NonZero);
                ctx.push_clip_layer(&kurbo::Rect::new(x0, y0, x1, y1).to_path(0.1));
                ctx.set_transform(geom_tf);
            }
            ctx.set_paint(brush);
            ctx.set_paint_transform(ptf);
            Some(clipped)
        }
    }
}

/// Strokes at most this wide (device pixels) stroke the flattened path
/// (see [`flatten_thin_stroke`]).
const THIN_STROKE: f64 = 4.0;

/// The tolerance (device pixels) of [`flatten_thin_stroke`]: as fine as
/// the rasterizer's own for stroke outlines.
const THIN_STROKE_TOLERANCE: f64 = 0.2;

/// `path` with its curves flattened into lines, for a thin stroke of
/// curves without dashes under `tf` (geometry space → device): stroking
/// the lines is much cheaper than offsetting the curves (charts stroke
/// many short curves and circles, 1–2 px wide), and the outlines differ
/// by less than the rasterizer's tolerance. The joins at the added
/// vertices are between nearly parallel lines (they add nothing visible
/// whatever their style); the subpaths keep their ends, so caps stay.
/// `None` when the path should be stroked as it is.
fn flatten_thin_stroke(path: &BezPath, stroke: &Stroke, tf: kurbo::Affine) -> Option<BezPath> {
    use kurbo::PathEl;
    if !stroke.dash_pattern.is_empty()
        || !path
            .elements()
            .iter()
            .any(|e| matches!(e, PathEl::CurveTo(..) | PathEl::QuadTo(..)))
    {
        return None;
    }
    // The largest scale of `tf` along an axis (column norms bound it well
    // enough for the width test and the tolerance).
    let [a, b, c, d, _, _] = tf.as_coeffs();
    let scale = a.hypot(b).max(c.hypot(d));
    if !scale.is_finite() || scale <= 0.0 || stroke.width * scale > THIN_STROKE {
        return None;
    }
    let mut lines = BezPath::new();
    kurbo::flatten(
        path.elements().iter().copied(),
        THIN_STROKE_TOLERANCE / scale,
        |el| lines.push(el),
    );
    Some(lines)
}

fn emit(
    ctx: &mut RenderContext,
    resources: &mut Resources,
    cmd: &Cmd<'_>,
    paint: &CanvasPaint,
    st: &DrawState<'_>,
    device: kurbo::Affine,
) {
    let ctm = affine(&st.transform);
    let geom_tf = match cmd {
        Cmd::Fill(..) => kurbo::Affine::IDENTITY,
        Cmd::Stroke(..) | Cmd::Image(..) => ctm,
        Cmd::Glyphs(_, text, _) => ctm * affine(text),
    };
    // The paint is in user space: geometry space → user space.
    let paint_tf = geom_tf.inverse() * ctm;
    let geom_tf = device * geom_tf;
    ctx.set_transform(geom_tf);
    if let Cmd::Image(image, s, d) = cmd {
        let brush = ImageBrush {
            image: image.source.clone(),
            sampler: ImageSampler {
                x_extend: Extend::Pad,
                y_extend: Extend::Pad,
                quality: st.smoothing.quality(),
                alpha: st.alpha.clamp(0.0, 1.0),
            },
        };
        let map = kurbo::Affine::translate((d.x0, d.y0))
            * kurbo::Affine::scale_non_uniform(d.width() / s.width(), d.height() / s.height())
            * kurbo::Affine::translate((-s.x0, -s.y0));
        // Only the part of the source rectangle inside the image is drawn.
        let (iw, ih) = (f64::from(image.width), f64::from(image.height));
        let visible = s.intersect(kurbo::Rect::new(0.0, 0.0, iw, ih));
        if visible.width() <= 0.0 || visible.height() <= 0.0 {
            return;
        }
        let area = map.transform_rect_bbox(visible);
        ctx.set_fill_rule(Fill::NonZero);
        ctx.set_paint(brush);
        ctx.set_paint_transform(map);
        ctx.fill_rect(&area);
        ctx.reset_paint_transform();
        return;
    }
    let Some(pushed) = set_paint(ctx, paint, st.alpha, paint_tf, geom_tf, st.smoothing) else {
        return;
    };
    match cmd {
        Cmd::Fill(path, rule) => {
            ctx.set_fill_rule(*rule);
            ctx.fill_path(path);
        }
        Cmd::Stroke(path, stroke) => {
            ctx.set_stroke((*stroke).clone());
            match flatten_thin_stroke(path, stroke, geom_tf) {
                Some(lines) => ctx.stroke_path(&lines),
                None => ctx.stroke_path(path),
            }
        }
        Cmd::Glyphs(runs, _, stroke) => {
            ctx.set_fill_rule(Fill::NonZero);
            if let Some(s) = stroke {
                ctx.set_stroke((*s).clone());
            }
            for run in runs.iter() {
                if run.glyphs.is_empty() {
                    continue;
                }
                let font = peniko::FontData::new(run.font.blob().clone(), run.font.index());
                let (ox, oy) = (run.origin.x, run.origin.y);
                let glyphs = run.glyphs.iter().map(move |g| vello_cpu::Glyph {
                    id: g.id,
                    x: g.x + ox,
                    y: g.y + oy,
                });
                let builder = ctx
                    .glyph_run(resources, &font)
                    .font_size(run.size)
                    .normalized_coords(run.font.normalized_coords())
                    .hint(false);
                // Rendering errors only affect individual glyphs.
                let _ = if stroke.is_some() {
                    builder.stroke_glyphs(glyphs)
                } else {
                    builder.fill_glyphs(glyphs)
                };
            }
        }
        Cmd::Image(..) => {}
    }
    if pushed {
        ctx.pop_layer();
    }
    ctx.reset_paint_transform();
}

fn mul255(a: u8, b: u8) -> u8 {
    let t = u32::from(a) * u32::from(b) + 128;
    (((t >> 8) + t) >> 8) as u8
}

/// Premultiplies one non-premultiplied pixel.
pub fn premultiply(p: [u8; 4]) -> [u8; 4] {
    let a = p[3];
    match a {
        255 => p,
        0 => [0, 0, 0, 0],
        _ => [mul255(p[0], a), mul255(p[1], a), mul255(p[2], a), a],
    }
}

/// Unpremultiplies one premultiplied pixel.
pub fn unpremultiply(p: [u8; 4]) -> [u8; 4] {
    let a = u32::from(p[3]);
    match a {
        255 => p,
        0 => [0, 0, 0, 0],
        _ => {
            let f = |c: u8| ((u32::from(c) * 255 + a / 2) / a).min(255) as u8;
            [f(p[0]), f(p[1]), f(p[2]), p[3]]
        }
    }
}

/// The shadow of a whole-bitmap layer (the reference for
/// [`shadow_box`]): its alpha, blurred, offset and coloured. `offset`
/// shifts the layer (when it was not rendered offset).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn shadow_layer(
    layer: &[u8],
    pw: u32,
    ph: u32,
    pad: u32,
    w: u32,
    h: u32,
    sh: &Shadow,
    offset: (i64, i64),
) -> Vec<u8> {
    let (pw, ph) = (pw as usize, ph as usize);
    let mut alpha: Vec<f32> = layer
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| f32::from(p[3]) / 255.0)
        .collect();
    // Canvas spec: a Gaussian with standard deviation shadowBlur / 2.
    let sigma = (sh.blur / 2.0) as f32;
    if sigma > 0.0 {
        let radius = ((sigma * 3.0).ceil() as usize).min(pw.max(ph));
        alpha = blur(&alpha, pw, ph, sigma, radius);
    }
    let [r, g, b, a] = sh.color;
    let (w, h, pad) = (w as usize, h as usize, pad as usize);
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let sx = (x + pad) as i64 - offset.0;
            let sy = (y + pad) as i64 - offset.1;
            if sx < 0 || sy < 0 || sx as usize >= pw || sy as usize >= ph {
                continue;
            }
            let k = alpha[sy as usize * pw + sx as usize] * a;
            if k <= 0.0 {
                continue;
            }
            let i = (y * w + x) * 4;
            let q = |c: f32| (c * k * 255.0).round().clamp(0.0, 255.0) as u8;
            out[i] = q(r);
            out[i + 1] = q(g);
            out[i + 2] = q(b);
            out[i + 3] = (k * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

/// A device-space box of whole pixels, `[x0, x1) × [y0, y1)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IBox {
    x0: i64,
    y0: i64,
    x1: i64,
    y1: i64,
}

impl IBox {
    const EMPTY: IBox = IBox {
        x0: 0,
        y0: 0,
        x1: 0,
        y1: 0,
    };

    fn new(x0: i64, y0: i64, x1: i64, y1: i64) -> IBox {
        let b = IBox { x0, y0, x1, y1 };
        if b.is_empty() { IBox::EMPTY } else { b }
    }

    /// The box of a [`PixelBox`] (`None` when it is unbounded).
    fn from_pixel_box(b: PixelBox) -> Option<IBox> {
        if !b.iter().all(|v| v.is_finite()) {
            return None;
        }
        // Far beyond any bitmap and its padding, and safe to offset.
        const FAR: f64 = (1u64 << 40) as f64;
        let c = |v: f64| v.clamp(-FAR, FAR) as i64;
        Some(IBox::new(c(b[0]), c(b[1]), c(b[2]), c(b[3])))
    }

    fn is_empty(&self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    fn w(&self) -> i64 {
        (self.x1 - self.x0).max(0)
    }

    fn h(&self) -> i64 {
        (self.y1 - self.y0).max(0)
    }

    fn area(&self) -> i64 {
        self.w() * self.h()
    }

    fn intersect(&self, o: IBox) -> IBox {
        IBox::new(
            self.x0.max(o.x0),
            self.y0.max(o.y0),
            self.x1.min(o.x1),
            self.y1.min(o.y1),
        )
    }

    /// The smallest box holding both.
    fn hull(&self, o: IBox) -> IBox {
        if self.is_empty() {
            return o;
        }
        if o.is_empty() {
            return *self;
        }
        IBox::new(
            self.x0.min(o.x0),
            self.y0.min(o.y0),
            self.x1.max(o.x1),
            self.y1.max(o.y1),
        )
    }

    fn inflate(&self, n: i64) -> IBox {
        if self.is_empty() {
            return *self;
        }
        IBox::new(self.x0 - n, self.y0 - n, self.x1 + n, self.y1 + n)
    }

    fn translate(&self, dx: i64, dy: i64) -> IBox {
        if self.is_empty() {
            return *self;
        }
        IBox::new(self.x0 + dx, self.y0 + dy, self.x1 + dx, self.y1 + dy)
    }

    fn contains(&self, x: i64, y: i64) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }

    fn contains_box(&self, o: IBox) -> bool {
        o.is_empty() || (o.x0 >= self.x0 && o.y0 >= self.y0 && o.x1 <= self.x1 && o.y1 <= self.y1)
    }
}

/// A premultiplied RGBA layer covering the bitmap box `at` (transparent
/// everywhere else).
struct Layer {
    px: Vec<u8>,
    at: IBox,
}

impl Layer {
    fn get(&self, x: i64, y: i64) -> [u8; 4] {
        if !self.at.contains(x, y) {
            return [0; 4];
        }
        let i = ((y - self.at.y0) * self.at.w() + (x - self.at.x0)) as usize * 4;
        [self.px[i], self.px[i + 1], self.px[i + 2], self.px[i + 3]]
    }
}

/// How a shadow is made from a layer.
struct ShadowPlan {
    shadow: Shadow,
    /// The offset, in whole pixels.
    offset: (i64, i64),
    /// Canvas spec: a Gaussian with standard deviation shadowBlur / 2.
    sigma: f32,
    /// The radius of the blur kernel (`None`: no blur).
    radius: Option<usize>,
}

impl ShadowPlan {
    /// The plan for `shadow`, for a reference layer whose longer side is
    /// `side` (the kernel is never wider).
    fn new(shadow: Shadow, side: u32) -> Option<ShadowPlan> {
        const FAR: i64 = 1 << 40;
        let offset = (
            (shadow.offset_x.round() as i64).clamp(-FAR, FAR),
            (shadow.offset_y.round() as i64).clamp(-FAR, FAR),
        );
        let sigma = (shadow.blur / 2.0) as f32;
        let radius = (sigma > 0.0).then(|| ((sigma * 3.0).ceil() as usize).min(side as usize));
        Some(ShadowPlan {
            shadow,
            offset,
            sigma,
            radius,
        })
    }

    /// How far the blur reaches.
    fn reach(&self) -> i64 {
        self.radius.unwrap_or(0) as i64
    }
}

/// The shadow of `layer` over the bitmap box `out`: its alpha, blurred,
/// offset and coloured. Only layer pixels within `limit` cast it (the
/// pixels a whole-bitmap reference layer holds), so that the result is
/// that of [`shadow_layer`] on the reference.
fn shadow_box(layer: &Layer, limit: IBox, plan: &ShadowPlan, out: IBox) -> Vec<u8> {
    let mut px = vec![0u8; out.area() as usize * 4];
    let (ox, oy) = plan.offset;
    let r = plan.reach();
    // The source pixels the blur needs: outside them the reference holds
    // nothing (outside the layer) or ends (outside `limit`).
    let d = out
        .translate(-ox, -oy)
        .inflate(r)
        .intersect(limit)
        .intersect(layer.at.inflate(r));
    if d.is_empty() {
        return px;
    }
    let (dw, dh) = (d.w() as usize, d.h() as usize);
    let mut alpha = vec![0f32; dw * dh];
    let src = d.intersect(layer.at);
    for y in src.y0..src.y1 {
        for x in src.x0..src.x1 {
            let i = (y - d.y0) as usize * dw + (x - d.x0) as usize;
            alpha[i] = f32::from(layer.get(x, y)[3]) / 255.0;
        }
    }
    if let Some(radius) = plan.radius {
        alpha = blur(&alpha, dw, dh, plan.sigma, radius);
    }
    let [r, g, b, a] = plan.shadow.color;
    let ow = out.w() as usize;
    for y in out.y0..out.y1 {
        for x in out.x0..out.x1 {
            let (sx, sy) = (x - ox, y - oy);
            if !d.contains(sx, sy) {
                continue;
            }
            let k = alpha[(sy - d.y0) as usize * dw + (sx - d.x0) as usize] * a;
            if k <= 0.0 {
                continue;
            }
            let i = ((y - out.y0) as usize * ow + (x - out.x0) as usize) * 4;
            let q = |c: f32| (c * k * 255.0).round().clamp(0.0, 255.0) as u8;
            px[i] = q(r);
            px[i + 1] = q(g);
            px[i + 2] = q(b);
            px[i + 3] = (k * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    px
}

/// A separable Gaussian blur of a coverage map (a kernel of `radius`;
/// outside the map counts as transparent).
fn blur(src: &[f32], w: usize, h: usize, sigma: f32, radius: usize) -> Vec<f32> {
    let kernel: Vec<f32> = (0..=2 * radius)
        .map(|i| {
            let d = i as f32 - radius as f32;
            (-d * d / (2.0 * sigma * sigma)).exp()
        })
        .collect();
    let sum: f32 = kernel.iter().sum();
    let kernel: Vec<f32> = kernel.iter().map(|k| k / sum).collect();
    let mut tmp = vec![0f32; w * h];
    for y in 0..h {
        let row = &src[y * w..(y + 1) * w];
        for x in 0..w {
            let mut acc = 0.0;
            for (k, &kv) in kernel.iter().enumerate() {
                let sx = x as i64 + k as i64 - radius as i64;
                if sx >= 0 && (sx as usize) < w {
                    acc += row[sx as usize] * kv;
                }
            }
            tmp[y * w + x] = acc;
        }
    }
    let mut out = vec![0f32; w * h];
    for x in 0..w {
        for y in 0..h {
            let mut acc = 0.0;
            for (k, &kv) in kernel.iter().enumerate() {
                let sy = y as i64 + k as i64 - radius as i64;
                if sy >= 0 && (sy as usize) < h {
                    acc += tmp[sy as usize * w + x] * kv;
                }
            }
            out[y * w + x] = acc;
        }
    }
    out
}

/// Composites a premultiplied whole-bitmap `src` layer onto `dst` with
/// `op`, limited to the clip coverage `mask` (both the size of `dst`): the
/// reference for [`composite_box`].
#[cfg(test)]
fn composite(dst: &mut Pixmap, src: &[u8], op: CompositeOp, mask: Option<&[u8]>) {
    let unbounded = op.unbounded();
    let d = dst.data_as_u8_slice_mut();
    for (i, (dp, sp)) in d
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<4>().0)
        .enumerate()
    {
        composite_one(dp, sp, op, mask.map_or(255, |m| m[i]), unbounded);
    }
}

/// Composites a premultiplied layer `src` covering the box `at` (and
/// transparent elsewhere) onto `dst` (the box `canvas`) with `op`, limited
/// to the clip coverage `mask`. An unbounded operation applies to the
/// whole bitmap.
fn composite_box(
    dst: &mut Pixmap,
    canvas: IBox,
    src: &[u8],
    at: IBox,
    op: CompositeOp,
    mask: Option<&[u8]>,
) {
    let unbounded = op.unbounded();
    let area = if unbounded {
        canvas
    } else {
        at.intersect(canvas)
    };
    if area.is_empty() {
        return;
    }
    let cw = canvas.w() as usize;
    let aw = at.w();
    let d = dst.data_as_u8_slice_mut().as_chunks_mut::<4>().0;
    let s = src.as_chunks::<4>().0;
    for y in area.y0..area.y1 {
        for x in area.x0..area.x1 {
            let i = y as usize * cw + x as usize;
            let sp = if at.contains(x, y) {
                s[((y - at.y0) * aw + (x - at.x0)) as usize]
            } else {
                [0; 4]
            };
            composite_one(&mut d[i], &sp, op, mask.map_or(255, |m| m[i]), unbounded);
        }
    }
}

/// Composites one premultiplied pixel `sp` onto `dp` with `op`, under
/// clip coverage `cov`.
#[inline]
fn composite_one(dp: &mut [u8; 4], sp: &[u8; 4], op: CompositeOp, cov: u8, unbounded: bool) {
    if cov == 0 || (!unbounded && sp[3] == 0) {
        return;
    }
    let s = [
        f32::from(sp[0]) / 255.0,
        f32::from(sp[1]) / 255.0,
        f32::from(sp[2]) / 255.0,
        f32::from(sp[3]) / 255.0,
    ];
    let b = [
        f32::from(dp[0]) / 255.0,
        f32::from(dp[1]) / 255.0,
        f32::from(dp[2]) / 255.0,
        f32::from(dp[3]) / 255.0,
    ];
    let mut r = composite_px(s, b, op);
    if cov < 255 {
        let k = f32::from(cov) / 255.0;
        for c in 0..4 {
            r[c] = b[c] + (r[c] - b[c]) * k;
        }
    }
    for c in 0..4 {
        dp[c] = (r[c] * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    // Keep the premultiplied invariant.
    let a = dp[3];
    for v in &mut dp[..3] {
        *v = (*v).min(a);
    }
}

/// One premultiplied pixel `s` composited onto `b`.
fn composite_px(s: [f32; 4], b: [f32; 4], op: CompositeOp) -> [f32; 4] {
    use CompositeOp as C;
    let (sa, ba) = (s[3], b[3]);
    let pd = |fa: f32, fb: f32| {
        [
            s[0] * fa + b[0] * fb,
            s[1] * fa + b[1] * fb,
            s[2] * fa + b[2] * fb,
            sa * fa + ba * fb,
        ]
    };
    match op {
        C::SourceOver => pd(1.0, 1.0 - sa),
        C::Clear => [0.0; 4],
        C::SourceIn => pd(ba, 0.0),
        C::SourceOut => pd(1.0 - ba, 0.0),
        C::SourceAtop => pd(ba, 1.0 - sa),
        C::DestinationOver => pd(1.0 - ba, 1.0),
        C::DestinationIn => pd(0.0, sa),
        C::DestinationOut => pd(0.0, 1.0 - sa),
        C::DestinationAtop => pd(1.0 - ba, sa),
        C::Copy => s,
        C::Xor => pd(1.0 - ba, 1.0 - sa),
        C::Lighter => {
            let r = pd(1.0, 1.0);
            [r[0].min(1.0), r[1].min(1.0), r[2].min(1.0), r[3].min(1.0)]
        }
        _ => {
            // Blending (Compositing and Blending 1 §5.8, source-over).
            let un = |p: [f32; 4]| {
                if p[3] > 0.0 {
                    [p[0] / p[3], p[1] / p[3], p[2] / p[3]]
                } else {
                    [0.0; 3]
                }
            };
            let cs = un(s);
            let cb = un(b);
            let mixed = blend(op, cb, cs);
            let ao = sa + ba * (1.0 - sa);
            let mut out = [0.0; 4];
            for c in 0..3 {
                out[c] = s[c] * (1.0 - ba) + b[c] * (1.0 - sa) + sa * ba * mixed[c].clamp(0.0, 1.0);
            }
            out[3] = ao;
            out
        }
    }
}

fn lum(c: [f32; 3]) -> f32 {
    0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
}

fn clip_color(c: [f32; 3]) -> [f32; 3] {
    let l = lum(c);
    let n = c[0].min(c[1]).min(c[2]);
    let x = c[0].max(c[1]).max(c[2]);
    let mut c = c;
    if n < 0.0 {
        for v in &mut c {
            *v = l + (*v - l) * l / (l - n);
        }
    }
    if x > 1.0 {
        for v in &mut c {
            *v = l + (*v - l) * (1.0 - l) / (x - l);
        }
    }
    c
}

fn set_lum(c: [f32; 3], l: f32) -> [f32; 3] {
    let d = l - lum(c);
    clip_color([c[0] + d, c[1] + d, c[2] + d])
}

fn sat(c: [f32; 3]) -> f32 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

fn set_sat(c: [f32; 3], s: f32) -> [f32; 3] {
    let mut idx = [0usize, 1, 2];
    idx.sort_by(|&a, &b| c[a].total_cmp(&c[b]));
    let (mn, md, mx) = (idx[0], idx[1], idx[2]);
    let mut out = [0.0; 3];
    if c[mx] > c[mn] {
        out[md] = (c[md] - c[mn]) * s / (c[mx] - c[mn]);
        out[mx] = s;
    }
    out[mn] = 0.0;
    out
}

fn blend(op: CompositeOp, cb: [f32; 3], cs: [f32; 3]) -> [f32; 3] {
    use CompositeOp as C;
    let sep = |f: &dyn Fn(f32, f32) -> f32| [f(cb[0], cs[0]), f(cb[1], cs[1]), f(cb[2], cs[2])];
    let hard_light = |b: f32, s: f32| {
        if s <= 0.5 {
            b * 2.0 * s
        } else {
            let s2 = 2.0 * s - 1.0;
            b + s2 - b * s2
        }
    };
    match op {
        C::Multiply => sep(&|b, s| b * s),
        C::Screen => sep(&|b, s| b + s - b * s),
        C::Overlay => sep(&|b, s| hard_light(s, b)),
        C::Darken => sep(&|b, s| b.min(s)),
        C::Lighten => sep(&|b, s| b.max(s)),
        C::ColorDodge => sep(&|b, s| {
            if b == 0.0 {
                0.0
            } else if s >= 1.0 {
                1.0
            } else {
                (b / (1.0 - s)).min(1.0)
            }
        }),
        C::ColorBurn => sep(&|b, s| {
            if b >= 1.0 {
                1.0
            } else if s <= 0.0 {
                0.0
            } else {
                1.0 - ((1.0 - b) / s).min(1.0)
            }
        }),
        C::HardLight => sep(&hard_light),
        C::SoftLight => sep(&|b, s| {
            if s <= 0.5 {
                b - (1.0 - 2.0 * s) * b * (1.0 - b)
            } else {
                let d = if b <= 0.25 {
                    ((16.0 * b - 12.0) * b + 4.0) * b
                } else {
                    b.sqrt()
                };
                b + (2.0 * s - 1.0) * (d - b)
            }
        }),
        C::Difference => sep(&|b, s| (b - s).abs()),
        C::Exclusion => sep(&|b, s| b + s - 2.0 * b * s),
        C::Hue => set_lum(set_sat(cs, sat(cb)), lum(cb)),
        C::Saturation => set_lum(set_sat(cb, sat(cs)), lum(cb)),
        C::Color => set_lum(cs, lum(cb)),
        C::Luminosity => set_lum(cb, lum(cs)),
        _ => cs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(clip: &Clip) -> DrawState<'_> {
        DrawState {
            transform: IDENTITY,
            alpha: 1.0,
            op: CompositeOp::SourceOver,
            clip,
            shadow: None,
            smoothing: Smoothing::Bilinear,
            filter: &[],
        }
    }

    fn rect(x: f64, y: f64, w: f64, h: f64) -> CanvasPath {
        CanvasPath {
            els: vec![
                PathEl::MoveTo(x, y),
                PathEl::LineTo(x + w, y),
                PathEl::LineTo(x + w, y + h),
                PathEl::LineTo(x, y + h),
                PathEl::Close,
            ],
        }
    }

    fn px(s: &mut CanvasSurface, x: i64, y: i64) -> [u8; 4] {
        let d = s.get_image_data(x, y, 1, 1);
        [d[0], d[1], d[2], d[3]]
    }

    #[test]
    fn fill_and_read_back() {
        let mut s = CanvasSurface::new(100, 50).unwrap();
        let clip = Clip::default();
        s.fill_path(
            &rect(0.0, 0.0, 50.0, 50.0),
            FillRule::NonZero,
            &CanvasPaint::Solid([0.0, 1.0, 0.0, 1.0]),
            &st(&clip),
        );
        assert_eq!(px(&mut s, 25, 25), [0, 255, 0, 255]);
        assert_eq!(px(&mut s, 75, 25), [0, 0, 0, 0]);
        assert_eq!(px(&mut s, -5, 25), [0, 0, 0, 0]);
    }

    #[test]
    fn composite_copy_clears_outside_the_shape() {
        let mut s = CanvasSurface::new(100, 50).unwrap();
        let clip = Clip::default();
        let all = rect(0.0, 0.0, 100.0, 50.0);
        s.fill_path(
            &all,
            FillRule::NonZero,
            &CanvasPaint::Solid([1.0, 0.0, 0.0, 1.0]),
            &st(&clip),
        );
        let mut copy = st(&clip);
        copy.op = CompositeOp::Copy;
        s.fill_path(
            &rect(0.0, 0.0, 50.0, 50.0),
            FillRule::NonZero,
            &CanvasPaint::Solid([0.0, 1.0, 0.0, 1.0]),
            &copy,
        );
        assert_eq!(px(&mut s, 25, 25), [0, 255, 0, 255]);
        assert_eq!(px(&mut s, 75, 25), [0, 0, 0, 0]);
    }

    #[test]
    fn clip_limits_drawing() {
        let mut s = CanvasSurface::new(100, 50).unwrap();
        let clip = Clip {
            id: 1,
            paths: Arc::new(vec![ClipPath {
                path: rect(0.0, 0.0, 50.0, 50.0),
                rule: FillRule::NonZero,
            }]),
        };
        s.fill_path(
            &rect(0.0, 0.0, 100.0, 50.0),
            FillRule::NonZero,
            &CanvasPaint::Solid([0.0, 1.0, 0.0, 1.0]),
            &st(&clip),
        );
        assert_eq!(px(&mut s, 25, 25), [0, 255, 0, 255]);
        assert_eq!(px(&mut s, 75, 25), [0, 0, 0, 0]);
    }

    // ---- clip runs ----

    fn clip_of(id: u64, paths: Vec<CanvasPath>) -> Clip {
        Clip {
            id,
            paths: Arc::new(
                paths
                    .into_iter()
                    .map(|path| ClipPath {
                        path,
                        rule: FillRule::NonZero,
                    })
                    .collect(),
            ),
        }
    }

    fn circle(cx: f64, cy: f64, r: f64) -> CanvasPath {
        let k = 0.552_284_749_830_793_4 * r;
        CanvasPath {
            els: vec![
                PathEl::MoveTo(cx + r, cy),
                PathEl::CubicTo(cx + r, cy + k, cx + k, cy + r, cx, cy + r),
                PathEl::CubicTo(cx - k, cy + r, cx - r, cy + k, cx - r, cy),
                PathEl::CubicTo(cx - r, cy - k, cx - k, cy - r, cx, cy - r),
                PathEl::CubicTo(cx + k, cy - r, cx + r, cy - k, cx + r, cy),
                PathEl::Close,
            ],
        }
    }

    /// A deterministic sequence of values in 0–1.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    /// Runs `script` on a surface that clips as [`Clipping`] says and on one
    /// that clips every draw with the whole clip (as all draws once were),
    /// with a non-trivial backdrop, and returns both bitmaps.
    fn both(w: u32, h: u32, script: impl Fn(&mut CanvasSurface)) -> (Vec<u8>, Vec<u8>) {
        let render = |per_draw: bool| {
            let mut s = CanvasSurface::new(w, h).unwrap();
            s.clip_per_draw = per_draw;
            let none = Clip::default();
            s.fill_path(
                &rect(0.0, 0.0, f64::from(w) * 0.7, f64::from(h)),
                FillRule::NonZero,
                &CanvasPaint::Solid([0.2, 0.4, 0.9, 0.6]),
                &st(&none),
            );
            script(&mut s);
            s.get_image_data(0, 0, w, h)
        };
        (render(false), render(true))
    }

    fn assert_same(got: &(Vec<u8>, Vec<u8>)) {
        let diff = got.0.iter().zip(&got.1).filter(|(a, b)| a != b).count();
        assert_eq!(diff, 0, "{diff} bytes differ from per-draw clipping");
        assert!(got.0.iter().any(|&v| v != 0));
    }

    fn fill(s: &mut CanvasSurface, p: &CanvasPath, c: Rgba, clip: &Clip) {
        s.fill_path(p, FillRule::NonZero, &CanvasPaint::Solid(c), &st(clip));
    }

    fn stroke(s: &mut CanvasSurface, p: &CanvasPath, width: f64, c: Rgba, clip: &Clip) {
        let style = StrokeParams {
            width,
            ..StrokeParams::default()
        };
        s.stroke_path(p, &style, &CanvasPaint::Solid(c), &st(clip));
    }

    /// A rectangle clip off the pixel grid: one column or row of partially
    /// covered pixels on each side, pixels 11–189 × 11–109 fully covered.
    fn fractional_clip(id: u64) -> Clip {
        clip_of(id, vec![rect(10.4, 10.3, 180.2, 100.5)])
    }

    /// Whether byte `i` of a 200 pixel wide bitmap is in a pixel that
    /// [`fractional_clip`] covers fully.
    fn fully_covered(i: usize) -> bool {
        let (x, y) = (i / 4 % 200, i / 4 / 200);
        (11..190).contains(&x) && (11..110).contains(&y)
    }

    /// Compares the two bitmaps of [`both`] under [`fractional_clip`]. On
    /// the pixels the clip covers fully, draws skip a layer or go through
    /// a smaller one: the bytes may differ by the 8-bit rounding of those
    /// layers (`inside`). On all other pixels at most `edge` (0 unless
    /// clip layers nest).
    fn assert_close(got: &(Vec<u8>, Vec<u8>), edge: u8, inside: u8) {
        for (i, (a, b)) in got.0.iter().zip(&got.1).enumerate() {
            let tolerance = if fully_covered(i) { inside } else { edge };
            assert!(a.abs_diff(*b) <= tolerance, "byte {i}: {a} {b}");
        }
        assert!(got.0.iter().any(|&v| v != 0));
    }

    fn random_color(rng: &mut Lcg) -> Rgba {
        [
            rng.next() as f32,
            rng.next() as f32,
            rng.next() as f32,
            0.2 + rng.next() as f32 * 0.8,
        ]
    }

    /// Circles, rectangles, strokes and images all over a 200 × 120 bitmap,
    /// translucent and overlapping.
    fn scatter(s: &mut CanvasSurface, clip: &Clip) {
        let mut rng = Lcg(5);
        let image = CanvasImage::from_premultiplied(2, 2, [255, 0, 0, 255].repeat(4)).unwrap();
        for i in 0..300 {
            let (x, y) = (rng.next() * 200.0, rng.next() * 120.0);
            let c = random_color(&mut rng);
            match i % 4 {
                0 => fill(s, &circle(x, y, 3.0 + rng.next() * 14.0), c, clip),
                1 => fill(s, &rect(x - 9.0, y - 5.0, 18.5, 10.5), c, clip),
                2 => stroke(s, &circle(x, y, 9.0), 2.5, c, clip),
                _ => {
                    let mut state = st(clip);
                    state.alpha = 0.5;
                    s.draw_image(&image, [0.0, 0.0, 2.0, 2.0], [x, y, 12.5, 9.5], &state);
                }
            }
        }
    }

    #[test]
    fn axis_aligned_rect_recognizes_rect_paths() {
        // As `rect()` builds it: closed, then a new subpath at the origin.
        let mut p = rect(1.5, 2.0, 10.0, 20.0);
        p.els.push(PathEl::MoveTo(1.5, 2.0));
        assert_eq!(axis_aligned_rect(&p), Some([1.5, 2.0, 11.5, 22.0]));
        assert!(is_axis_aligned_rect(&p));
        // Drawn backwards, with an explicit closing line and no `Close`.
        let p = CanvasPath {
            els: vec![
                PathEl::MoveTo(10.0, 10.0),
                PathEl::LineTo(10.0, 0.0),
                PathEl::LineTo(0.0, 0.0),
                PathEl::LineTo(0.0, 10.0),
                PathEl::LineTo(10.0, 10.0),
            ],
        };
        assert_eq!(axis_aligned_rect(&p), Some([0.0, 0.0, 10.0, 10.0]));
        // Not rectangles: rotated, curved, two subpaths, a triangle, a
        // pentagon, non-finite.
        let rotated = rect(0.0, 0.0, 10.0, 10.0).transformed(&[0.8, 0.6, -0.6, 0.8, 0.0, 0.0]);
        assert_eq!(axis_aligned_rect(&rotated), None);
        assert_eq!(axis_aligned_rect(&circle(5.0, 5.0, 3.0)), None);
        let mut two = rect(0.0, 0.0, 10.0, 10.0);
        two.els.extend(rect(20.0, 0.0, 10.0, 10.0).els);
        assert_eq!(axis_aligned_rect(&two), None);
        assert!(!is_axis_aligned_rect(&two));
        let mut tri = rect(0.0, 0.0, 10.0, 10.0);
        tri.els.remove(3);
        assert_eq!(axis_aligned_rect(&tri), None);
        let mut five = rect(0.0, 0.0, 10.0, 10.0);
        five.els.insert(4, PathEl::LineTo(0.0, 5.0));
        five.els.insert(5, PathEl::LineTo(-1.0, 5.0));
        assert_eq!(axis_aligned_rect(&five), None);
        assert_eq!(axis_aligned_rect(&rect(0.0, 0.0, f64::INFINITY, 1.0)), None);
        assert_eq!(axis_aligned_rect(&CanvasPath::new()), None);
    }

    #[test]
    fn clipping_of_a_draw() {
        let of = |clip: &Clip, draw: PixelBox| Clipping::of(clip, || draw);
        assert_eq!(of(&Clip::default(), UNBOUNDED), Clipping::Unclipped);

        // Off the pixel grid: covers pixels 11–189 × 11–109 fully.
        let c = fractional_clip(1);
        assert_eq!(of(&c, [11.0, 11.0, 190.0, 110.0]), Clipping::Unclipped);
        assert_eq!(of(&c, [20.0, 20.0, 30.0, 30.0]), Clipping::Unclipped);
        let edge = [10.0, 20.0, 30.0, 30.0];
        assert_eq!(of(&c, edge), Clipping::Local(edge));
        assert_eq!(
            of(&c, [20.0, 20.0, 30.0, 111.0]),
            Clipping::Local([20.0, 20.0, 30.0, 111.0])
        );
        assert_eq!(
            of(&c, [0.0, 0.0, 11.0, 11.0]),
            Clipping::Local([0.0, 0.0, 11.0, 11.0])
        );
        assert_eq!(of(&c, [0.0, 0.0, 10.0, 10.0]), Clipping::Skip);
        assert_eq!(of(&c, [191.0, 50.0, 200.0, 60.0]), Clipping::Skip);
        assert_eq!(of(&c, [50.0, 111.0, 60.0, 120.0]), Clipping::Skip);
        assert_eq!(of(&c, UNBOUNDED), Clipping::Full);
        assert_eq!(
            local_clip(&[10.4, 10.3, 190.6, 110.8], &[5.0, 5.0, 25.0, 111.0]),
            Some(kurbo::Rect::new(10.4, 10.3, 25.0, 110.8))
        );

        // On the pixel grid: no partially covered pixels.
        let c = clip_of(2, vec![rect(10.0, 10.0, 180.0, 100.0)]);
        assert_eq!(of(&c, [10.0, 10.0, 190.0, 110.0]), Clipping::Unclipped);
        assert_eq!(
            of(&c, [9.0, 10.0, 190.0, 110.0]),
            Clipping::Local([9.0, 10.0, 190.0, 110.0])
        );

        // Nested rectangles: all of them count.
        let c = clip_of(
            3,
            vec![rect(0.0, 0.0, 100.0, 100.0), rect(10.5, 10.5, 50.0, 50.0)],
        );
        assert_eq!(of(&c, [11.0, 11.0, 60.0, 60.0]), Clipping::Unclipped);
        assert_eq!(
            of(&c, [5.0, 5.0, 20.0, 20.0]),
            Clipping::Local([5.0, 5.0, 20.0, 20.0])
        );
        assert_eq!(of(&c, [70.0, 70.0, 90.0, 90.0]), Clipping::Skip);

        // An empty clip clips everything.
        let c = clip_of(4, vec![rect(10.0, 10.0, 0.0, 50.0)]);
        assert_eq!(of(&c, [0.0, 0.0, 100.0, 100.0]), Clipping::Skip);

        // Any other shape: the paths as they are, whatever the draw.
        for c in [
            clip_of(5, vec![circle(50.0, 50.0, 40.0)]),
            clip_of(
                6,
                vec![rect(0.0, 0.0, 50.0, 50.0), circle(50.0, 50.0, 40.0)],
            ),
        ] {
            assert_eq!(
                Clipping::of(&c, || unreachable!("bounds are not needed")),
                Clipping::Full
            );
        }
    }

    #[test]
    fn cmd_bounds_cover_the_drawn_pixels() {
        // Whatever a draw touches lies within its bounds: draw each command
        // alone and compare the touched pixels with the box.
        let none = Clip::default();
        let rot = [0.8, 0.6, -0.6, 0.8, 30.0, 5.0];
        let image = CanvasImage::from_premultiplied(2, 2, vec![255; 16]).unwrap();
        let mut line = CanvasPath::new();
        line.els.push(PathEl::MoveTo(20.3, 20.7));
        line.els.push(PathEl::LineTo(40.2, 31.9));
        line.els.push(PathEl::LineTo(22.0, 44.4));
        for case in 0..6 {
            let mut s = CanvasSurface::new(120, 120).unwrap();
            let mut state = st(&none);
            state.transform = rot;
            let paint = CanvasPaint::Solid([1.0, 0.0, 0.0, 1.0]);
            let b = match case {
                0 => {
                    let p = circle(40.3, 50.6, 17.2).to_bez();
                    let cmd = Cmd::Fill(&p, Fill::NonZero);
                    s.draw(&cmd, &paint, &state);
                    cmd_bounds(&cmd, &state)
                }
                1..=4 => {
                    let k = Stroke::new(7.0)
                        .with_join([Join::Miter, Join::Round, Join::Bevel, Join::Miter][case - 1])
                        .with_caps([Cap::Butt, Cap::Round, Cap::Square, Cap::Square][case - 1]);
                    let p = line.to_bez();
                    let cmd = Cmd::Stroke(&p, &k);
                    s.draw(&cmd, &paint, &state);
                    cmd_bounds(&cmd, &state)
                }
                _ => {
                    let cmd = Cmd::Image(
                        &image,
                        kurbo::Rect::new(0.0, 0.0, 2.0, 2.0),
                        kurbo::Rect::new(10.5, 20.5, 43.2, 51.7),
                    );
                    s.draw(&cmd, &paint, &state);
                    cmd_bounds(&cmd, &state)
                }
            };
            let data = s.get_image_data(0, 0, 120, 120);
            let mut touched = 0;
            for (i, p) in data.as_chunks::<4>().0.iter().enumerate() {
                if p[3] != 0 {
                    touched += 1;
                    let (x, y) = ((i % 120) as f64, (i / 120) as f64);
                    // With the spare pixel left.
                    assert!(
                        x > b[0] && x + 1.0 < b[2] && y > b[1] && y + 1.0 < b[3],
                        "case {case}: pixel ({x}, {y}) outside {b:?}"
                    );
                }
            }
            assert!(touched > 0, "case {case}");
        }
        // Glyph runs without outlines draw nothing; geometry that
        // overflows has no bounds.
        let state = st(&none);
        let b = cmd_bounds(&Cmd::Glyphs(&[], &IDENTITY, None), &state);
        assert!(b[0] >= b[2] || b[1] >= b[3], "{b:?}");
        let mut far = rect(30.0, 30.0, 10.0, 10.0);
        far.els[1] = PathEl::LineTo(f64::MAX, 30.0);
        let far = far.to_bez();
        let scaled = DrawState {
            transform: [4.0, 0.0, 0.0, 4.0, 0.0, 0.0],
            ..state.clone()
        };
        assert_eq!(
            cmd_bounds(&Cmd::Stroke(&far, &Stroke::new(1.0)), &scaled),
            UNBOUNDED
        );
    }

    #[test]
    fn draws_inside_a_rectangular_clip_are_drawn_as_without_a_clip() {
        // Thousands of points inside one chart area. Where the clip covers
        // every pixel of a draw, the exact result is that of drawing
        // without a clip, overlaps included; one layer per draw only came
        // close to it (8-bit rounding in every layer).
        let points = |s: &mut CanvasSurface, clip: &Clip| {
            let mut rng = Lcg(7);
            for i in 0..2000 {
                let (x, y) = (30.0 + rng.next() * 140.0, 30.0 + rng.next() * 60.0);
                let c = random_color(&mut rng);
                let p = circle(x, y, 2.0 + rng.next() * 9.0);
                if i % 5 == 0 {
                    stroke(s, &p, 1.5, c, clip);
                } else {
                    fill(s, &p, c, clip);
                }
            }
        };
        let none = Clip::default();
        let (unclipped, _) = both(200, 120, |s| points(s, &none));
        for clip in [
            fractional_clip(1),
            clip_of(2, vec![rect(10.0, 10.0, 180.0, 100.0)]),
            clip_of(
                3,
                vec![rect(10.4, 10.3, 180.2, 100.5), rect(2.5, 0.0, 190.0, 120.0)],
            ),
        ] {
            let (local, per_draw) = both(200, 120, |s| points(s, &clip));
            assert!(local == unclipped, "clip {}", clip.id);
            let worst = per_draw
                .iter()
                .zip(&unclipped)
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap();
            assert!((1..=40).contains(&worst), "{worst}");
        }
    }

    #[test]
    fn draws_across_a_rectangular_clip_edge_match_per_draw_clipping() {
        // Translucent shapes that overlap across the clip edge. Each is
        // clipped on its own, by the clip cut down to its pixels: on the
        // partially covered clip pixels (and outside the clip) the bytes
        // are those of per-draw clipping with the whole clip. Clipping the
        // shapes as a group would not do that.
        let clip = fractional_clip(1);
        let (local, per_draw) = both(200, 120, |s| scatter(s, &clip));
        let none = Clip::default();
        let (unclipped, _) = both(200, 120, |s| scatter(s, &none));
        let mut edge_bytes = 0;
        let (mut local_error, mut per_draw_error) = (0u64, 0u64);
        for (i, (a, b)) in local.iter().zip(&per_draw).enumerate() {
            if fully_covered(i) {
                // Draws inside the clip skip their layer: 8-bit rounding
                // only, and closer to the unclipped drawing.
                assert!(a.abs_diff(*b) <= 16, "byte {i}: {a} {b}");
                local_error += u64::from(a.abs_diff(unclipped[i]));
                per_draw_error += u64::from(b.abs_diff(unclipped[i]));
            } else {
                assert_eq!(a, b, "byte {i}");
                edge_bytes += usize::from(*a != 0);
            }
        }
        assert!(edge_bytes > 500, "{edge_bytes}");
        assert!(
            local_error < per_draw_error,
            "{local_error} {per_draw_error}"
        );

        // Two rectangles whose edges share pixels: both coverages apply.
        // Nested layers round on the way out, and which pixels of the
        // outer layer are buffered depends on its extent: 8-bit rounding
        // on the edge pixels too, nothing more.
        let clip = clip_of(
            2,
            vec![rect(10.4, 10.3, 180.2, 100.5), rect(10.7, 30.5, 90.0, 80.3)],
        );
        let (local, per_draw) = both(200, 120, |s| scatter(s, &clip));
        for (i, (a, b)) in local.iter().zip(&per_draw).enumerate() {
            let (x, y) = (i / 4 % 200, i / 4 / 200);
            let inside = (11..100).contains(&x) && (31..110).contains(&y);
            let tolerance = if inside { 16 } else { 3 };
            assert!(a.abs_diff(*b) <= tolerance, "byte {i}: {a} {b}");
        }
    }

    #[test]
    fn other_clip_shapes_are_clipped_as_before() {
        for clip in [
            clip_of(1, vec![circle(100.0, 60.0, 55.5)]),
            clip_of(
                2,
                vec![rect(10.4, 10.3, 180.2, 100.5), circle(100.0, 60.0, 80.5)],
            ),
            clip_of(
                3,
                vec![
                    rect(10.0, 10.0, 100.0, 100.0).transformed(&[0.8, 0.6, -0.6, 0.8, 60.0, -20.0]),
                ],
            ),
        ] {
            assert_same(&both(200, 120, |s| scatter(s, &clip)));
        }
    }

    #[test]
    fn disjoint_draws_under_a_clip_match_per_draw_clipping() {
        // A grid of shapes that share no pixel, many of them across the
        // clip edge.
        let clip = fractional_clip(1);
        let got = both(200, 120, |s| {
            let mut rng = Lcg(3);
            for row in 0..8 {
                for col in 0..13 {
                    let (x, y) = (f64::from(col) * 16.0 + 0.3, f64::from(row) * 16.0 + 0.6);
                    let c = random_color(&mut rng);
                    match (row + col) % 3 {
                        0 => fill(s, &circle(x + 7.0, y + 7.0, 6.5), c, &clip),
                        1 => fill(s, &rect(x + 1.2, y + 0.7, 12.1, 13.3), c, &clip),
                        _ => stroke(s, &rect(x + 4.0, y + 4.0, 6.0, 6.0), 3.0, c, &clip),
                    }
                }
            }
        });
        // One draw per pixel: at most the rounding of its one layer.
        assert_close(&got, 0, 3);
    }

    #[test]
    fn draws_outside_the_clip_draw_nothing() {
        let clip = fractional_clip(1);
        let got = both(200, 120, |s| {
            let v = s.version();
            fill(s, &rect(0.0, 0.0, 200.0, 8.0), [1.0, 0.0, 0.0, 1.0], &clip);
            fill(s, &circle(196.0, 60.0, 3.0), [1.0, 0.0, 0.0, 1.0], &clip);
            stroke(
                s,
                &rect(2.0, 2.0, 4.0, 116.0),
                2.0,
                [1.0, 0.0, 0.0, 1.0],
                &clip,
            );
            assert!(s.version() > v, "still a modification for observers");
            // The backdrop alone.
            assert!(px(s, 100, 4)[0] < 100);
        });
        assert_same(&got);
    }

    #[test]
    fn nested_clips_and_clip_changes_between_draws() {
        // save / clip / restore sequences as seen by the surface: an outer
        // clip, a nested one, the outer one again, a sibling, none.
        let outer = fractional_clip(1);
        let nested = clip_of(
            2,
            vec![rect(10.4, 10.3, 180.2, 100.5), rect(40.0, 0.0, 40.5, 60.0)],
        );
        let round = clip_of(
            3,
            vec![rect(10.4, 10.3, 180.2, 100.5), circle(60.0, 60.0, 30.5)],
        );
        let sibling = clip_of(4, vec![rect(150.0, 20.0, 30.0, 30.0)]);
        let none = Clip::default();
        let all = rect(0.0, 0.0, 200.0, 120.0);
        let mut s = CanvasSurface::new(200, 120).unwrap();
        fill(&mut s, &all, [0.0, 1.0, 0.0, 1.0], &outer);
        fill(&mut s, &all, [1.0, 0.0, 0.0, 1.0], &nested);
        fill(
            &mut s,
            &rect(100.0, 50.0, 10.0, 10.0),
            [0.0, 0.0, 1.0, 1.0],
            &outer,
        );
        fill(&mut s, &all, [0.0, 0.0, 1.0, 1.0], &sibling);
        assert_eq!(px(&mut s, 60, 30), [255, 0, 0, 255]);
        assert_eq!(px(&mut s, 60, 80), [0, 255, 0, 255]);
        assert_eq!(px(&mut s, 120, 30), [0, 255, 0, 255]);
        assert_eq!(px(&mut s, 105, 55), [0, 0, 255, 255]);
        assert_eq!(px(&mut s, 160, 30), [0, 0, 255, 255]);
        assert_eq!(px(&mut s, 160, 60), [0, 255, 0, 255]);
        assert_eq!(px(&mut s, 5, 5), [0, 0, 0, 0]);
        assert_eq!(px(&mut s, 60, 5), [0, 0, 0, 0]);
        // The right edge of the nested clip is half covered.
        let edge = px(&mut s, 80, 30);
        assert!(
            edge[0].abs_diff(128) <= 2 && edge[1].abs_diff(128) <= 2,
            "{edge:?}"
        );
        fill(&mut s, &all, [1.0, 1.0, 0.0, 1.0], &round);
        assert_eq!(px(&mut s, 60, 60), [255, 255, 0, 255]);
        assert_eq!(px(&mut s, 60, 100), [0, 255, 0, 255]);
        fill(&mut s, &all, [0.0, 0.0, 0.0, 1.0], &none);
        assert_eq!(px(&mut s, 5, 5), [0, 0, 0, 255]);

        // The same clips in turn, against per-draw clipping.
        let order = [
            &outer, &outer, &nested, &nested, &outer, &round, &sibling, &none, &sibling, &outer,
        ];
        let got = both(200, 120, |s| {
            let mut rng = Lcg(9);
            for (i, clip) in order.iter().enumerate() {
                let x = i as f64 * 20.0;
                let c = random_color(&mut rng);
                // Tall bars, disjoint from each other, across every clip.
                fill(s, &rect(x + 2.5, -5.0, 15.0, 130.0), c, clip);
            }
        });
        assert_close(&got, 3, 3);
    }

    #[test]
    fn clipped_draws_between_readbacks_and_other_drawing() {
        // Nothing is kept from one draw to the next: readbacks, drawing
        // outside the batch (other composite operations, shadows, filters,
        // clearRect) and clearing can come between any two clipped draws.
        let clip = fractional_clip(1);
        const BLUR: &[FilterOp] = &[FilterOp::Blur(1.5, 1.5)];
        let events: [&dyn Fn(&mut CanvasSurface); 9] = [
            &|s| s.flush(),
            &|s| assert_eq!(s.get_image_data(100, 60, 1, 1)[3], 153),
            &|s| assert!(s.snapshot().is_some() && s.to_png().is_some()),
            &|s| {
                // drawImage() with this canvas as its source.
                let image = s.as_canvas_image().unwrap();
                let clip = fractional_clip(1);
                s.draw_image(
                    &image,
                    [30.0, 15.0, 10.0, 10.0],
                    [90.0, 80.0, 10.0, 10.0],
                    &st(&clip),
                );
            },
            &|s| s.put_image_data(&[9, 8, 7, 255].repeat(4), 2, 2, 100, 100, (0, 0, 2, 2)),
            &|s| {
                let clip = fractional_clip(1);
                let mut state = st(&clip);
                state.op = CompositeOp::Xor;
                let paint = CanvasPaint::Solid([0.5, 0.5, 0.0, 0.5]);
                s.fill_path(
                    &rect(80.0, 30.0, 30.0, 30.5),
                    FillRule::NonZero,
                    &paint,
                    &state,
                );
                state.op = CompositeOp::SourceOver;
                state.shadow = Some(Shadow {
                    color: [0.0, 0.0, 0.0, 0.5],
                    offset_x: 3.0,
                    offset_y: 3.0,
                    blur: 2.0,
                });
                s.fill_path(
                    &rect(80.0, 70.0, 30.0, 30.5),
                    FillRule::NonZero,
                    &paint,
                    &state,
                );
            },
            &|s| {
                let clip = fractional_clip(1);
                let mut state = st(&clip);
                state.filter = BLUR;
                let paint = CanvasPaint::Solid([0.5, 0.5, 0.0, 0.5]);
                s.fill_path(
                    &rect(80.0, 30.0, 30.0, 30.5),
                    FillRule::NonZero,
                    &paint,
                    &state,
                );
            },
            &|s| s.clear_rect(30.0, 5.0, 100.0, 40.5, &IDENTITY, &fractional_clip(1)),
            &|s| s.clear(),
        ];
        for (i, event) in events.iter().enumerate() {
            let got = both(200, 120, |s| {
                // Disjoint shapes across the clip edge, before and after.
                fill(s, &circle(40.0, 12.0, 20.5), [1.0, 0.0, 0.0, 0.7], &clip);
                fill(s, &circle(60.0, 60.0, 20.5), [1.0, 0.5, 0.0, 0.7], &clip);
                event(s);
                fill(s, &circle(120.0, 12.0, 20.5), [0.0, 0.0, 1.0, 0.7], &clip);
                fill(s, &circle(140.0, 60.0, 20.5), [0.0, 0.5, 1.0, 0.7], &clip);
                fill(
                    s,
                    &rect(0.0, 112.0, 200.0, 8.0),
                    [0.0, 1.0, 0.0, 1.0],
                    &clip,
                );
            });
            eprintln!("event {i}");
            assert_close(&got, 0, 3);
            let at = |x: usize, y: usize| &got.0[(y * 200 + x) * 4..][..4];
            assert_eq!(at(195, 115), [0, 0, 0, 0], "event {i}: outside the clip");
            assert!(at(130, 20)[2] > 200, "event {i}: drawn after it");
        }
    }

    #[test]
    fn no_repeat_pattern_under_a_local_clip() {
        // A pattern that does not repeat pushes a layer of its own inside
        // the clip layers.
        let clip = fractional_clip(1);
        let image = CanvasImage::from_premultiplied(2, 2, [0, 0, 255, 255].repeat(4)).unwrap();
        let pattern = CanvasPaint::Pattern(Arc::new(CanvasPattern {
            image,
            repeat_x: true,
            repeat_y: false,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 40.0],
        }));
        let got = both(200, 120, |s| {
            fill(s, &circle(40.0, 40.0, 20.5), [1.0, 0.0, 0.0, 0.7], &clip);
            s.fill_path(
                &rect(70.0, 0.0, 140.0, 120.0),
                FillRule::NonZero,
                &pattern,
                &st(&clip),
            );
            fill(s, &circle(150.0, 80.0, 20.5), [0.0, 1.0, 0.0, 0.7], &clip);
        });
        assert_close(&got, 3, 3);
        let at = |x: usize, y: usize| &got.0[(y * 200 + x) * 4..][..4];
        assert_eq!(at(90, 41), [0, 0, 255, 255]);
        assert_eq!(at(195, 41), [0, 0, 0, 0]);
        assert_eq!(at(150, 80)[1], 255);
    }

    #[test]
    fn put_get_round_trip() {
        let mut s = CanvasSurface::new(4, 4).unwrap();
        let data = [10u8, 20, 30, 255].repeat(4);
        s.put_image_data(&data, 2, 2, 1, 1, (0, 0, 2, 2));
        assert_eq!(px(&mut s, 1, 1), [10, 20, 30, 255]);
        assert_eq!(px(&mut s, 0, 0), [0, 0, 0, 0]);
        let png = s.to_png().unwrap();
        let back = RgbaImage::from_png(&png).unwrap();
        assert_eq!(back.pixel(2, 2), [10, 20, 30, 255]);
    }

    #[test]
    fn contains_and_stroke_contains() {
        let r = rect(10.0, 10.0, 20.0, 20.0);
        assert!(r.contains(15.0, 15.0, FillRule::NonZero));
        assert!(!r.contains(5.0, 15.0, FillRule::NonZero));
        let style = StrokeParams {
            width: 4.0,
            ..StrokeParams::default()
        };
        assert!(r.stroke_contains(11.0, 20.0, &style));
        assert!(!r.stroke_contains(20.0, 20.0, &style));
    }

    #[test]
    fn blend_multiply() {
        let r = composite_px(
            [0.5, 0.5, 0.5, 1.0],
            [1.0, 0.0, 0.0, 1.0],
            CompositeOp::Multiply,
        );
        assert!((r[0] - 0.5).abs() < 1e-6 && r[1] == 0.0 && r[3] == 1.0);
    }

    #[test]
    fn snapshots_keep_premultiplied_pixels() {
        let mut s = CanvasSurface::new(2, 1).unwrap();
        // Half-transparent red and a transparent pixel, premultiplied.
        s.set_premultiplied(&[128, 0, 0, 128, 0, 0, 0, 0]);
        let image = s.snapshot().unwrap();
        assert!(image.is_premultiplied());
        assert_eq!(image.straight_rgba().unwrap(), s.unpremultiplied());
        // Cached until the pixels change.
        assert_eq!(s.snapshot().unwrap(), image);
    }

    // ---- bounded layers (shadows, filters, other composite operations) ----

    const ALL_OPS: [CompositeOp; 27] = {
        use CompositeOp as C;
        [
            C::SourceOver,
            C::Clear,
            C::SourceIn,
            C::SourceOut,
            C::SourceAtop,
            C::DestinationOver,
            C::DestinationIn,
            C::DestinationOut,
            C::DestinationAtop,
            C::Lighter,
            C::Copy,
            C::Xor,
            C::Multiply,
            C::Screen,
            C::Overlay,
            C::Darken,
            C::Lighten,
            C::ColorDodge,
            C::ColorBurn,
            C::HardLight,
            C::SoftLight,
            C::Difference,
            C::Exclusion,
            C::Hue,
            C::Saturation,
            C::Color,
            C::Luminosity,
        ]
    };

    /// Runs `script` on a surface with bounded layers and on one whose
    /// layers cover the whole bitmap (as they once did), over a
    /// non-trivial backdrop, and returns both bitmaps.
    fn layered(w: u32, h: u32, script: impl Fn(&mut CanvasSurface)) -> (Vec<u8>, Vec<u8>) {
        let render = |full: bool| {
            let mut s = CanvasSurface::new(w, h).unwrap();
            s.full_canvas = full;
            let none = Clip::default();
            s.fill_path(
                &rect(0.0, 0.0, f64::from(w) * 0.6, f64::from(h)),
                FillRule::NonZero,
                &CanvasPaint::Solid([0.2, 0.4, 0.9, 0.6]),
                &st(&none),
            );
            s.fill_path(
                &circle(f64::from(w) * 0.7, f64::from(h) * 0.5, f64::from(h) * 0.3),
                FillRule::NonZero,
                &CanvasPaint::Solid([0.9, 0.7, 0.1, 1.0]),
                &st(&none),
            );
            script(&mut s);
            s.get_image_data(0, 0, w, h)
        };
        (render(false), render(true))
    }

    /// The bitmaps of [`layered`] are the same, within `tolerance` per
    /// byte: the layers are rendered at another origin, which may move a
    /// coverage or an image sample by a rounding step (paths, text and
    /// filters are drawn the same in practice; transformed images differ
    /// by up to 3 on a few edge pixels).
    fn assert_layered_close(what: &str, got: &(Vec<u8>, Vec<u8>), tolerance: u8) {
        for (i, (a, b)) in got.0.iter().zip(&got.1).enumerate() {
            assert!(
                a.abs_diff(*b) <= tolerance,
                "{what}: byte {i} (pixel {}): {a} {b}",
                i / 4
            );
        }
    }

    fn assert_layered_same(what: &str, got: &(Vec<u8>, Vec<u8>)) {
        assert_layered_close(what, got, 1);
        assert!(got.0.iter().any(|&v| v != 0), "{what}: blank");
    }

    fn shadow(blur: f64, dx: f64, dy: f64) -> Option<Shadow> {
        Some(Shadow {
            color: [0.1, 0.0, 0.3, 0.8],
            offset_x: dx,
            offset_y: dy,
            blur,
        })
    }

    const SHADOWS: [(f64, f64, f64); 6] = [
        (4.0, 0.0, 0.0),
        (10.0, 3.0, -2.0),
        (0.0, 5.0, 4.0),
        (2.5, -7.4, 0.6),
        (60.0, 0.0, 0.0),
        (6.0, 45.0, 30.0),
    ];

    #[test]
    fn shadows_of_bounded_layers_match_the_whole_bitmap() {
        let none = Clip::default();
        let rot = [0.8, 0.6, -0.6, 0.8, 30.0, 5.0];
        let image =
            CanvasImage::from_premultiplied(2, 2, [255, 0, 0, 255, 0, 0, 255, 255].repeat(2))
                .unwrap();
        for (blur, dx, dy) in SHADOWS {
            for shape in 0..8 {
                let got = layered(120, 90, |s| {
                    let mut state = st(&none);
                    state.shadow = shadow(blur, dx, dy);
                    let paint = CanvasPaint::Solid([0.0, 0.8, 0.2, 0.9]);
                    match shape {
                        // Inside, partly outside, and wholly outside with
                        // its shadow inside.
                        0 => s.fill_path(
                            &circle(40.3, 50.6, 12.2),
                            FillRule::NonZero,
                            &paint,
                            &state,
                        ),
                        1 => s.fill_path(
                            &rect(-8.0, 70.5, 30.0, 40.0),
                            FillRule::NonZero,
                            &paint,
                            &state,
                        ),
                        2 => s.fill_path(
                            &circle(-30.0, -20.0, 15.0),
                            FillRule::NonZero,
                            &paint,
                            &state,
                        ),
                        3 => {
                            state.transform = rot;
                            let style = StrokeParams {
                                width: 3.5,
                                ..StrokeParams::default()
                            };
                            s.stroke_path(&circle(30.0, 20.0, 14.0), &style, &paint, &state);
                        }
                        4 => {
                            state.transform = rot;
                            state.alpha = 0.7;
                            s.draw_image(
                                &image,
                                [0.0, 0.0, 2.0, 2.0],
                                [10.0, 10.0, 25.0, 17.0],
                                &state,
                            );
                        }
                        5 => {
                            // Larger than the bitmap.
                            s.fill_path(
                                &circle(60.0, 45.0, 120.0),
                                FillRule::EvenOdd,
                                &paint,
                                &state,
                            );
                        }
                        6 => {
                            state.transform = rot;
                            let g = CanvasPaint::Gradient(Arc::new(CanvasGradient {
                                geometry: GradientGeometry::Radial {
                                    x0: 30.0,
                                    y0: 30.0,
                                    r0: 2.0,
                                    x1: 35.0,
                                    y1: 30.0,
                                    r1: 25.0,
                                },
                                stops: vec![
                                    (0.0, [1.0, 0.0, 0.0, 1.0]),
                                    (1.0, [0.0, 0.0, 1.0, 0.3]),
                                ],
                            }));
                            s.fill_path(&circle(60.0, 45.0, 30.0), FillRule::NonZero, &g, &state);
                        }
                        _ => {
                            let p = CanvasPaint::Pattern(Arc::new(CanvasPattern {
                                image: image.clone(),
                                repeat_x: true,
                                repeat_y: true,
                                transform: [3.0, 0.0, 0.0, 3.0, 1.0, 2.0],
                            }));
                            s.fill_path(
                                &rect(70.0, 20.0, 40.0, 30.0),
                                FillRule::NonZero,
                                &p,
                                &state,
                            );
                        }
                    }
                });
                let what = format!("shadow {blur} {dx} {dy}, shape {shape}");
                if shape == 4 {
                    assert_layered_close(&what, &got, 3);
                } else {
                    assert_layered_same(&what, &got);
                }
            }
        }
    }

    #[test]
    fn clipped_shadows_of_bounded_layers_match_the_whole_bitmap() {
        let clips = [
            fractional_clip(7),
            clip_of(8, vec![circle(70.0, 50.0, 35.0)]),
        ];
        for clip in &clips {
            for (blur, dx, dy) in SHADOWS {
                let got = layered(200, 120, |s| {
                    let mut state = st(clip);
                    state.shadow = shadow(blur, dx, dy);
                    let paint = CanvasPaint::Solid([0.0, 0.8, 0.2, 0.9]);
                    s.fill_path(&circle(50.3, 40.6, 22.2), FillRule::NonZero, &paint, &state);
                    s.fill_path(
                        &rect(150.0, 90.0, 80.0, 50.0),
                        FillRule::NonZero,
                        &paint,
                        &state,
                    );
                });
                assert_layered_same(&format!("clip {}, shadow {blur} {dx} {dy}", clip.id), &got);
            }
        }
    }

    #[test]
    fn composite_operations_of_bounded_layers_match_the_whole_bitmap() {
        let none = Clip::default();
        let clip = fractional_clip(9);
        for op in ALL_OPS {
            for (case, sh) in [None, shadow(4.0, 3.0, 2.0), shadow(0.0, -6.0, 0.0)]
                .into_iter()
                .enumerate()
            {
                for clip in [&none, &clip] {
                    let got = layered(200, 120, |s| {
                        let mut state = st(clip);
                        state.op = op;
                        state.shadow = sh;
                        let paint = CanvasPaint::Solid([0.8, 0.1, 0.5, 0.7]);
                        s.fill_path(&circle(60.3, 50.6, 20.2), FillRule::NonZero, &paint, &state);
                        // Wholly outside: an unbounded operation still
                        // applies everywhere.
                        s.fill_path(
                            &circle(-60.0, 50.0, 10.0),
                            FillRule::NonZero,
                            &paint,
                            &state,
                        );
                    });
                    let what = format!("{op:?} case {case} clip {}", clip.id);
                    if op.unbounded() {
                        // These may leave the bitmap blank.
                        assert_layered_close(&what, &got, 1);
                    } else {
                        assert_layered_same(&what, &got);
                    }
                }
            }
        }
    }

    #[test]
    fn filters_of_bounded_layers_match_the_whole_bitmap() {
        let none = Clip::default();
        let clip = clip_of(10, vec![circle(70.0, 50.0, 40.0)]);
        let mut raise_alpha = saturate_identity();
        raise_alpha[19] = 0.2;
        let filters: Vec<Vec<FilterOp>> = vec![
            vec![FilterOp::Blur(3.0, 3.0)],
            vec![FilterOp::Blur(0.5, 0.5), FilterOp::Blur(0.5, 2.0)],
            vec![FilterOp::DropShadow {
                dx: 6.0,
                dy: -4.0,
                sigma: (2.0, 2.0),
                color: [0.0, 0.0, 0.0, 0.7],
            }],
            vec![
                FilterOp::ColorMatrix(crate::canvas_filter::saturate_matrix(0.3)),
                FilterOp::Blur(1.0, 1.0),
            ],
            vec![FilterOp::LuminanceToAlpha],
            vec![FilterOp::Transfer(Box::new([
                TransferFn::Linear(0.5, 0.2),
                TransferFn::Identity,
                TransferFn::Gamma(1.0, 2.0, 0.0),
                TransferFn::Linear(0.8, 0.0),
            ]))],
            // These paint where the input is transparent: the whole bitmap.
            vec![FilterOp::ColorMatrix(raise_alpha)],
            vec![FilterOp::Transfer(Box::new([
                TransferFn::Identity,
                TransferFn::Identity,
                TransferFn::Identity,
                TransferFn::Linear(1.0, 0.1),
            ]))],
            vec![FilterOp::Convolve {
                order_x: 3,
                order_y: 3,
                kernel: vec![0.0, 1.0, 0.0, 1.0, 1.0, 1.0, 0.0, 1.0, 0.0],
                divisor: 5.0,
                bias: 0.0,
                preserve_alpha: false,
            }],
        ];
        for (i, filter) in filters.iter().enumerate() {
            for sh in [None, shadow(4.0, 5.0, 3.0)] {
                for op in [CompositeOp::SourceOver, CompositeOp::Xor, CompositeOp::Copy] {
                    for clip in [&none, &clip] {
                        let got = layered(140, 100, |s| {
                            let mut state = st(clip);
                            state.filter = filter;
                            state.shadow = sh;
                            state.op = op;
                            state.alpha = 0.8;
                            let paint = CanvasPaint::Solid([0.8, 0.1, 0.5, 0.9]);
                            s.fill_path(
                                &circle(50.3, 40.6, 18.2),
                                FillRule::NonZero,
                                &paint,
                                &state,
                            );
                            s.fill_path(
                                &rect(-10.0, 80.0, 30.0, 30.0),
                                FillRule::NonZero,
                                &paint,
                                &state,
                            );
                        });
                        let what = format!("filter {i} {sh:?} {op:?} clip {}", clip.id);
                        assert_layered_same(&what, &got);
                    }
                }
            }
        }
    }

    fn saturate_identity() -> [f32; 20] {
        crate::canvas_filter::saturate_matrix(1.0)
    }

    /// A system font's glyph run of `text`, if there is a font.
    fn text_runs(text: &str, size: f32) -> Option<Vec<GlyphRun>> {
        let mut ctx = rustomium_text::FontContext::with_system_fonts();
        let style = rustomium_text::TextStyle {
            size,
            ..rustomium_text::TextStyle::default()
        };
        let shaped = ctx.shape(text, &style);
        let mut list = crate::display_list::DisplayList::new();
        list.text(
            &shaped,
            crate::geom::Point::new(0.0, 0.0),
            crate::geom::Color::BLACK,
        );
        let runs: Vec<GlyphRun> = list
            .items()
            .iter()
            .filter_map(|item| match item {
                crate::display_list::DisplayItem::Glyphs(run) => Some(run.clone()),
                _ => None,
            })
            .collect();
        (!runs.is_empty()).then_some(runs)
    }

    #[test]
    fn glyph_bounds_cover_the_drawn_pixels() {
        let Some(runs) = text_runs("Wgjq|Å@", 23.0) else {
            eprintln!("no font: skipped");
            return;
        };
        let none = Clip::default();
        let paint = CanvasPaint::Solid([1.0, 0.0, 0.0, 1.0]);
        let stroke = StrokeParams {
            width: 4.0,
            join: LineJoin::Miter,
            miter_limit: 10.0,
            ..StrokeParams::default()
        }
        .to_kurbo();
        for case in 0..4 {
            let mut s = CanvasSurface::new(200, 120).unwrap();
            let mut state = st(&none);
            if case >= 2 {
                state.transform = [0.8, 0.6, -0.6, 0.8, 60.0, 5.0];
            }
            let text = [1.2, 0.0, 0.3, 1.0, 20.3, 60.7];
            let cmd = Cmd::Glyphs(&runs, &text, (case % 2 == 1).then_some(&stroke));
            s.draw(&cmd, &paint, &state);
            let b = cmd_bounds(&cmd, &state);
            assert!(b != UNBOUNDED);
            let data = s.get_image_data(0, 0, 200, 120);
            let mut touched = 0;
            for (i, p) in data.as_chunks::<4>().0.iter().enumerate() {
                if p[3] != 0 {
                    touched += 1;
                    let (x, y) = ((i % 200) as f64, (i / 200) as f64);
                    assert!(
                        x > b[0] && x + 1.0 < b[2] && y > b[1] && y + 1.0 < b[3],
                        "case {case}: pixel ({x}, {y}) outside {b:?}"
                    );
                }
            }
            assert!(touched > 0, "case {case}");
        }
    }

    #[test]
    fn text_shadows_of_bounded_layers_match_the_whole_bitmap() {
        let Some(runs) = text_runs("Step 12", 13.0) else {
            eprintln!("no font: skipped");
            return;
        };
        let none = Clip::default();
        let clip = fractional_clip(11);
        for (blur, dx, dy) in SHADOWS {
            for clip in [&none, &clip] {
                let got = layered(200, 120, |s| {
                    let mut state = st(clip);
                    state.shadow = shadow(blur, dx, dy);
                    let paint = CanvasPaint::Solid([1.0, 1.0, 1.0, 1.0]);
                    for (i, (x, y)) in [(20.5, 30.0), (150.0, 115.0), (-10.0, 60.0)]
                        .into_iter()
                        .enumerate()
                    {
                        let text = [1.0, 0.0, 0.0, 1.0, x, y];
                        state.transform = if i == 1 {
                            [0.9, 0.3, -0.3, 0.9, 5.0, -20.0]
                        } else {
                            IDENTITY
                        };
                        s.draw_glyphs(&runs, &text, None, &paint, &state);
                    }
                });
                assert_layered_same(
                    &format!("text shadow {blur} {dx} {dy} clip {}", clip.id),
                    &got,
                );
            }
        }
    }
}
