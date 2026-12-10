//! Vector rendering of PDF pages (docs/design-pdf.md §3, "raster vs
//! vector"): a `hayro-interpret` [`Device`] that records the page as our
//! [`DisplayList`] (paths, glyph outlines, images, clips, opacity groups,
//! gradients) instead of rasterizing it, so the compositor (Vello) draws it
//! sharp at any zoom.
//!
//! The list is recorded in device pixels at one scale (hairlines are one
//! device pixel wide there, shadings that are not plain gradients are
//! sampled at that resolution, large images are decoded at about their
//! size on screen) and reused for nearby scales under a transform.
//!
//! Soft masks (luminosity or alpha, with transfer functions) are recorded
//! too, then drawn by our CPU renderer into an alpha image at device
//! resolution that masks the group or drawing ([`DisplayItem::PushMask`]).
//!
//! Tiling patterns are recorded too: their cell is drawn by the CPU
//! renderer into an image that the list tiles under the pattern matrix
//! (stencil masks painted with a pattern mask that pattern).
//!
//! A recording fails (see [`Unsupported`]) only when it grows too large
//! or hayro panics. A page too large to keep as vectors is drawn into an
//! image by our CPU renderer instead ([`record_prefix`], `pdf.rs`).

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use hayro_interpret::encode::{EncodedShadingType, texture_dimensions};
use hayro_interpret::font::{Glyph, GlyphRun};
use hayro_interpret::gradient::SvgGradientKind;
use hayro_interpret::hayro_syntax::page::Page;
use hayro_interpret::kurbo::{
    self, Affine as KAffine, BezPath, PathEl as KEl, Point as KPoint, Rect as KRect, Shape as _,
};
use hayro_interpret::pattern::{Pattern, TilingPattern};
use hayro_interpret::util::{RectExt as _, x_y_advances};
use hayro_interpret::{
    BlendMode, CacheKey, ClipPath, Context, Device, DrawMode, DrawProps, FillRule as PdfFillRule,
    Image as PdfImage, ImageData, ImageDrawProps, InterpreterCache, InterpreterSettings, LumaData,
    MaskType, Paint, SoftMask, StrokeProps, TransformExt, interpret_page,
};
use rustomium_gfx::{
    Affine, BlendMode as Blend, Brush, Color, DisplayItem, DisplayList, FillRule, GradientStop,
    Image, ImageSmoothing, LineCap, LineJoin, Path, Point, Rect, RgbaImage, Shape, StrokeStyle,
};

/// Why a page could not be recorded as vectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsupported {
    /// Too large a recording (items).
    TooLarge,
    /// hayro panicked.
    Panic,
}

/// Most display items in one page's recording; more and the page is
/// rasterized (huge maps and plots draw faster as one image).
pub const MAX_ITEMS: usize = 400_000;
/// Largest side of a sampled shading texture (px).
const MAX_TEXTURE_SIDE: u32 = 4096;
/// Most pixels of a soft mask image (larger pages get a coarser mask).
const MAX_MASK_PIXELS: f64 = 4.0 * 1024.0 * 1024.0;
/// Most pixels of a tiling pattern's cell image (larger cells are drawn
/// at a lower resolution and scaled up).
const MAX_CELL_PIXELS: f64 = 4.0 * 1024.0 * 1024.0;
/// Largest side of a tiling pattern's cell image (px).
const MAX_CELL_SIDE: f64 = 4096.0;
/// Most copies of a pattern cell drawn into its image, per axis (a cell
/// much larger than its step overlaps that many neighbours).
const MAX_CELL_COPIES: i64 = 64;

/// Decoded images kept across recordings of a page (by hayro's cache
/// key and the size they were decoded at).
pub type ImageCache = HashMap<(u128, u32, u32), Image>;

/// A page recorded as vectors.
#[derive(Debug, Clone)]
pub struct VectorPage {
    /// The items, in device pixels at [`VectorPage::scale`], over a white
    /// page `width × height` points at that scale.
    pub list: Arc<DisplayList>,
    /// Device pixels per point it was recorded at.
    pub scale: f32,
    /// Approximate size in bytes (path elements, images).
    pub bytes: usize,
}

/// Records page `page` (`size` in points) at `scale` device pixels per
/// point, in at most `max_items` items.
pub fn record(
    page: &Page<'_>,
    size: (f32, f32),
    scale: f32,
    images: &mut ImageCache,
    max_items: usize,
) -> Result<VectorPage, Unsupported> {
    let (page, complete) = record_prefix(page, size, scale, images, max_items)?;
    if complete {
        Ok(page)
    } else {
        Err(Unsupported::TooLarge)
    }
}

/// Like [`record`], but a page that needs more than `max_items` items is
/// cut short (what it draws after them is left out) instead of failing;
/// the flag says whether the page is complete. `Err` only when hayro
/// panicked.
pub fn record_prefix(
    page: &Page<'_>,
    size: (f32, f32),
    scale: f32,
    images: &mut ImageCache,
    max_items: usize,
) -> Result<(VectorPage, bool), Unsupported> {
    let (w, h) = size;
    let target = KRect::new(0.0, 0.0, f64::from(w * scale), f64::from(h * scale));
    let recorded = catch_unwind(AssertUnwindSafe(|| {
        let cache = InterpreterCache::new();
        let transform = KAffine::scale(f64::from(scale)) * page.initial_transform(true).to_kurbo();
        let mut context = Context::new(
            transform,
            target,
            &cache,
            page.xref(),
            InterpreterSettings::default(),
        );
        let mut device = Recorder {
            list: DisplayList::new(),
            failed: None,
            target,
            images,
            bytes: 0,
            in_pattern_or_type3: 0,
            masks: HashMap::new(),
            groups: Vec::new(),
            cells: HashMap::new(),
            max_items,
        };
        // Pages are white; clip to the crop box (the media box beyond it
        // is not shown).
        let crop = transform.transform_rect_bbox(page.intersected_crop_box().to_kurbo());
        device.list.push(DisplayItem::Fill {
            shape: Shape::Rect(rect(target)),
            brush: Brush::Solid(Color::WHITE),
            rule: FillRule::NonZero,
        });
        device
            .list
            .push_clip(Shape::Rect(rect(crop.intersect(target))));
        interpret_page(page, &mut context, &mut device);
        (device.list, device.failed, device.bytes)
    }));
    let (mut list, failed, bytes) = recorded.map_err(|_| Unsupported::Panic)?;
    // (hayro balances its pushes and pops; a broken content stream, or a
    // recording cut short, could leave some open.)
    while list.depth() > 1 {
        list.pop();
    }
    // The page is an isolated group (PDF 11.4.7): what blends in it does
    // not blend with the paper (clips do not isolate).
    let blends = |i: &DisplayItem| matches!(i, DisplayItem::PushBlend(m) if *m != Blend::Normal);
    if list.depth() == 1 && list.items().iter().any(blends) {
        // (After the paper and the crop box clip.)
        list.wrap_since(2, DisplayItem::PushBlend(Blend::Normal));
    }
    while list.depth() > 0 {
        list.pop();
    }
    let page = VectorPage {
        bytes: bytes + list.len() * std::mem::size_of::<DisplayItem>(),
        list: Arc::new(list),
        scale,
    };
    Ok((page, failed.is_none()))
}

struct Recorder<'c> {
    list: DisplayList,
    failed: Option<Unsupported>,
    /// The page in device pixels.
    target: KRect,
    images: &'c mut ImageCache,
    bytes: usize,
    /// Inside a Type 3 glyph (no minimum stroke width there).
    in_pattern_or_type3: u32,
    /// Soft masks drawn, by hayro's cache key.
    masks: HashMap<u128, Option<Image>>,
    /// The open transparency groups: their masks, and whether they are
    /// blended (a `PushBlend` around their `PushOpacity`).
    groups: Vec<(Option<Image>, bool)>,
    /// Tiling pattern cells drawn, by [`CellKey`].
    cells: HashMap<CellKey, Image>,
    /// Most items in the list.
    max_items: usize,
}

/// A tiling pattern's cell image: the pattern (its cache key covers the
/// matrix and an uncoloured pattern's colour), stroke or fill, and the
/// image's placement in pattern space (start and pixels per unit, bits)
/// and size.
type CellKey = (u128, bool, [u64; 4], (u32, u32));

/// How a tiling pattern's cell maps to its image along one axis (as hayro
/// does it): when the painted area spans at least one step, the image is
/// one step long (a whole number of pixels) and repeats; otherwise it
/// covers just the area.
struct TileAxis {
    /// Where the image starts, in pattern space.
    start: f64,
    /// Image pixels per pattern space unit.
    scale: f64,
    /// Image pixels.
    size: u32,
    /// The step between cells (pattern space).
    step: f64,
    /// The steps at which the cell is drawn into the image.
    copies: std::ops::RangeInclusive<i64>,
}

impl TileAxis {
    /// The axis for a cell spanning `cell` with `step`, drawn at `scale`
    /// device pixels per unit over `area` (pattern space).
    fn new(scale: f64, cell: (f64, f64), step: f32, area: (f64, f64)) -> TileAxis {
        let step = f64::from(step.abs());
        let width = cell.1 - cell.0;
        let visible = (area.1 - area.0).max(0.0);
        let scale = (step * scale).round().max(1.0) / step;
        let clamp = |lo: i64, hi: i64| lo.max(hi - MAX_CELL_COPIES + 1)..=hi;
        if visible >= step {
            TileAxis {
                start: cell.0,
                scale,
                size: (step * scale).round() as u32,
                step,
                copies: clamp((-width / step).floor() as i64 + 1, 0),
            }
        } else {
            let start = cell.0 + ((area.0 - cell.0) * scale).floor() / scale;
            TileAxis {
                start,
                scale,
                size: ((area.1 - start) * scale).ceil().max(1.0) as u32,
                step,
                copies: clamp(
                    ((area.0 - cell.1) / step).ceil() as i64,
                    ((area.1 - cell.0) / step).floor() as i64,
                ),
            }
        }
    }
}

fn rect(r: KRect) -> Rect {
    Rect::new(r.x0 as f32, r.y0 as f32, r.x1 as f32, r.y1 as f32)
}

fn affine(a: KAffine) -> Affine {
    Affine(a.as_coeffs())
}

fn point(p: KPoint) -> Point {
    Point::new(p.x as f32, p.y as f32)
}

/// Our path of a kurbo path.
fn path(p: &BezPath) -> Path {
    let mut out = Path::new();
    for el in p.elements() {
        match *el {
            KEl::MoveTo(a) => out.move_to(a.x as f32, a.y as f32),
            KEl::LineTo(a) => out.line_to(a.x as f32, a.y as f32),
            KEl::QuadTo(c, a) => out.quad_to(c.x as f32, c.y as f32, a.x as f32, a.y as f32),
            KEl::CurveTo(c1, c2, a) => out.curve_to(
                c1.x as f32,
                c1.y as f32,
                c2.x as f32,
                c2.y as f32,
                a.x as f32,
                a.y as f32,
            ),
            KEl::ClosePath => out.close(),
        };
    }
    out
}

fn fill_rule(r: PdfFillRule) -> FillRule {
    match r {
        PdfFillRule::NonZero => FillRule::NonZero,
        PdfFillRule::EvenOdd => FillRule::EvenOdd,
    }
}

fn blend_mode(b: BlendMode) -> Blend {
    match b {
        BlendMode::Normal => Blend::Normal,
        BlendMode::Multiply => Blend::Multiply,
        BlendMode::Screen => Blend::Screen,
        BlendMode::Overlay => Blend::Overlay,
        BlendMode::Darken => Blend::Darken,
        BlendMode::Lighten => Blend::Lighten,
        BlendMode::ColorDodge => Blend::ColorDodge,
        BlendMode::ColorBurn => Blend::ColorBurn,
        BlendMode::HardLight => Blend::HardLight,
        BlendMode::SoftLight => Blend::SoftLight,
        BlendMode::Difference => Blend::Difference,
        BlendMode::Exclusion => Blend::Exclusion,
        BlendMode::Hue => Blend::Hue,
        BlendMode::Saturation => Blend::Saturation,
        BlendMode::Color => Blend::Color,
        BlendMode::Luminosity => Blend::Luminosity,
    }
}

fn color(c: [u8; 4]) -> Color {
    Color::rgba(c[0], c[1], c[2], c[3])
}

/// The larger scale factor of a transform's axes.
fn max_factor(t: &KAffine) -> f64 {
    let c = t.as_coeffs();
    (c[0].hypot(c[1])).max(c[2].hypot(c[3]))
}

impl Recorder<'_> {
    fn fail(&mut self, why: Unsupported) {
        if self.failed.is_none() {
            self.failed = Some(why);
        }
    }

    fn push(&mut self, item: DisplayItem) {
        if self.list.len() >= self.max_items {
            self.fail(Unsupported::TooLarge);
            return;
        }
        if let DisplayItem::Fill {
            shape: Shape::Path(p),
            ..
        }
        | DisplayItem::Stroke {
            shape: Shape::Path(p),
            ..
        }
        | DisplayItem::PushClip(Shape::Path(p), _) = &item
        {
            self.bytes += std::mem::size_of_val(p.elements());
        }
        self.list.push(item);
    }

    /// Runs `draw` inside a group blended with `blend` (no group for
    /// normal blending).
    fn blended(&mut self, blend: BlendMode, draw: impl FnOnce(&mut Self)) {
        if blend == BlendMode::Normal {
            draw(self);
            return;
        }
        self.list.push(DisplayItem::PushBlend(blend_mode(blend)));
        draw(self);
        self.list.pop();
    }

    /// A recorder for a part drawn separately (a soft mask, a pattern
    /// cell) over `target`.
    fn child(&mut self, target: KRect, in_pattern_or_type3: u32) -> Recorder<'_> {
        Recorder {
            list: DisplayList::new(),
            failed: None,
            target,
            images: &mut *self.images,
            bytes: 0,
            in_pattern_or_type3,
            masks: HashMap::new(),
            groups: Vec::new(),
            cells: HashMap::new(),
            max_items: self.max_items,
        }
    }

    /// The soft mask `mask` as an alpha image over the page (device
    /// pixels): its group recorded, drawn by our CPU renderer (over the
    /// backdrop colour for a luminosity mask), its luminance or alpha put
    /// through the transfer function.
    fn mask_image(&mut self, mask: &SoftMask<'_>) -> Option<Image> {
        let key = mask.cache_key();
        if let Some(m) = self.masks.get(&key) {
            return m.clone();
        }
        let mut sub = self.child(self.target, 0);
        mask.interpret(&mut sub);
        if let Some(why) = sub.failed {
            self.fail(why);
            return None;
        }
        let mut list = sub.list;
        while list.depth() > 0 {
            list.pop();
        }
        let (tw, th) = (self.target.width(), self.target.height());
        let k = (MAX_MASK_PIXELS / (tw * th).max(1.0)).sqrt().min(1.0);
        let (w, h) = (
            ((tw * k).ceil() as u32).max(1),
            ((th * k).ceil() as u32).max(1),
        );
        let mut scaled = DisplayList::new();
        scaled.push_transform(Affine::scale(k as f32));
        scaled.push_list(Arc::new(list));
        scaled.pop();
        let luminosity = matches!(mask.mask_type(), MaskType::Luminosity);
        let background = if luminosity {
            let [r, g, b, _] = mask.background_color().to_rgba().to_rgba8();
            Color::rgb(r, g, b)
        } else {
            Color::TRANSPARENT
        };
        let drawn = rustomium_gfx::CpuRenderer::new().render(&scaled, w, h, 1.0, background);
        let mut alpha: Vec<u8> = drawn
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|px| {
                if luminosity {
                    let l = 0.2126 * f32::from(px[0])
                        + 0.7152 * f32::from(px[1])
                        + 0.0722 * f32::from(px[2]);
                    l.round().clamp(0.0, 255.0) as u8
                } else {
                    px[3]
                }
            })
            .collect();
        if let Some(f) = mask.transfer_function() {
            f.apply_to(&mut alpha);
        }
        let mut rgba = Vec::with_capacity(alpha.len() * 4);
        for a in alpha {
            rgba.extend_from_slice(&[0, 0, 0, a]);
        }
        self.bytes += rgba.len();
        let image = Image::from_rgba(RgbaImage {
            width: w,
            height: h,
            data: rgba,
        });
        self.masks.insert(key, Some(image.clone()));
        Some(image)
    }

    /// Masks what was drawn since the group's `PushOpacity` with `mask`.
    fn apply_mask(&mut self, mask: Image) {
        let page = rect(self.target);
        self.list.push(DisplayItem::PushMask(Shape::Rect(page)));
        self.list.push(DisplayItem::Image {
            image: mask,
            dest: page,
        });
        self.list.pop();
    }

    /// Runs `draw` inside a group masked by `mask`, if any.
    fn masked(&mut self, mask: Option<&SoftMask<'_>>, draw: impl FnOnce(&mut Self)) {
        let Some(mask) = mask else {
            draw(self);
            return;
        };
        let Some(image) = self.mask_image(mask) else {
            return;
        };
        self.list.push(DisplayItem::PushOpacity(1.0));
        draw(self);
        self.apply_mask(image);
        self.list.pop();
    }

    /// Fills `device_path` (device pixels) with `paint`.
    fn fill_device_path(
        &mut self,
        device_path: &BezPath,
        paint: &Paint<'_>,
        rule: FillRule,
        is_stroke: bool,
    ) {
        if device_path.elements().is_empty() {
            return;
        }
        let bbox = device_path.bounding_box();
        if !bbox.overlaps(self.target) {
            return;
        }
        match paint {
            Paint::Color(c) => {
                let c = color(c.to_rgba().to_rgba8());
                if c.a == 0 {
                    return;
                }
                self.push(DisplayItem::Fill {
                    shape: Shape::Path(path(device_path)),
                    brush: Brush::Solid(c),
                    rule,
                });
            }
            Paint::Pattern(p) => match &**p {
                Pattern::Shading(s) => {
                    let clip = s.shading.clip_path.clone();
                    if let Some(c) = &clip {
                        self.push(DisplayItem::PushClip(
                            Shape::Path(path(c)),
                            FillRule::NonZero,
                        ));
                    }
                    self.shade(device_path, rule, s, bbox);
                    if clip.is_some() {
                        self.push(DisplayItem::Pop);
                    }
                }
                Pattern::Tiling(t) => self.tiling(device_path, rule, t, bbox, is_stroke),
            },
        }
    }

    /// Fills `device_path` (bounds `bbox`) with a tiling pattern: its cell
    /// recorded, drawn by our CPU renderer into an image of one step (the
    /// copies that overlap it included) at about device resolution, and
    /// that image tiled under the pattern matrix. When the area is smaller
    /// than a step, the image covers just the area.
    fn tiling(
        &mut self,
        device_path: &BezPath,
        rule: FillRule,
        t: &TilingPattern<'_>,
        bbox: KRect,
        is_stroke: bool,
    ) {
        let area = bbox.intersect(self.target);
        let det = t.matrix.determinant();
        if area.width() <= 0.0 || area.height() <= 0.0 || !(det.is_finite() && det.abs() > 1e-12) {
            return;
        }
        let area = t.matrix.inverse().transform_rect_bbox(area);
        let (xa, ya) = x_y_advances(&t.matrix);
        let axes = |k: f64| {
            (
                TileAxis::new(
                    xa.length() * k,
                    (t.bbox.x0, t.bbox.x1),
                    t.x_step,
                    (area.x0, area.x1),
                ),
                TileAxis::new(
                    ya.length() * k,
                    (t.bbox.y0, t.bbox.y1),
                    t.y_step,
                    (area.y0, area.y1),
                ),
            )
        };
        // Large cells (or areas, without repetition) at a lower resolution.
        let mut k = 1.0;
        let (mut x, mut y) = axes(k);
        for _ in 0..4 {
            let (w, h) = (f64::from(x.size), f64::from(y.size));
            let shrink = (MAX_CELL_SIDE / w.max(h)).min((MAX_CELL_PIXELS / (w * h)).sqrt());
            if shrink >= 1.0 {
                break;
            }
            k *= shrink * 0.95;
            (x, y) = axes(k);
        }
        let (w, h) = (f64::from(x.size), f64::from(y.size));
        if w.max(h) > MAX_CELL_SIDE || w * h > MAX_CELL_PIXELS {
            return;
        }
        let key: CellKey = (
            t.cache_key(),
            is_stroke,
            [
                x.start.to_bits(),
                y.start.to_bits(),
                x.scale.to_bits(),
                y.scale.to_bits(),
            ],
            (x.size, y.size),
        );
        let image = match self.cells.get(&key) {
            Some(image) => image.clone(),
            None => {
                let Some(image) = self.cell_image(t, &x, &y, is_stroke) else {
                    return;
                };
                self.bytes += x.size as usize * y.size as usize * 4;
                self.cells.insert(key, image.clone());
                image
            }
        };
        // Image pixels to device pixels, and the area in image pixels.
        let to_device = t.matrix
            * KAffine::translate((x.start, y.start))
            * KAffine::scale_non_uniform(1.0 / x.scale, 1.0 / y.scale);
        let local = KRect::new(
            (area.x0 - x.start) * x.scale,
            (area.y0 - y.start) * y.scale,
            (area.x1 - x.start) * x.scale,
            (area.y1 - y.start) * y.scale,
        );
        let fade = t.opacity < 1.0;
        self.push(DisplayItem::PushClip(Shape::Path(path(device_path)), rule));
        if fade {
            self.push(DisplayItem::PushOpacity(t.opacity.max(0.0)));
        }
        self.push(DisplayItem::PushTransform(affine(to_device)));
        self.push(DisplayItem::TiledImage {
            image,
            tile: Rect::new(0.0, 0.0, x.size as f32, y.size as f32),
            area: rect(local),
            smoothing: ImageSmoothing::Smooth,
        });
        self.push(DisplayItem::Pop);
        if fade {
            self.push(DisplayItem::Pop);
        }
        self.push(DisplayItem::Pop);
    }

    /// The image of a tiling pattern's cell along `x` and `y` (see
    /// [`TileAxis`]); an uncoloured pattern is drawn in its paint's colour.
    fn cell_image(
        &mut self,
        t: &TilingPattern<'_>,
        x: &TileAxis,
        y: &TileAxis,
        is_stroke: bool,
    ) -> Option<Image> {
        let to_image =
            KAffine::scale_non_uniform(x.scale, y.scale) * KAffine::translate((-x.start, -y.start));
        // The cell is recorded once and drawn at each step.
        let mut sub = self.child(to_image.transform_rect_bbox(t.bbox), 1);
        t.interpret(&mut sub, to_image, is_stroke);
        let (failed, mut cell) = (sub.failed, sub.list);
        if let Some(why) = failed {
            self.fail(why);
            return None;
        }
        while cell.depth() > 0 {
            cell.pop();
        }
        let cell = Arc::new(cell);
        let mut list = DisplayList::new();
        for j in y.copies.clone() {
            for i in x.copies.clone() {
                list.push_transform(Affine::translate(
                    (i as f64 * x.step * x.scale) as f32,
                    (j as f64 * y.step * y.scale) as f32,
                ));
                list.push_list(cell.clone());
                list.pop();
            }
        }
        let drawn = rustomium_gfx::CpuRenderer::new().render(
            &list,
            x.size,
            y.size,
            1.0,
            Color::TRANSPARENT,
        );
        Some(Image::from_rgba(drawn))
    }

    /// Fills `device_path` with a shading: a native gradient when hayro
    /// can express it as one, else a texture sampled at device resolution.
    fn shade(
        &mut self,
        device_path: &BezPath,
        rule: FillRule,
        s: &hayro_interpret::pattern::ShadingPattern,
        bbox: KRect,
    ) {
        let bbox = bbox.intersect(self.target);
        if bbox.width() <= 0.0 || bbox.height() <= 0.0 {
            return;
        }
        let encoded = s.encode();
        if let EncodedShadingType::RadialAxial(gradient) = &encoded.shading_type
            && let Some(native) = gradient.as_svg_gradient(&encoded, bbox, 0.01)
        {
            let stops: Vec<GradientStop> = native
                .stops
                .iter()
                .map(|st| {
                    let [r, g, b, a] = st.color;
                    let u = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    GradientStop::new(st.offset, Color::rgba(u(r), u(g), u(b), u(a)))
                })
                .collect();
            let brush = match native.kind {
                SvgGradientKind::Linear { start, end } => Some(Brush::LinearGradient {
                    start: point(start),
                    end: point(end),
                    stops,
                }),
                SvgGradientKind::Radial {
                    start_center,
                    start_radius,
                    end_center,
                    end_radius,
                } if start_radius.abs() < 1e-6 && (start_center - end_center).hypot() < 1e-6 => {
                    Some(Brush::RadialGradient {
                        center: point(end_center),
                        radius: end_radius,
                        stops,
                    })
                }
                SvgGradientKind::Radial { .. } => None,
            };
            if let Some(brush) = brush {
                // The gradient lives in its own space: fill the path mapped
                // there, under the gradient's transform.
                let local = native.transform.inverse() * device_path.clone();
                self.push(DisplayItem::PushTransform(affine(native.transform)));
                self.push(DisplayItem::Fill {
                    shape: Shape::Path(path(&local)),
                    brush,
                    rule,
                });
                self.push(DisplayItem::Pop);
                return;
            }
        }
        let (tw, th) = texture_dimensions(bbox, 1.0);
        let k = (f64::from(MAX_TEXTURE_SIDE) / f64::from(tw.max(th).max(1))).min(1.0) as f32;
        let (tw, th) = texture_dimensions(bbox, k);
        if tw == 0 || th == 0 {
            return;
        }
        let mut data = Vec::with_capacity(tw as usize * th as usize * 4);
        let (tw, th, grid) = encoded.sample_texture(bbox, k, |[r, g, b, a]| {
            let u = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            data.extend_from_slice(&[u(r * a), u(g * a), u(b * a), u(a)]);
        });
        if data.len() != tw as usize * th as usize * 4 {
            return;
        }
        let image = Image::from_premultiplied_rgba(RgbaImage {
            width: tw,
            height: th,
            data,
        });
        self.bytes += tw as usize * th as usize * 4;
        self.push(DisplayItem::PushClip(Shape::Path(path(device_path)), rule));
        self.push(DisplayItem::PushTransform(affine(grid)));
        self.push(DisplayItem::Image {
            image,
            dest: Rect::new(0.0, 0.0, tw as f32, th as f32),
        });
        self.push(DisplayItem::Pop);
        self.push(DisplayItem::Pop);
    }

    /// The stroke style for `props` under `transform` (at least one device
    /// pixel wide, as hayro and the PDF specification ask, except in
    /// patterns and Type 3 glyphs; text strokes down to a quarter pixel).
    fn stroke_style(&self, s: &StrokeProps, transform: &KAffine, is_text: bool) -> StrokeStyle {
        let threshold = if is_text { 0.25 } else { 1.0 };
        let factor = max_factor(transform).max(1e-9) as f32;
        let mut width = s.line_width.max(0.01 / factor);
        if width * factor < threshold && self.in_pattern_or_type3 == 0 {
            width = threshold / factor;
        }
        StrokeStyle {
            width,
            cap: match s.line_cap {
                kurbo::Cap::Butt => LineCap::Butt,
                kurbo::Cap::Round => LineCap::Round,
                kurbo::Cap::Square => LineCap::Square,
            },
            join: match s.line_join {
                kurbo::Join::Miter => LineJoin::Miter,
                kurbo::Join::Round => LineJoin::Round,
                kurbo::Join::Bevel => LineJoin::Bevel,
            },
            dashes: s.dash_array.iter().copied().collect(),
            dash_offset: s.dash_offset,
            miter_limit: s.miter_limit,
        }
    }

    /// Strokes `user_path` (user space of `transform`).
    fn stroke(
        &mut self,
        user_path: &BezPath,
        transform: KAffine,
        paint: &Paint<'_>,
        s: &StrokeProps,
        is_text: bool,
    ) {
        let style = self.stroke_style(s, &transform, is_text);
        match paint {
            Paint::Color(c) => {
                let c = color(c.to_rgba().to_rgba8());
                if c.a == 0 {
                    return;
                }
                self.push(DisplayItem::PushTransform(affine(transform)));
                self.push(DisplayItem::Stroke {
                    shape: Shape::Path(path(user_path)),
                    brush: Brush::Solid(c),
                    style,
                });
                self.push(DisplayItem::Pop);
            }
            Paint::Pattern(_) => {
                // The stroke's outline, filled with the pattern.
                let k = kurbo::Stroke {
                    width: f64::from(style.width),
                    join: match style.join {
                        LineJoin::Miter => kurbo::Join::Miter,
                        LineJoin::Round => kurbo::Join::Round,
                        LineJoin::Bevel => kurbo::Join::Bevel,
                    },
                    miter_limit: f64::from(style.miter_limit),
                    start_cap: s.line_cap,
                    end_cap: s.line_cap,
                    dash_pattern: style.dashes.iter().map(|&d| f64::from(d)).collect(),
                    dash_offset: f64::from(style.dash_offset),
                };
                let outline = kurbo::stroke(
                    user_path.iter(),
                    &k,
                    &kurbo::StrokeOpts::default(),
                    0.05 / max_factor(&transform).max(1e-9),
                );
                self.fill_device_path(&(transform * outline), paint, FillRule::NonZero, true);
            }
        }
    }

    fn image<'a>(&mut self, image: PdfImage<'a, '_>, props: &ImageDrawProps<'a>) {
        let (w, h) = (image.width(), image.height());
        if w == 0 || h == 0 {
            return;
        }
        let local = KRect::new(0.0, 0.0, f64::from(w), f64::from(h));
        if !props
            .transform
            .transform_rect_bbox(local)
            .overlaps(self.target)
        {
            return;
        }
        // About the size it has on screen (the decoder may give less).
        let (ax, ay) = {
            let c = props.transform.as_coeffs();
            (c[0].hypot(c[1]), c[2].hypot(c[3]))
        };
        let want = (
            ((ax * f64::from(w)).ceil() as u32).clamp(1, w),
            ((ay * f64::from(h)).ceil() as u32).clamp(1, h),
        );
        let key = image.cache_key();
        let mut decoded: Option<(Image, (f32, f32), bool)> = None;
        // A stencil painted with a pattern: the stencil as alpha.
        let mut pattern: Option<Paint<'a>> = None;
        match &image {
            PdfImage::Raster(r) => {
                r.with_rgba(
                    |data, alpha| {
                        let sf = data.scale_factors();
                        let smooth = data.interpolate();
                        let img = self
                            .images
                            .get(&(key, want.0, want.1))
                            .cloned()
                            .or_else(|| {
                                let img = rgba_image(data, alpha, want)?;
                                self.images.insert((key, want.0, want.1), img.clone());
                                Some(img)
                            });
                        decoded = img.map(|i| (i, sf, smooth));
                    },
                    Some(want),
                );
            }
            PdfImage::Stencil(s) => {
                s.with_stencil(
                    |luma, paint| {
                        let c = match paint {
                            Paint::Color(c) => c.to_rgba().to_rgba8(),
                            Paint::Pattern(_) => {
                                pattern = Some(paint.clone());
                                [0, 0, 0, 255]
                            }
                        };
                        let sf = luma.scale_factors;
                        let smooth = luma.interpolate;
                        decoded = stencil_image(&luma, c, want).map(|i| (i, sf, smooth));
                    },
                    Some(want),
                );
            }
        }
        let Some((img, (sx, sy), smooth)) = decoded else {
            return;
        };
        self.bytes += img.width() as usize * img.height() as usize * 4;
        // The decoded image covers the same area as the original.
        let transform = props.transform
            * KAffine::scale_non_uniform(f64::from(sx), f64::from(sy))
            * KAffine::scale_non_uniform(
                f64::from(w) / f64::from(sx) / f64::from(img.width()),
                f64::from(h) / f64::from(sy) / f64::from(img.height()),
            );
        let dest = Rect::new(0.0, 0.0, img.width() as f32, img.height() as f32);
        if let Some(paint) = pattern {
            // The pattern over the image's area, masked by the stencil.
            let quad = transform
                * KRect::new(0.0, 0.0, f64::from(img.width()), f64::from(img.height()))
                    .to_path(0.1);
            let bounds = quad.bounding_box().intersect(self.target);
            if bounds.width() <= 0.0 || bounds.height() <= 0.0 {
                return;
            }
            self.push(DisplayItem::PushOpacity(1.0));
            self.fill_device_path(&quad, &paint, FillRule::NonZero, false);
            self.push(DisplayItem::PushMask(Shape::Rect(rect(bounds))));
            self.draw_image(img, transform, dest, smooth);
            self.push(DisplayItem::Pop);
            self.push(DisplayItem::Pop);
            return;
        }
        self.draw_image(img, transform, dest, smooth);
    }

    /// Draws `img` (`dest`: its pixel grid) under `transform`, smoothed or
    /// not.
    fn draw_image(&mut self, img: Image, transform: KAffine, dest: Rect, smooth: bool) {
        self.push(DisplayItem::PushTransform(affine(transform)));
        if smooth {
            self.push(DisplayItem::Image { image: img, dest });
        } else {
            self.push(DisplayItem::TiledImage {
                image: img,
                tile: dest,
                area: dest,
                smoothing: ImageSmoothing::Pixelated,
            });
        }
        self.push(DisplayItem::Pop);
    }
}

/// A straight-alpha RGBA image of decoded PDF image data, reduced by a
/// box filter to about `want` when it is much larger.
fn rgba_image(data: ImageData, alpha: Option<LumaData>, want: (u32, u32)) -> Option<Image> {
    let (w, h) = (data.width(), data.height());
    let n = w as usize * h as usize;
    let mut rgba = Vec::with_capacity(n * 4);
    match &data {
        ImageData::Rgb(d) => {
            if d.data.len() < n * 3 {
                return None;
            }
            for px in d.data[..n * 3].as_chunks::<3>().0 {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        ImageData::Luma(d) => {
            if d.data.len() < n {
                return None;
            }
            for &l in &d.data[..n] {
                rgba.extend_from_slice(&[l, l, l, 255]);
            }
        }
    }
    if let Some(a) = alpha {
        apply_alpha(&mut rgba, w, h, &a);
    }
    let img = downscale(
        RgbaImage {
            width: w,
            height: h,
            data: rgba,
        },
        want,
    );
    Some(Image::from_rgba(img))
}

/// Puts `alpha` (resampled nearest-neighbour when its size differs) into
/// the alpha channel.
fn apply_alpha(rgba: &mut [u8], w: u32, h: u32, a: &LumaData) {
    if a.width == 0 || a.height == 0 || a.data.len() < a.width as usize * a.height as usize {
        return;
    }
    for y in 0..h {
        let ay = (u64::from(y) * u64::from(a.height) / u64::from(h)) as usize;
        for x in 0..w {
            let ax = (u64::from(x) * u64::from(a.width) / u64::from(w)) as usize;
            rgba[(y as usize * w as usize + x as usize) * 4 + 3] =
                a.data[ay * a.width as usize + ax];
        }
    }
}

/// A stencil mask painted with `color`.
fn stencil_image(luma: &LumaData, color: [u8; 4], want: (u32, u32)) -> Option<Image> {
    let n = luma.width as usize * luma.height as usize;
    if n == 0 || luma.data.len() < n {
        return None;
    }
    let mut rgba = Vec::with_capacity(n * 4);
    for &l in &luma.data[..n] {
        let a = (u16::from(l) * u16::from(color[3]) / 255) as u8;
        rgba.extend_from_slice(&[color[0], color[1], color[2], a]);
    }
    let img = downscale(
        RgbaImage {
            width: luma.width,
            height: luma.height,
            data: rgba,
        },
        want,
    );
    Some(Image::from_rgba(img))
}

/// `img` reduced by an integer box filter while it is at least twice
/// `want` in both directions (straight alpha: colours weighted by alpha).
fn downscale(img: RgbaImage, want: (u32, u32)) -> RgbaImage {
    let f = (img.width / want.0.max(1)).min(img.height / want.1.max(1));
    if f < 2 {
        return img;
    }
    let (w, h) = (img.width / f, img.height / f);
    let mut out = Vec::with_capacity(w as usize * h as usize * 4);
    let stride = img.width as usize * 4;
    for y in 0..h as usize {
        for x in 0..w as usize {
            let mut acc = [0u64; 4];
            for dy in 0..f as usize {
                let row = (y * f as usize + dy) * stride;
                for dx in 0..f as usize {
                    let i = row + (x * f as usize + dx) * 4;
                    let a = u64::from(img.data[i + 3]);
                    acc[0] += u64::from(img.data[i]) * a;
                    acc[1] += u64::from(img.data[i + 1]) * a;
                    acc[2] += u64::from(img.data[i + 2]) * a;
                    acc[3] += a;
                }
            }
            let n = u64::from(f * f);
            let a = acc[3];
            let c = |v: u64| v.checked_div(a).unwrap_or(0) as u8;
            out.extend_from_slice(&[c(acc[0]), c(acc[1]), c(acc[2]), (a / n) as u8]);
        }
    }
    RgbaImage {
        width: w,
        height: h,
        data: out,
    }
}

impl<'a> Device<'a> for Recorder<'_> {
    fn draw_path(&mut self, p: &BezPath, props: DrawProps<'a>, mode: &DrawMode) {
        if self.failed.is_some() {
            return;
        }
        let (fill, stroke) = match mode {
            DrawMode::Fill(rule) => (Some(*rule), None),
            DrawMode::Stroke(s) => (None, Some(s)),
            DrawMode::FillAndStroke(rule, s) => (Some(*rule), Some(s)),
            DrawMode::Invisible => (None, None),
        };
        let mask = props.soft_mask.as_ref();
        // The fill and the stroke are blended (and masked) one after the
        // other.
        if let Some(rule) = fill {
            self.blended(props.blend_mode, |me| {
                me.masked(mask, |me| {
                    me.fill_device_path(
                        &(props.transform * p.clone()),
                        &props.paint,
                        fill_rule(rule),
                        false,
                    );
                });
            });
        }
        if let Some(s) = stroke {
            self.blended(props.blend_mode, |me| {
                me.masked(mask, |me| {
                    me.stroke(p, props.transform, &props.paint, s, false);
                });
            });
        }
    }

    fn push_clip_path(&mut self, clip: &ClipPath) {
        // (Pushed even after a failure, so pops stay balanced.)
        self.list.push(DisplayItem::PushClip(
            Shape::Path(path(&clip.path)),
            fill_rule(clip.fill),
        ));
    }

    fn push_clip_rect(&mut self, r: &KRect) {
        self.list.push(DisplayItem::PushClip(
            Shape::Rect(rect(*r)),
            FillRule::NonZero,
        ));
    }

    fn push_transparency_group(
        &mut self,
        opacity: f32,
        mask: Option<SoftMask<'a>>,
        blend: BlendMode,
    ) {
        let image = match &mask {
            Some(m) if self.failed.is_none() => self.mask_image(m),
            _ => None,
        };
        let blended = blend != BlendMode::Normal;
        if blended {
            self.list.push(DisplayItem::PushBlend(blend_mode(blend)));
        }
        self.groups.push((image, blended));
        self.list
            .push(DisplayItem::PushOpacity(opacity.clamp(0.0, 1.0)));
    }

    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, mode: &DrawMode) {
        if self.failed.is_some() {
            return;
        }
        if matches!(mode, DrawMode::Invisible) {
            return;
        }
        let mask = props.soft_mask.clone();
        self.blended(props.blend_mode, |me| {
            me.masked(mask.as_ref(), |me| me.glyph_run(run, &props, mode));
        });
    }

    fn draw_image(&mut self, image: PdfImage<'a, '_>, props: ImageDrawProps<'a>) {
        if self.failed.is_some() {
            return;
        }
        let mask = props.soft_mask.clone();
        self.blended(props.blend_mode, |me| {
            me.masked(mask.as_ref(), |me| me.image(image, &props));
        });
    }

    fn pop_clip(&mut self) {
        if self.list.depth() > 1 {
            self.list.pop();
        }
    }

    fn pop_transparency_group(&mut self) {
        let Some((mask, blended)) = self.groups.pop() else {
            return;
        };
        if let Some(mask) = mask {
            self.apply_mask(mask);
        }
        for _ in 0..1 + usize::from(blended) {
            if self.list.depth() > 1 {
                self.list.pop();
            }
        }
    }
}

impl Recorder<'_> {
    fn glyph_run<'a>(&mut self, run: &GlyphRun<'_, 'a>, props: &DrawProps<'a>, mode: &DrawMode) {
        let (fill, stroke) = match mode {
            DrawMode::Fill(_) => (true, None),
            DrawMode::Stroke(s) => (false, Some(s)),
            DrawMode::FillAndStroke(_, s) => (true, Some(s)),
            DrawMode::Invisible => (false, None),
        };
        // Outline glyphs: one path for the run's fill (device space), one
        // for its stroke (text space).
        let mut filled = BezPath::new();
        let mut stroked = BezPath::new();
        for glyph in run.glyphs() {
            match &**glyph {
                Glyph::Outline(o) => {
                    let outline = o.outline();
                    if fill {
                        filled
                            .extend((props.transform * glyph.transform() * outline.clone()).iter());
                    }
                    if stroke.is_some() {
                        stroked.extend((glyph.transform() * outline).iter());
                    }
                }
                Glyph::Type3(t) => {
                    self.in_pattern_or_type3 += 1;
                    t.interpret(self, props.transform, glyph.transform(), &props.paint);
                    self.in_pattern_or_type3 -= 1;
                }
            }
        }
        if fill {
            self.fill_device_path(&filled, &props.paint, FillRule::NonZero, false);
        }
        if let Some(s) = stroke
            && !stroked.elements().is_empty()
        {
            self.stroke(&stroked, props.transform, &props.paint, s, true);
        }
    }
}
