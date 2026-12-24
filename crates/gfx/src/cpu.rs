//! CPU rendering with Vello CPU (headless screenshots, tests, CI).

use std::collections::HashMap;
use std::fmt;

use vello::kurbo::{self, BezPath, PathEl, Shape as _, Stroke};
use vello::peniko::{
    self, BlendMode, Color as PColor, Compose, Extend, Fill, ImageAlphaType, ImageBrush,
    ImageQuality, ImageSampler, Mix,
};
use vello_cpu::{
    ImageSource, Level, Pixmap, RasterizerSettings, RenderContext, RenderSettings, Resources,
    TargetInit,
};

use crate::damage::DamageRect;
use crate::display_list::{DisplayList, GlyphRun, ImageSmoothing};
use crate::encode::{self, Backend, to_color};
use crate::geom::Color;
use crate::image::{Image, RgbaImage};
use crate::video::{CpuVideos, NoVideo, VideoFrames};

/// Most pixels of one video frame drawn by the CPU renderer (larger
/// frames are shrunk first): 4K.
const CPU_VIDEO_PIXELS: u64 = 3840 * 2160;

/// Most bytes of path coverage (as [`path_coverage`] estimates them) in
/// one scene of Vello CPU: it keeps them in one buffer and panics when that
/// passes 2 GiB. Scenes with more are drawn in parts.
const MAX_COVERAGE: u64 = 1 << 29;

/// Renders display lists to RGBA buffers on the CPU.
///
/// Uses the same encoder as the GPU renderers, so output matches the
/// windowed path (up to anti-aliasing differences).
pub struct CpuRenderer {
    resources: Resources,
    images: HashMap<u64, vello_cpu::Image>,
    patterns: HashMap<(u64, bool, bool, bool), vello_cpu::Image>,
    /// Video frames converted to RGBA, per player.
    videos: CpuVideos,
    /// Paints of the video images drawn by the last render (by image id
    /// and smoothing), so a paused video is not prepared again.
    video_paints: HashMap<(u64, bool), (vello_cpu::Image, u64)>,
    renders: u64,
    level: Level,
    max_coverage: u64,
}

impl fmt::Debug for CpuRenderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CpuRenderer")
            .field("cached_images", &self.images.len())
            .finish_non_exhaustive()
    }
}

impl Default for CpuRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl CpuRenderer {
    /// A renderer using the best SIMD level of this machine.
    pub fn new() -> Self {
        Self {
            resources: Resources::new(),
            images: HashMap::new(),
            patterns: HashMap::new(),
            videos: CpuVideos::default(),
            video_paints: HashMap::new(),
            renders: 0,
            level: Level::try_detect().unwrap_or(Level::baseline()),
            max_coverage: MAX_COVERAGE,
        }
    }

    /// A renderer pinned to the baseline SIMD level of the architecture, for
    /// output that is as reproducible as possible across machines (golden tests).
    pub fn deterministic() -> Self {
        Self {
            level: Level::baseline(),
            ..Self::new()
        }
    }

    /// Renders `list` into a `width` × `height` device-pixel image.
    ///
    /// `scale` is the device scale factor applied to the logical coordinates
    /// of the list; the target is first cleared to `background`.
    ///
    /// # Panics
    ///
    /// Panics if `width` or `height` exceed 65535.
    pub fn render(
        &mut self,
        list: &DisplayList,
        width: u32,
        height: u32,
        scale: f32,
        background: Color,
    ) -> RgbaImage {
        self.render_with_videos(list, width, height, scale, background, &NoVideo)
    }

    /// [`CpuRenderer::render`], drawing the current frame of each
    /// [`crate::DisplayItem::Video`] from `videos` (converted from YUV on
    /// the CPU, once per frame), or its [`VideoFrames::image`].
    ///
    /// # Panics
    ///
    /// Panics if `width` or `height` exceed 65535.
    pub fn render_with_videos(
        &mut self,
        list: &DisplayList,
        width: u32,
        height: u32,
        scale: f32,
        background: Color,
        videos: &dyn VideoFrames,
    ) -> RgbaImage {
        let region = DamageRect::new(0, 0, width, height);
        self.render_region(list, width, height, scale, background, videos, region)
    }

    /// The pixels of `region` of what [`CpuRenderer::render_with_videos`]
    /// draws into a `width` × `height` image: the same values, drawing
    /// only what shows there (a window's damaged region).
    ///
    /// # Panics
    ///
    /// Panics if `width` or `height` exceed 65535.
    #[allow(clippy::too_many_arguments)]
    pub fn render_region(
        &mut self,
        list: &DisplayList,
        width: u32,
        height: u32,
        scale: f32,
        background: Color,
        videos: &dyn VideoFrames,
        region: DamageRect,
    ) -> RgbaImage {
        self.videos.begin();
        let last = self.renders;
        self.video_paints.retain(|_, p| p.1 >= last);
        self.renders += 1;
        let w = u16::try_from(width).expect("width fits in u16");
        let h = u16::try_from(height).expect("height fits in u16");
        let (rw, rh) = (
            u16::try_from(region.width.min(width.saturating_sub(region.x))).unwrap_or(0),
            u16::try_from(region.height.min(height.saturating_sub(region.y))).unwrap_or(0),
        );
        if rw == 0 || rh == 0 {
            return RgbaImage::new(u32::from(rw), u32::from(rh));
        }
        let whole = region.x == 0 && region.y == 0 && (rw, rh) == (w, h);
        let mut ctx = RenderContext::new_with(
            w,
            h,
            RenderSettings {
                level: self.level,
                num_threads: 0,
            },
        );
        let mut pixmap = Pixmap::new(rw, rh);
        let settings = RasterizerSettings {
            target_init: TargetInit::Clear(to_color(background)),
            offset: (-(region.x as i32), -(region.y as i32)),
            ..RasterizerSettings::default()
        };
        {
            let mut backend = CpuBackend {
                ctx: &mut ctx,
                pixmap: &mut pixmap,
                settings,
                coverage: 0,
                max_coverage: self.max_coverage,
                view: kurbo::Rect::new(0.0, 0.0, f64::from(w), f64::from(h)),
                depth: 0,
                left_out: 0,
                resources: &mut self.resources,
                images: &mut self.images,
                patterns: &mut self.patterns,
                video_paints: &mut self.video_paints,
                render: self.renders,
            };
            let cache = &mut self.videos;
            let mut resolve = |player| match videos.frame(player) {
                Some(frame) => cache.image(player, &frame, CPU_VIDEO_PIXELS),
                None => videos.image(player),
            };
            let root = kurbo::Affine::scale(f64::from(scale));
            if whole {
                encode::encode_with_videos(list, root, (width, height), &mut backend, &mut resolve);
            } else {
                // The scene keeps its coordinates (and so its exact
                // pixels); only what shows in the region is encoded, and
                // only the region is rasterized.
                let r = kurbo::Rect::new(
                    f64::from(region.x),
                    f64::from(region.y),
                    f64::from(region.x + u32::from(rw)),
                    f64::from(region.y + u32::from(rh)),
                );
                encode::encode_region(
                    list,
                    root,
                    (width, height),
                    r,
                    kurbo::Vec2::ZERO,
                    &mut backend,
                    &mut resolve,
                );
            }
            backend.rasterize();
        }
        RgbaImage {
            width: u32::from(rw),
            height: u32::from(rh),
            data: pixmap.take_rgba8(ImageAlphaType::Alpha),
        }
    }
}

fn paint(brush: &peniko::Brush) -> vello_cpu::PaintType {
    match brush {
        peniko::Brush::Solid(c) => vello_cpu::PaintType::Solid(*c),
        peniko::Brush::Gradient(g) => vello_cpu::PaintType::Gradient(g.clone()),
        // The encoder never produces image brushes; images go through `Backend::image`.
        peniko::Brush::Image(_) => vello_cpu::PaintType::Solid(PColor::TRANSPARENT),
    }
}

/// At least the bytes of coverage Vello CPU keeps for `path` (stroked with
/// `stroke`) in a target of `view`: 16 for each 4×4 tile its outline
/// crosses. A line crosses about a tile per 4 pixels it moves along each
/// axis, and a curve moves no more than its control points; parts outside
/// `view` cost nothing.
fn path_coverage(
    path: &BezPath,
    stroke: Option<&Stroke>,
    transform: kurbo::Affine,
    view: kurbo::Rect,
) -> u64 {
    let [a, b, c, d, _, _] = transform.as_coeffs();
    let reach = stroke.map_or(0.0, |s| {
        s.width * s.miter_limit.max(2.0) * (a.abs() + b.abs()).max(c.abs() + d.abs())
    });
    let area = transform
        .transform_rect_bbox(path.bounding_box())
        .inflate(reach + 4.0, reach + 4.0)
        .intersect(view.inflate(4.0, 4.0));
    // (Also for bounds that are not finite.)
    let most = if area.is_finite() {
        area.width().max(0.0) * area.height().max(0.0)
    } else {
        view.inflate(4.0, 4.0).area()
    };
    // Every dash has an outline of its own.
    if stroke.is_some_and(|s| !s.dash_pattern.is_empty()) {
        return most as u64;
    }
    let clamp = |p: kurbo::Point| {
        let p = transform * p;
        kurbo::Point::new(p.x.clamp(view.x0, view.x1), p.y.clamp(view.y0, view.y1))
    };
    let (mut length, mut parts) = (0.0, 0.0);
    let (mut start, mut at) = (kurbo::Point::ZERO, kurbo::Point::ZERO);
    let mut to = |p: kurbo::Point, at: &mut kurbo::Point| {
        length += (p.x - at.x).abs() + (p.y - at.y).abs();
        parts += 1.0;
        *at = p;
    };
    for el in path.elements() {
        match *el {
            PathEl::MoveTo(p) => {
                // Fills close open subpaths.
                to(start, &mut at);
                start = clamp(p);
                at = start;
            }
            PathEl::LineTo(p) => to(clamp(p), &mut at),
            PathEl::QuadTo(p, q) => {
                to(clamp(p), &mut at);
                to(clamp(q), &mut at);
            }
            PathEl::CurveTo(p, q, r) => {
                to(clamp(p), &mut at);
                to(clamp(q), &mut at);
                to(clamp(r), &mut at);
            }
            PathEl::ClosePath => to(start, &mut at),
        }
    }
    to(start, &mut at);
    // Strokes have two sides, joins and caps.
    let sides = if stroke.is_some() { 2.0 } else { 1.0 };
    let estimate = sides * (length * 8.0 + parts * (64.0 + reach * 16.0));
    // (`min` of a value that is not a number is `most`.)
    estimate.min(most) as u64
}

/// Draws a scene with Vello CPU, in parts when it is too large for one
/// (see [`MAX_COVERAGE`]): what was drawn so far is rasterized and the rest
/// goes over it. That needs all layers closed, so what no longer fits
/// inside a layer is left out; and blend groups see only their own part.
struct CpuBackend<'a> {
    ctx: &'a mut RenderContext,
    pixmap: &'a mut Pixmap,
    settings: RasterizerSettings,
    /// The bytes of coverage in `ctx`, at most.
    coverage: u64,
    max_coverage: u64,
    view: kurbo::Rect,
    /// Layers open in `ctx`, and layers left out inside them.
    depth: usize,
    left_out: usize,
    resources: &'a mut Resources,
    images: &'a mut HashMap<u64, vello_cpu::Image>,
    patterns: &'a mut HashMap<(u64, bool, bool, bool), vello_cpu::Image>,
    video_paints: &'a mut HashMap<(u64, bool), (vello_cpu::Image, u64)>,
    render: u64,
}

impl CpuBackend<'_> {
    /// Rasterizes what was drawn so far.
    fn rasterize(&mut self) {
        self.ctx.flush();
        self.ctx
            .render_with(&mut *self.pixmap, self.resources, self.settings);
    }

    /// Rasterizes what was drawn so far, to go on over it.
    fn next_part(&mut self) {
        if self.coverage > 0 {
            self.rasterize();
            self.ctx.reset();
            self.settings.target_init = TargetInit::SrcOver;
            self.coverage = 0;
        }
    }

    /// Whether something with `coverage` bytes can be drawn.
    fn fits(&mut self, coverage: u64) -> bool {
        if self.left_out > 0 {
            return false;
        }
        if self.coverage.saturating_add(coverage) > self.max_coverage {
            if self.depth > 0 {
                return false;
            }
            self.next_part();
        }
        self.coverage = self.coverage.saturating_add(coverage);
        true
    }

    fn path_fits(&mut self, path: &BezPath, stroke: Option<&Stroke>, t: kurbo::Affine) -> bool {
        let coverage = path_coverage(path, stroke, t, self.view);
        self.fits(coverage)
    }

    /// Whether a layer clipped to `clip` can be pushed (it is counted as
    /// open, or as left out).
    fn layer_fits(&mut self, clip: &BezPath, transform: kurbo::Affine) -> bool {
        // (With at least half a scene left for what is in it.)
        if self.depth == 0 && self.coverage > self.max_coverage / 2 {
            self.next_part();
        }
        let fits = self.path_fits(clip, None, transform);
        if fits {
            self.depth += 1;
        } else {
            self.left_out += 1;
        }
        fits
    }
}

impl Backend for CpuBackend<'_> {
    fn fill(
        &mut self,
        path: &BezPath,
        rule: Fill,
        brush: &peniko::Brush,
        transform: kurbo::Affine,
    ) {
        if !self.path_fits(path, None, transform) {
            return;
        }
        self.ctx.set_transform(transform);
        self.ctx.set_fill_rule(rule);
        self.ctx.set_paint(paint(brush));
        self.ctx.fill_path(path);
    }

    fn stroke(
        &mut self,
        path: &BezPath,
        stroke: &Stroke,
        brush: &peniko::Brush,
        transform: kurbo::Affine,
    ) {
        if !self.path_fits(path, Some(stroke), transform) {
            return;
        }
        self.ctx.set_transform(transform);
        self.ctx.set_stroke(stroke.clone());
        self.ctx.set_paint(paint(brush));
        self.ctx.stroke_path(path);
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
        if !self.path_fits(area, None, transform) {
            return;
        }
        self.ctx.set_transform(transform);
        self.ctx.set_fill_rule(Fill::NonZero);
        self.ctx.set_paint(color);
        self.ctx
            .fill_blurred_rounded_rect_in(area, &rect, radius as f32, std_dev as f32, invert);
    }

    fn glyphs(&mut self, run: &GlyphRun, brush: &peniko::Brush, transform: kurbo::Affine) {
        let font = peniko::FontData::new(run.font.blob().clone(), run.font.index());
        // Two ems for each glyph that can show: far more than the outlines
        // of most.
        let [a, b, c, d, _, _] = transform.as_coeffs();
        let em = f64::from(run.size.abs()) * (a.abs() + b.abs()).max(c.abs() + d.abs()) * 2.0 + 8.0;
        let glyph = (em * em).min(self.view.inflate(4.0, 4.0).area());
        let near = self.view.inflate(em * 2.0, em * 2.0);
        let part = ((self.max_coverage as f64 / 4.0 / glyph) as usize).max(1);
        for glyphs in run.glyphs.chunks(part) {
            let showing = glyphs
                .iter()
                .filter(|g| near.contains(transform * kurbo::Point::new(g.x.into(), g.y.into())))
                .count();
            if !self.fits((showing as f64 * glyph) as u64) {
                return;
            }
            self.ctx.set_transform(transform);
            self.ctx.set_fill_rule(Fill::NonZero);
            self.ctx.set_paint(paint(brush));
            let glyphs = glyphs.iter().map(|g| vello_cpu::Glyph {
                id: g.id,
                x: g.x,
                y: g.y,
            });
            // Rendering errors only affect individual glyphs, which are skipped.
            let _ = self
                .ctx
                .glyph_run(self.resources, &font)
                .font_size(run.size)
                .normalized_coords(run.font.normalized_coords())
                .hint(false)
                .fill_glyphs(glyphs);
        }
    }

    fn image(&mut self, image: &Image, transform: kurbo::Affine) {
        let area = kurbo::Rect::new(
            0.0,
            0.0,
            f64::from(image.width()),
            f64::from(image.height()),
        );
        if !self.path_fits(&area.to_path(0.1), None, transform) {
            return;
        }
        let paint = self
            .images
            .entry(image.id())
            .or_insert_with(|| ImageBrush {
                image: ImageSource::from_peniko_image_data(&image.data),
                sampler: ImageSampler::default().with_quality(ImageQuality::Medium),
            })
            .clone();
        self.ctx.set_transform(transform);
        self.ctx.set_fill_rule(Fill::NonZero);
        self.ctx.set_paint(paint);
        self.ctx.fill_rect(&area);
    }

    #[allow(clippy::too_many_arguments)]
    fn image_pattern(
        &mut self,
        image: &Image,
        area: &BezPath,
        brush: kurbo::Affine,
        (rx, ry): (bool, bool),
        smoothing: ImageSmoothing,
        transform: kurbo::Affine,
    ) {
        if !self.path_fits(area, None, transform) {
            return;
        }
        let pixelated = smoothing == ImageSmoothing::Pixelated;
        let extend = |r: bool| if r { Extend::Repeat } else { Extend::Pad };
        let paint = self
            .patterns
            .entry((image.id(), pixelated, rx, ry))
            .or_insert_with(|| ImageBrush {
                image: ImageSource::from_peniko_image_data(&image.data),
                sampler: ImageSampler {
                    x_extend: extend(rx),
                    y_extend: extend(ry),
                    quality: if pixelated {
                        ImageQuality::Low
                    } else {
                        ImageQuality::Medium
                    },
                    alpha: 1.0,
                },
            })
            .clone();
        self.ctx.set_transform(transform);
        self.ctx.set_fill_rule(Fill::NonZero);
        self.ctx.set_paint(paint);
        self.ctx.set_paint_transform(brush);
        self.ctx.fill_path(area);
        self.ctx.reset_paint_transform();
    }

    fn video(
        &mut self,
        image: &Image,
        area: &BezPath,
        brush: kurbo::Affine,
        smoothing: ImageSmoothing,
        transform: kurbo::Affine,
    ) {
        if !self.path_fits(area, None, transform) {
            return;
        }
        let pixelated = smoothing == ImageSmoothing::Pixelated;
        let render = self.render;
        let entry = self
            .video_paints
            .entry((image.id(), pixelated))
            .or_insert_with(|| {
                (
                    ImageBrush {
                        image: ImageSource::from_peniko_image_data(&image.data),
                        sampler: ImageSampler {
                            x_extend: Extend::Pad,
                            y_extend: Extend::Pad,
                            quality: if pixelated {
                                ImageQuality::Low
                            } else {
                                ImageQuality::Medium
                            },
                            alpha: 1.0,
                        },
                    },
                    render,
                )
            });
        entry.1 = render;
        let paint = entry.0.clone();
        self.ctx.set_transform(transform);
        self.ctx.set_fill_rule(Fill::NonZero);
        self.ctx.set_paint(paint);
        self.ctx.set_paint_transform(brush);
        self.ctx.fill_path(area);
        self.ctx.reset_paint_transform();
    }

    fn push_mask_layer(&mut self, clip: &BezPath, transform: kurbo::Affine) {
        if !self.layer_fits(clip, transform) {
            return;
        }
        self.ctx.set_transform(transform);
        self.ctx.set_fill_rule(Fill::NonZero);
        self.ctx.push_layer(
            Some(clip),
            Some(BlendMode::new(Mix::Normal, Compose::DestIn)),
            None,
            None,
            None,
        );
    }

    fn push_layer(&mut self, clip: &BezPath, rule: Fill, opacity: f32, transform: kurbo::Affine) {
        if !self.layer_fits(clip, transform) {
            return;
        }
        self.ctx.set_transform(transform);
        self.ctx.set_fill_rule(rule);
        let opacity = (opacity < 1.0).then_some(opacity);
        self.ctx.push_layer(Some(clip), None, opacity, None, None);
    }

    fn push_blend_layer(
        &mut self,
        clip: &BezPath,
        mode: peniko::BlendMode,
        transform: kurbo::Affine,
    ) {
        if !self.layer_fits(clip, transform) {
            return;
        }
        self.ctx.set_transform(transform);
        self.ctx.set_fill_rule(Fill::NonZero);
        self.ctx
            .push_layer(Some(clip), Some(mode), None, None, None);
    }

    fn pop_layer(&mut self) {
        if self.left_out > 0 {
            self.left_out -= 1;
            return;
        }
        self.depth -= 1;
        self.ctx.pop_layer();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::Rect;
    use crate::{CornerRadii, Shape};

    /// Boxes and discs, plain and in layers.
    fn scene() -> DisplayList {
        let mut l = DisplayList::new();
        for i in 0..20 {
            let x = i as f32 * 9.0;
            let c = Color::rgb(i * 12, 90, 255 - i * 12);
            l.fill(Shape::Ellipse(Rect::new(x, 5.0, x + 60.0, 65.0)), c);
            l.push_clip(Shape::RoundedRect(
                Rect::new(x, 70.0, x + 40.0, 110.0),
                CornerRadii::uniform(8.0),
            ));
            l.fill_rect(Rect::new(x, 60.0, x + 50.0, 100.0), c);
            l.pop();
        }
        l
    }

    /// A scene too large for Vello CPU is drawn in parts, and only what
    /// does not fit within a layer is left out.
    #[test]
    fn large_scenes_are_drawn_in_parts() {
        let draw = |list: &DisplayList, max| {
            let mut cpu = CpuRenderer::deterministic();
            cpu.max_coverage = max;
            cpu.render(list, 240, 120, 1.0, Color::WHITE)
        };
        let list = scene();
        let whole = draw(&list, MAX_COVERAGE);
        let parts = draw(&list, 10_000);
        let far = whole
            .data
            .iter()
            .zip(&parts.data)
            .map(|(a, b)| a.abs_diff(*b))
            .max();
        assert!(far <= Some(1), "{far:?}");
        let mut layer = DisplayList::new();
        layer.push_opacity(0.5);
        layer.push_list(std::sync::Arc::new(scene()));
        layer.pop();
        layer.fill_rect(Rect::new(200.0, 0.0, 240.0, 20.0), Color::BLACK);
        let img = draw(&layer, 10_000);
        assert_ne!(img.pixel(10, 35), [255; 4]);
        assert_eq!(img.pixel(220, 10), [0, 0, 0, 255]);
    }

    /// The estimate is never below what Vello CPU keeps.
    #[test]
    fn coverage_is_not_underestimated() {
        use vello_common::strip_generator::{StripGenerator, StripStorage};

        let view = kurbo::Rect::new(0.0, 0.0, 300.0, 200.0);
        let level = Level::baseline();
        let mut star = BezPath::new();
        star.move_to((150.0, 0.0));
        for i in 1..90 {
            let a = f64::from(i) * 2.6;
            star.line_to((150.0 + 400.0 * a.sin(), 100.0 - 90.0 * a.cos()));
        }
        let mut wave = BezPath::new();
        wave.move_to((-50.0, 100.0));
        for i in 0..40 {
            let x = f64::from(i) * 9.0 - 40.0;
            wave.curve_to((x, -150.0), (x + 4.0, 350.0), (x + 9.0, 100.0));
        }
        let paths = [
            star,
            wave,
            kurbo::Circle::new((150.0, 100.0), 80.0).to_path(0.1),
            view.inflate(1e6, 1e6).to_path(0.1),
            kurbo::Rect::new(-1e6, 3.0, 40.5, 1e6).to_path(0.1),
        ];
        let strokes = [
            None,
            Some(Stroke::new(0.5)),
            Some(Stroke::new(30.0)),
            Some(Stroke::new(2.0).with_dashes(0.0, [2.0, 1.0])),
        ];
        for (i, path) in paths.iter().enumerate() {
            for stroke in &strokes {
                for t in [
                    kurbo::Affine::IDENTITY,
                    kurbo::Affine::rotate(0.3) * kurbo::Affine::scale(1.7),
                    kurbo::Affine::scale(0.05),
                ] {
                    let mut storage = StripStorage::default();
                    let mut g = StripGenerator::new(300, 200, level);
                    match stroke {
                        Some(s) => g.generate_stroked_path(path, s, t, None, &mut storage, None),
                        None => {
                            g.generate_filled_path(path, Fill::NonZero, t, None, &mut storage, None)
                        }
                    }
                    let (kept, most) = (
                        storage.alphas.len() as u64,
                        path_coverage(path, stroke.as_ref(), t, view),
                    );
                    assert!(kept <= most, "path {i}, {stroke:?}, {t:?}: {kept} > {most}");
                }
            }
        }
    }
}
