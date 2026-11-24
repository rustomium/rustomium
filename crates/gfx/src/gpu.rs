//! GPU rendering with Vello on `wgpu`: the scene encoder backend and
//! [`TextureRenderer`] (window presentation is in `window.rs`).

use std::fmt;
use std::num::NonZeroUsize;

use vello::kurbo::{self, BezPath, Stroke};
use vello::peniko::{
    self, BlendMode, Color as PColor, Compose, Extend, Fill, ImageBrush, ImageQuality,
    ImageSampler, Mix,
};
use vello::{AaConfig, AaSupport, RenderParams, Renderer, RendererOptions, Scene};

use crate::GfxError;
use crate::display_list::{DisplayList, GlyphRun, ImageSmoothing};
use crate::encode::{self, Backend, SceneStats, to_color};
use crate::geom::Color;
use crate::image::Image;

/// Renders display lists into textures of a `wgpu` device owned by the
/// embedder (e.g. a game engine or a UI toolkit that composes the page
/// itself).
///
/// The renderer is bound to the device it was created with. Targets in the
/// `Rgba8Unorm` format with `STORAGE_BINDING` usage are written directly by
/// Vello's compute pipeline; any other non-sRGB colour format with
/// `RENDER_ATTACHMENT` usage (e.g. a `Bgra8Unorm` surface texture) is
/// rendered through an intermediate texture and copied with a blit.
/// sRGB formats are refused: Vello produces sRGB-encoded values, which an
/// sRGB target would encode a second time.
pub struct TextureRenderer {
    device: wgpu::Device,
    renderer: Renderer,
    scene: Scene,
    staging: Option<(wgpu::Texture, wgpu::TextureView)>,
    blitters: Vec<(wgpu::TextureFormat, wgpu::util::TextureBlitter)>,
    /// Draws the frames too complex for Vello (see [`SceneStats::fits_gpu`]).
    cpu: Option<crate::CpuRenderer>,
}

impl fmt::Debug for TextureRenderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextureRenderer").finish_non_exhaustive()
    }
}

impl TextureRenderer {
    /// Creates the Vello pipelines on `device` (compiles shaders; takes a
    /// moment).
    pub fn new(device: &wgpu::Device) -> Result<TextureRenderer, GfxError> {
        let renderer = new_vello_renderer(device)?;
        Ok(TextureRenderer {
            device: device.clone(),
            renderer,
            scene: Scene::new(),
            staging: None,
            blitters: Vec::new(),
            cpu: None,
        })
    }

    /// The device this renderer was created for.
    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    /// Renders `list` (logical coordinates, multiplied by `scale`) into the
    /// whole of `target`, cleared to `background` first. `device` must be
    /// the renderer's device (see the type documentation for the formats).
    pub fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        list: &DisplayList,
        scale: f32,
        background: Color,
        target: &wgpu::Texture,
    ) -> Result<(), GfxError> {
        if *device != self.device {
            return Err(GfxError::Gpu(
                "the texture renderer was created for another device".into(),
            ));
        }
        let format = target.format();
        if format.is_srgb() {
            return Err(GfxError::Gpu(format!(
                "sRGB target format {format:?} is not supported (use a non-sRGB format such as Bgra8Unorm)"
            )));
        }
        let (width, height) = (target.width(), target.height());
        if width == 0 || height == 0 {
            return Ok(());
        }
        let direct = format == wgpu::TextureFormat::Rgba8Unorm
            && target
                .usage()
                .contains(wgpu::TextureUsages::STORAGE_BINDING);
        if !direct
            && !target
                .usage()
                .contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
        {
            return Err(GfxError::Gpu(
                "the target needs STORAGE_BINDING (Rgba8Unorm) or RENDER_ATTACHMENT usage".into(),
            ));
        }
        let stats = encode_scene(&mut self.scene, list, scale, (width, height));
        // Vello draws nothing for a scene that overflows its buffers: draw
        // such frames on the CPU and copy them in.
        let on_cpu = !stats.fits_gpu()
            && (!direct || target.usage().contains(wgpu::TextureUsages::COPY_DST));
        let cpu_image = on_cpu.then(|| {
            self.cpu
                .get_or_insert_with(crate::CpuRenderer::new)
                .render(list, width, height, scale, background)
        });
        let params = RenderParams {
            base_color: to_color(background),
            width,
            height,
            antialiasing_method: AaConfig::Area,
        };
        let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
        if direct && let Some(image) = &cpu_image {
            write_rgba(queue, target, image);
            return Ok(());
        }
        if direct {
            return self
                .renderer
                .render_to_texture(device, queue, &self.scene, &target_view, &params)
                .map_err(|e| GfxError::Gpu(e.to_string()));
        }
        let stale = self
            .staging
            .as_ref()
            .is_none_or(|(t, _)| t.width() != width || t.height() != height);
        if stale {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("rustomium staging"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::STORAGE_BINDING
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            self.staging = Some((texture, view));
        }
        let Some((staging_texture, staging)) = self.staging.as_ref() else {
            return Err(GfxError::Gpu("no staging texture".into()));
        };
        match &cpu_image {
            Some(image) => write_rgba(queue, staging_texture, image),
            None => self
                .renderer
                .render_to_texture(device, queue, &self.scene, staging, &params)
                .map_err(|e| GfxError::Gpu(e.to_string()))?,
        }
        if !self.blitters.iter().any(|(f, _)| *f == format) {
            self.blitters
                .push((format, wgpu::util::TextureBlitter::new(device, format)));
        }
        let Some((_, blitter)) = self.blitters.iter().find(|(f, _)| *f == format) else {
            return Err(GfxError::Gpu("no blitter".into()));
        };
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("rustomium texture blit"),
        });
        blitter.copy(device, &mut encoder, staging, &target_view);
        queue.submit([encoder.finish()]);
        Ok(())
    }
}

/// Copies `image` into the top-left corner of `texture` (RGBA8, `COPY_DST`).
pub(crate) fn write_rgba(queue: &wgpu::Queue, texture: &wgpu::Texture, image: &crate::RgbaImage) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &image.data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(image.width * 4),
            rows_per_image: Some(image.height),
        },
        wgpu::Extent3d {
            width: image.width,
            height: image.height,
            depth_or_array_layers: 1,
        },
    );
}

/// Creates Vello's GPU pipelines on `device` (compiles the shaders).
pub(crate) fn new_vello_renderer(device: &wgpu::Device) -> Result<Renderer, GfxError> {
    Renderer::new(
        device,
        RendererOptions {
            use_cpu: false,
            antialiasing_support: AaSupport::area_only(),
            num_init_threads: NonZeroUsize::new(
                std::thread::available_parallelism().map_or(1, |n| n.get().min(4)),
            ),
            pipeline_cache: None,
        },
    )
    .map_err(|e| GfxError::Gpu(e.to_string()))
}

/// Encodes `list` into `scene` (cleared first) for a `width` × `height`
/// target; returns what the scene costs (see [`SceneStats::fits_gpu`]).
pub(crate) fn encode_scene(
    scene: &mut Scene,
    list: &DisplayList,
    scale: f32,
    size: (u32, u32),
) -> SceneStats {
    scene.reset();
    let mut backend = GpuBackend { scene };
    let mut counting = encode::Counting::new(&mut backend, size);
    encode::encode(
        list,
        kurbo::Affine::scale(f64::from(scale)),
        size,
        &mut counting,
    );
    counting.stats
}

struct GpuBackend<'a> {
    scene: &'a mut Scene,
}

impl Backend for GpuBackend<'_> {
    fn fill(
        &mut self,
        path: &BezPath,
        rule: Fill,
        brush: &peniko::Brush,
        transform: kurbo::Affine,
    ) {
        self.scene.fill(rule, transform, brush, None, path);
    }

    fn stroke(
        &mut self,
        path: &BezPath,
        stroke: &Stroke,
        brush: &peniko::Brush,
        transform: kurbo::Affine,
    ) {
        self.scene.stroke(stroke, transform, brush, None, path);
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
        self.scene
            .draw_blurred_rounded_rect_in(area, transform, rect, color, radius, std_dev, invert);
    }

    fn glyphs(&mut self, run: &GlyphRun, brush: &peniko::Brush, transform: kurbo::Affine) {
        let font = peniko::FontData::new(run.font.blob().clone(), run.font.index());
        self.scene
            .draw_glyphs(&font)
            .font_size(run.size)
            .transform(transform)
            .normalized_coords(run.font.normalized_coords())
            .hint(false)
            .brush(brush)
            .draw(
                Fill::NonZero,
                run.glyphs.iter().map(|g| vello::Glyph {
                    id: g.id,
                    x: g.x,
                    y: g.y,
                }),
            );
    }

    fn image(&mut self, image: &Image, transform: kurbo::Affine) {
        self.scene
            .draw_image(&ImageBrush::new(image.data.clone()), transform);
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
        let extend = |r: bool| if r { Extend::Repeat } else { Extend::Pad };
        let sampler = ImageSampler {
            x_extend: extend(rx),
            y_extend: extend(ry),
            quality: if smoothing == ImageSmoothing::Pixelated {
                ImageQuality::Low
            } else {
                ImageQuality::Medium
            },
            alpha: 1.0,
        };
        let image_brush = ImageBrush {
            image: image.data.clone(),
            sampler,
        };
        self.scene
            .fill(Fill::NonZero, transform, &image_brush, Some(brush), area);
    }

    fn push_mask_layer(&mut self, clip: &BezPath, transform: kurbo::Affine) {
        self.scene.push_layer(
            Fill::NonZero,
            BlendMode::new(Mix::Normal, Compose::DestIn),
            1.0,
            transform,
            clip,
        );
    }

    fn push_layer(&mut self, clip: &BezPath, rule: Fill, opacity: f32, transform: kurbo::Affine) {
        self.scene
            .push_layer(rule, BlendMode::default(), opacity, transform, clip);
    }

    fn pop_layer(&mut self) {
        self.scene.pop_layer();
    }
}
