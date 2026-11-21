//! GPU rendering with Vello on `wgpu`, presenting to window surfaces.

use std::fmt;
use std::num::NonZeroUsize;

use vello::kurbo::{self, BezPath, Stroke};
use vello::peniko::{
    self, BlendMode, Color as PColor, Compose, Extend, Fill, ImageBrush, ImageQuality,
    ImageSampler, Mix,
};
use vello::util::{RenderContext, RenderSurface};
use vello::{AaConfig, AaSupport, RenderParams, Renderer, RendererOptions, Scene};

use crate::GfxError;
use crate::display_list::{DisplayList, GlyphRun, ImageSmoothing};
use crate::encode::{self, Backend, to_color};
use crate::geom::Color;
use crate::image::Image;

/// A window surface created by [`GpuRenderer::create_surface`].
pub struct WindowSurface {
    inner: RenderSurface<'static>,
}

impl fmt::Debug for WindowSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowSurface")
            .field("width", &self.inner.config.width)
            .field("height", &self.inner.config.height)
            .field("format", &self.inner.format)
            .finish()
    }
}

impl WindowSurface {
    /// Current size in device pixels.
    pub fn size(&self) -> (u32, u32) {
        (self.inner.config.width, self.inner.config.height)
    }
}

/// Owns the `wgpu` instance/devices and one Vello renderer per device.
pub struct GpuRenderer {
    context: RenderContext,
    renderers: Vec<Option<Renderer>>,
    scene: Scene,
}

impl fmt::Debug for GpuRenderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GpuRenderer")
            .field("devices", &self.context.devices.len())
            .finish_non_exhaustive()
    }
}

impl Default for GpuRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl GpuRenderer {
    /// Creates the `wgpu` instance. Devices are created lazily per surface.
    pub fn new() -> Self {
        Self {
            context: RenderContext::new(),
            renderers: Vec::new(),
            scene: Scene::new(),
        }
    }

    /// Creates a surface for a window (anything implementing the raw window
    /// handle traits, e.g. `Arc<winit::window::Window>`), picking a compatible
    /// adapter. Blocks until the device is ready.
    pub fn create_surface(
        &mut self,
        window: impl Into<wgpu::SurfaceTarget<'static>>,
        width: u32,
        height: u32,
    ) -> Result<WindowSurface, GfxError> {
        let surface = pollster::block_on(self.context.create_surface(
            window,
            width.max(1),
            height.max(1),
            wgpu::PresentMode::AutoVsync,
        ))
        .map_err(|e| GfxError::Gpu(e.to_string()))?;
        let id = surface.dev_id;
        if self.renderers.len() <= id {
            self.renderers.resize_with(id + 1, || None);
        }
        if self.renderers[id].is_none() {
            let device = &self.context.devices[id].device;
            let renderer = Renderer::new(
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
            .map_err(|e| GfxError::Gpu(e.to_string()))?;
            self.renderers[id] = Some(renderer);
        }
        Ok(WindowSurface { inner: surface })
    }

    /// Human-readable description of the adapter used by `surface`.
    pub fn adapter_info(&self, surface: &WindowSurface) -> String {
        let info = self.context.devices[surface.inner.dev_id]
            .adapter()
            .get_info();
        format!("{} ({:?})", info.name, info.backend)
    }

    /// Resizes the surface (device pixels). Zero sizes are ignored.
    pub fn resize_surface(&mut self, surface: &mut WindowSurface, width: u32, height: u32) {
        if width == 0 || height == 0 || surface.size() == (width, height) {
            return;
        }
        self.context
            .resize_surface(&mut surface.inner, width, height);
    }

    /// Renders `list` to the surface and presents it.
    pub fn render(
        &mut self,
        surface: &mut WindowSurface,
        list: &DisplayList,
        scale: f32,
        background: Color,
    ) -> Result<(), GfxError> {
        let (width, height) = surface.size();
        self.scene.reset();
        {
            let mut backend = GpuBackend {
                scene: &mut self.scene,
            };
            encode::encode(
                list,
                kurbo::Affine::scale(f64::from(scale)),
                (width, height),
                &mut backend,
            );
        }
        let surface_texture = match surface.inner.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t)
            | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(());
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.context.configure_surface(&surface.inner);
                return Ok(());
            }
            other => return Err(GfxError::Gpu(format!("surface error: {other:?}"))),
        };
        let handle = &self.context.devices[surface.inner.dev_id];
        let renderer = self.renderers[surface.inner.dev_id]
            .as_mut()
            .ok_or_else(|| GfxError::Gpu("renderer not initialized".into()))?;
        renderer
            .render_to_texture(
                &handle.device,
                &handle.queue,
                &self.scene,
                &surface.inner.target_view,
                &RenderParams {
                    base_color: to_color(background),
                    width,
                    height,
                    antialiasing_method: AaConfig::Area,
                },
            )
            .map_err(|e| GfxError::Gpu(e.to_string()))?;
        let mut encoder = handle
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("rustomium present"),
            });
        let view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        surface.inner.blitter.copy(
            &handle.device,
            &mut encoder,
            &surface.inner.target_view,
            &view,
        );
        handle.queue.submit([encoder.finish()]);
        handle.queue.present(surface_texture);
        Ok(())
    }
}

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
        let renderer = Renderer::new(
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
        .map_err(|e| GfxError::Gpu(e.to_string()))?;
        Ok(TextureRenderer {
            device: device.clone(),
            renderer,
            scene: Scene::new(),
            staging: None,
            blitters: Vec::new(),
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
        self.scene.reset();
        {
            let mut backend = GpuBackend {
                scene: &mut self.scene,
            };
            encode::encode(
                list,
                kurbo::Affine::scale(f64::from(scale)),
                (width, height),
                &mut backend,
            );
        }
        let params = RenderParams {
            base_color: to_color(background),
            width,
            height,
            antialiasing_method: AaConfig::Area,
        };
        let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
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
                usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            self.staging = Some((texture, view));
        }
        let Some((_, staging)) = self.staging.as_ref() else {
            return Err(GfxError::Gpu("no staging texture".into()));
        };
        self.renderer
            .render_to_texture(device, queue, &self.scene, staging, &params)
            .map_err(|e| GfxError::Gpu(e.to_string()))?;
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
