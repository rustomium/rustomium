//! CPU rendering with Vello CPU (headless screenshots, tests, CI).

use std::collections::HashMap;
use std::fmt;

use vello::kurbo::{self, BezPath, Stroke};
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
        {
            let mut backend = CpuBackend {
                ctx: &mut ctx,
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
        }
        ctx.flush();
        let mut pixmap = Pixmap::new(rw, rh);
        ctx.render_with(
            &mut pixmap,
            &mut self.resources,
            RasterizerSettings {
                target_init: TargetInit::Clear(to_color(background)),
                offset: (-(region.x as i32), -(region.y as i32)),
                ..RasterizerSettings::default()
            },
        );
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

struct CpuBackend<'a> {
    ctx: &'a mut RenderContext,
    resources: &'a mut Resources,
    images: &'a mut HashMap<u64, vello_cpu::Image>,
    patterns: &'a mut HashMap<(u64, bool, bool, bool), vello_cpu::Image>,
    video_paints: &'a mut HashMap<(u64, bool), (vello_cpu::Image, u64)>,
    render: u64,
}

impl Backend for CpuBackend<'_> {
    fn fill(
        &mut self,
        path: &BezPath,
        rule: Fill,
        brush: &peniko::Brush,
        transform: kurbo::Affine,
    ) {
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
        self.ctx.set_transform(transform);
        self.ctx.set_fill_rule(Fill::NonZero);
        self.ctx.set_paint(color);
        self.ctx
            .fill_blurred_rounded_rect_in(area, &rect, radius as f32, std_dev as f32, invert);
    }

    fn glyphs(&mut self, run: &GlyphRun, brush: &peniko::Brush, transform: kurbo::Affine) {
        let font = peniko::FontData::new(run.font.blob().clone(), run.font.index());
        self.ctx.set_transform(transform);
        self.ctx.set_fill_rule(Fill::NonZero);
        self.ctx.set_paint(paint(brush));
        let glyphs = run.glyphs.iter().map(|g| vello_cpu::Glyph {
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

    fn image(&mut self, image: &Image, transform: kurbo::Affine) {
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
        self.ctx.fill_rect(&kurbo::Rect::new(
            0.0,
            0.0,
            f64::from(image.width()),
            f64::from(image.height()),
        ));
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
        self.ctx.set_transform(transform);
        self.ctx.set_fill_rule(rule);
        let opacity = (opacity < 1.0).then_some(opacity);
        self.ctx.push_layer(Some(clip), None, opacity, None, None);
    }

    fn push_blend_layer(&mut self, clip: &BezPath, mix: Mix, transform: kurbo::Affine) {
        self.ctx.set_transform(transform);
        self.ctx.set_fill_rule(Fill::NonZero);
        self.ctx.push_layer(
            Some(clip),
            Some(BlendMode::new(mix, Compose::SrcOver)),
            None,
            None,
            None,
        );
    }

    fn pop_layer(&mut self) {
        self.ctx.pop_layer();
    }
}
