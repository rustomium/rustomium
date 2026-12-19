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
use crate::gpu_video::{
    Gpu, GpuVideos, SceneCache, finish_render, prepare_region_scene, prepare_scene,
};
use crate::image::Image;
use crate::video::{NoVideo, VideoFrames};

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
    /// What `scene` was encoded from (it is reused when only video frames
    /// changed).
    cache: SceneCache,
    videos: GpuVideos,
    staging: Option<(wgpu::Texture, wgpu::TextureView)>,
    blitters: Vec<(wgpu::TextureFormat, wgpu::util::TextureBlitter)>,
    /// Draws the frames too complex for Vello (see [`SceneStats::fits_gpu`]).
    cpu: Option<crate::CpuRenderer>,
    regions: RegionRaster,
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
            cache: SceneCache::default(),
            videos: GpuVideos::default(),
            staging: None,
            blitters: Vec::new(),
            cpu: None,
            regions: RegionRaster::default(),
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
        self.render_with_videos(device, queue, list, scale, background, target, &NoVideo)
    }

    /// [`TextureRenderer::render`], drawing the current frame of each
    /// [`crate::DisplayItem::Video`] from `videos`. When only frames
    /// changed since the last call, the encoded scene is reused.
    #[allow(clippy::too_many_arguments)]
    pub fn render_with_videos(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        list: &DisplayList,
        scale: f32,
        background: Color,
        target: &wgpu::Texture,
        videos: &dyn VideoFrames,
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
        let stats = prepare_scene(
            &mut self.scene,
            &mut self.cache,
            &mut self.videos,
            list,
            scale,
            (width, height),
            videos,
            &mut Gpu {
                device,
                queue,
                renderer: &mut self.renderer,
            },
        );
        let result = self.draw(
            device, queue, list, scale, background, target, videos, stats,
        );
        finish_render(&mut self.videos, &mut self.renderer);
        result
    }

    /// Draws only `region` of the frame of `list` into `target` (an
    /// `Rgba8Unorm` texture with `COPY_DST` usage), leaving the rest of
    /// it as it is: what windows do for damaged regions (tests compare it
    /// with whole frames).
    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    pub fn render_region(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        list: &DisplayList,
        scale: f32,
        background: Color,
        target: &wgpu::Texture,
        region: crate::DamageRect,
    ) -> Result<(), GfxError> {
        if *device != self.device {
            return Err(GfxError::Gpu(
                "the texture renderer was created for another device".into(),
            ));
        }
        let size = (target.width(), target.height());
        let drawn = self.regions.draw(
            &mut Gpu {
                device,
                queue,
                renderer: &mut self.renderer,
            },
            &mut self.videos,
            true,
            list,
            scale,
            background,
            size,
            &NoVideo,
            region,
            None,
            target,
        );
        finish_render(&mut self.videos, &mut self.renderer);
        match drawn? {
            true => Ok(()),
            false => Err(GfxError::Gpu("the region is too complex for Vello".into())),
        }
    }

    /// Draws `regions` of the frame of `list` into `target` with one render,
    /// as windows do (see [`render_region`](Self::render_region)).
    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    pub fn render_regions(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        list: &DisplayList,
        scale: f32,
        background: Color,
        target: &wgpu::Texture,
        regions: &[crate::DamageRect],
    ) -> Result<(), GfxError> {
        if *device != self.device {
            return Err(GfxError::Gpu(
                "the texture renderer was created for another device".into(),
            ));
        }
        let size = (target.width(), target.height());
        let drawn = self.regions.draw_all(
            &mut Gpu {
                device,
                queue,
                renderer: &mut self.renderer,
            },
            &mut self.videos,
            list,
            scale,
            background,
            size,
            &NoVideo,
            regions,
            target,
        );
        finish_render(&mut self.videos, &mut self.renderer);
        match drawn? {
            true => Ok(()),
            false => Err(GfxError::Gpu(
                "the regions are too complex for Vello".into(),
            )),
        }
    }

    /// Scenes encoded so far (the others were reused; tests).
    #[doc(hidden)]
    pub fn scenes_encoded(&self) -> u64 {
        self.cache.encodes
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        list: &DisplayList,
        scale: f32,
        background: Color,
        target: &wgpu::Texture,
        videos: &dyn VideoFrames,
        stats: SceneStats,
    ) -> Result<(), GfxError> {
        let format = target.format();
        let (width, height) = (target.width(), target.height());
        let direct = format == wgpu::TextureFormat::Rgba8Unorm
            && target
                .usage()
                .contains(wgpu::TextureUsages::STORAGE_BINDING);
        // Vello draws nothing for a scene that overflows its buffers: draw
        // such frames on the CPU and copy them in.
        let on_cpu = !stats.fits_gpu()
            && (!direct || target.usage().contains(wgpu::TextureUsages::COPY_DST));
        let cpu_image = on_cpu.then(|| {
            self.cpu
                .get_or_insert_with(crate::CpuRenderer::new)
                .render_with_videos(list, width, height, scale, background, videos)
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
            // With DXC on D3D12 (the default on Windows) compiling the
            // shaders takes ~250 ms on 4 threads, ~205 ms on 8; more threads
            // do not help (one shader dominates). Vulkan takes ~10 ms.
            num_init_threads: NonZeroUsize::new(
                std::thread::available_parallelism().map_or(1, |n| n.get().min(8)),
            ),
            pipeline_cache: None,
        },
    )
    .map_err(|e| GfxError::Gpu(e.to_string()))
}

/// Encodes `list` into `scene` (cleared first) for a `width` × `height`
/// target, `videos` giving the images of `Video` items; returns what the
/// scene costs (see [`SceneStats::fits_gpu`]).
pub(crate) fn encode_scene_with_videos(
    scene: &mut Scene,
    list: &DisplayList,
    scale: f32,
    size: (u32, u32),
    videos: &mut encode::VideoResolver<'_>,
) -> SceneStats {
    scene.reset();
    let mut backend = GpuBackend { scene };
    let mut counting = encode::Counting::new(&mut backend, size);
    encode::encode_with_videos(
        list,
        kurbo::Affine::scale(f64::from(scale)),
        size,
        &mut counting,
        videos,
    );
    counting.stats
}

/// Encodes the part `region` of a `size` frame of `list` into `scene`,
/// translated so that the region's corner is the origin (see
/// [`encode::encode_region`]); the stats are those of a target of the
/// region's size.
pub(crate) fn encode_region_scene(
    scene: &mut Scene,
    list: &DisplayList,
    scale: f32,
    size: (u32, u32),
    region: crate::DamageRect,
    videos: &mut encode::VideoResolver<'_>,
) -> SceneStats {
    scene.reset();
    let mut backend = GpuBackend { scene };
    let mut counting = encode::Counting::new(&mut backend, (region.width, region.height));
    let origin = kurbo::Vec2::new(f64::from(region.x), f64::from(region.y));
    let r = kurbo::Rect::from_origin_size(
        origin.to_point(),
        (f64::from(region.width), f64::from(region.height)),
    );
    encode::encode_region(
        list,
        kurbo::Affine::scale(f64::from(scale)),
        size,
        r,
        origin,
        &mut counting,
        videos,
    );
    counting.stats
}

/// Encodes the `regions` of the frame of `list` side by side into one
/// scene: each region (window device pixels) is placed at its cell origin
/// and clipped to its cell, so that one render draws them all (see
/// [`RegionRaster::draw_all`]). `atlas`: the size of the cells' bounds.
pub(crate) fn encode_atlas_scene(
    scene: &mut Scene,
    list: &DisplayList,
    scale: f32,
    size: (u32, u32),
    regions: &[(crate::DamageRect, (u32, u32))],
    atlas: (u32, u32),
    videos: &mut encode::VideoResolver<'_>,
) -> SceneStats {
    scene.reset();
    let mut backend = GpuBackend { scene };
    let mut counting = encode::Counting::new(&mut backend, atlas);
    for &(region, (cx, cy)) in regions {
        let cell = kurbo::Rect::new(
            f64::from(cx),
            f64::from(cy),
            f64::from(cx + region.width),
            f64::from(cy + region.height),
        );
        // (Items crossing the region's edges would spill into the cells
        // next to it.)
        counting.push_layer(
            &kurbo::Shape::to_path(&cell, 0.1),
            Fill::NonZero,
            1.0,
            kurbo::Affine::IDENTITY,
        );
        let r = kurbo::Rect::new(
            f64::from(region.x),
            f64::from(region.y),
            f64::from(region.x + region.width),
            f64::from(region.y + region.height),
        );
        let origin = kurbo::Vec2::new(
            f64::from(region.x) - f64::from(cx),
            f64::from(region.y) - f64::from(cy),
        );
        encode::encode_region(
            list,
            kurbo::Affine::scale(f64::from(scale)),
            size,
            r,
            origin,
            &mut counting,
            videos,
        );
        counting.pop_layer();
    }
    counting.stats
}

/// Cell origins (one per region) and the size of their bounds.
pub(crate) type Packing = (Vec<(u32, u32)>, (u32, u32));

/// Places `regions` in cells of a texture at most `limit` large (shelves
/// of decreasing height): each cell's origin and the size of their
/// bounds, or `None` if they do not fit.
pub(crate) fn pack_regions(
    regions: &[crate::DamageRect],
    limit: (u32, u32),
) -> Option<Packing> {
    let mut order: Vec<usize> = (0..regions.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(regions[i].height));
    let mut cells = vec![(0, 0); regions.len()];
    let (mut x, mut y, mut shelf, mut width) = (0u32, 0u32, 0u32, 0u32);
    for i in order {
        let r = regions[i];
        if r.width > limit.0 {
            return None;
        }
        if x + r.width > limit.0 {
            y += shelf;
            (x, shelf) = (0, 0);
        }
        cells[i] = (x, y);
        x += r.width;
        width = width.max(x);
        shelf = shelf.max(r.height);
    }
    let height = y + shelf;
    (height <= limit.1).then_some((cells, (width, height)))
}

/// Draws damaged regions of frames into a texture that keeps the rest:
/// each region's scene (see [`encode_region_scene`]) is rasterized into a
/// scratch texture and copied into place.
#[derive(Default)]
pub(crate) struct RegionRaster {
    scene: Scene,
    /// Grows to the largest region drawn.
    scratch: Option<(wgpu::Texture, wgpu::TextureView)>,
}

impl RegionRaster {
    /// Draws `region` of the frame of `list` into `target` (which needs
    /// `COPY_DST`), tinted with `tint` if given. `first`: the first
    /// region of a render (call [`crate::gpu_video::finish_render`] after
    /// the last). `false` if the region is too complex for Vello (nothing
    /// was drawn).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw(
        &mut self,
        gpu: &mut Gpu<'_>,
        videos: &mut GpuVideos,
        first: bool,
        list: &DisplayList,
        scale: f32,
        background: Color,
        size: (u32, u32),
        frames: &dyn VideoFrames,
        region: crate::DamageRect,
        tint: Option<Color>,
        target: &wgpu::Texture,
    ) -> Result<bool, GfxError> {
        if region.width == 0 || region.height == 0 {
            return Ok(true);
        }
        let encode_span =
            rustomium_base::trace::span(rustomium_base::trace::Category::Gpu, "Encode region");
        let stats = prepare_region_scene(
            &mut self.scene,
            videos,
            first,
            list,
            scale,
            size,
            region,
            frames,
            gpu,
        );
        drop(encode_span);
        if !stats.fits_gpu() {
            return Ok(false);
        }
        let _render_span =
            rustomium_base::trace::span(rustomium_base::trace::Category::Gpu, "Render region");
        if let Some(tint) = tint {
            self.scene.fill(
                Fill::NonZero,
                kurbo::Affine::IDENTITY,
                to_color(tint),
                None,
                &kurbo::Rect::new(0.0, 0.0, f64::from(region.width), f64::from(region.height)),
            );
        }
        let view = self.scratch_for(gpu.device, region, (target.width(), target.height()));
        gpu.renderer
            .render_to_texture(
                gpu.device,
                gpu.queue,
                &self.scene,
                &view,
                &RenderParams {
                    base_color: to_color(background),
                    width: region.width,
                    height: region.height,
                    antialiasing_method: AaConfig::Area,
                },
            )
            .map_err(|e| GfxError::Gpu(e.to_string()))?;
        let Some((scratch, _)) = &self.scratch else {
            return Ok(true);
        };
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("rustomium damage copy"),
            });
        encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo {
                texture: scratch,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyTextureInfo {
                texture: target,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: region.x,
                    y: region.y,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::Extent3d {
                width: region.width,
                height: region.height,
                depth_or_array_layers: 1,
            },
        );
        gpu.queue.submit([encoder.finish()]);
        Ok(true)
    }

    /// Draws all `regions` of the frame of `list` into `target` with one
    /// render (Vello's cost per render, all its stages and a submit, is
    /// paid once a frame instead of once a region): the regions are
    /// encoded side by side into the scratch texture
    /// ([`encode_atlas_scene`]), then copied into place. One render per
    /// region ([`draw`](Self::draw)) when they do not fit a texture as
    /// large as `target`. `false` if the frame is too complex for Vello
    /// (nothing was drawn); call [`crate::gpu_video::finish_render`] after.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_all(
        &mut self,
        gpu: &mut Gpu<'_>,
        videos: &mut GpuVideos,
        list: &DisplayList,
        scale: f32,
        background: Color,
        size: (u32, u32),
        frames: &dyn VideoFrames,
        regions: &[crate::DamageRect],
        target: &wgpu::Texture,
    ) -> Result<bool, GfxError> {
        let regions: Vec<crate::DamageRect> = regions
            .iter()
            .copied()
            .filter(|r| r.width > 0 && r.height > 0)
            .collect();
        let packed = match regions.len() {
            0 => return Ok(true),
            1 => None,
            _ => pack_regions(&regions, (target.width(), target.height())),
        };
        let Some((cells, atlas)) = packed else {
            for (i, &r) in regions.iter().enumerate() {
                let drawn = self.draw(
                    gpu,
                    videos,
                    i == 0,
                    list,
                    scale,
                    background,
                    size,
                    frames,
                    r,
                    None,
                    target,
                )?;
                if !drawn {
                    return Ok(false);
                }
            }
            return Ok(true);
        };
        let encode_span =
            rustomium_base::trace::span(rustomium_base::trace::Category::Gpu, "Encode regions");
        let placed: Vec<_> = regions.iter().copied().zip(cells.iter().copied()).collect();
        let stats = crate::gpu_video::prepare_atlas_scene(
            &mut self.scene,
            videos,
            list,
            scale,
            size,
            &placed,
            atlas,
            frames,
            gpu,
        );
        drop(encode_span);
        if !stats.fits_gpu() {
            return Ok(false);
        }
        let _render_span =
            rustomium_base::trace::span(rustomium_base::trace::Category::Gpu, "Render regions");
        let atlas_rect = crate::DamageRect::new(0, 0, atlas.0, atlas.1);
        let view = self.scratch_for(gpu.device, atlas_rect, (target.width(), target.height()));
        gpu.renderer
            .render_to_texture(
                gpu.device,
                gpu.queue,
                &self.scene,
                &view,
                &RenderParams {
                    base_color: to_color(background),
                    width: atlas.0,
                    height: atlas.1,
                    antialiasing_method: AaConfig::Area,
                },
            )
            .map_err(|e| GfxError::Gpu(e.to_string()))?;
        let Some((scratch, _)) = &self.scratch else {
            return Ok(true);
        };
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("rustomium damage copy"),
            });
        for (region, (cx, cy)) in placed {
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: scratch,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x: cx, y: cy, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyTextureInfo {
                    texture: target,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: region.x,
                        y: region.y,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: region.width,
                    height: region.height,
                    depth_or_array_layers: 1,
                },
            );
        }
        gpu.queue.submit([encoder.finish()]);
        Ok(true)
    }

    /// A view of the scratch texture, at least as large as `region` (and
    /// at most as large as a `limit` target, rounded up).
    fn scratch_for(
        &mut self,
        device: &wgpu::Device,
        region: crate::DamageRect,
        limit: (u32, u32),
    ) -> wgpu::TextureView {
        if let Some((t, v)) = &self.scratch
            && t.width() >= region.width
            && t.height() >= region.height
        {
            return v.clone();
        }
        let (w, h) = self
            .scratch
            .as_ref()
            .map_or((0, 0), |(t, _)| (t.width(), t.height()));
        let grow = |v: u32, have: u32, max: u32| {
            v.max(have)
                .next_multiple_of(256)
                .min(max.next_multiple_of(256))
                .max(v)
        };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("rustomium damage scratch"),
            size: wgpu::Extent3d {
                width: grow(region.width, w, limit.0),
                height: grow(region.height, h, limit.1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC,
            format: wgpu::TextureFormat::Rgba8Unorm,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.scratch = Some((texture, view.clone()));
        view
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

    fn video(
        &mut self,
        image: &Image,
        area: &BezPath,
        brush: kurbo::Affine,
        smoothing: ImageSmoothing,
        transform: kurbo::Affine,
    ) {
        self.image_pattern(image, area, brush, (false, false), smoothing, transform);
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

    fn push_blend_layer(
        &mut self,
        clip: &BezPath,
        mode: peniko::BlendMode,
        transform: kurbo::Affine,
    ) {
        self.scene
            .push_layer(Fill::NonZero, mode, 1.0, transform, clip);
    }

    fn pop_layer(&mut self) {
        self.scene.pop_layer();
    }
}

#[cfg(test)]
mod pack_tests {
    use super::pack_regions;
    use crate::DamageRect;

    #[test]
    fn regions_are_packed_without_overlap() {
        let regions = [
            DamageRect::new(0, 0, 64, 32),
            DamageRect::new(500, 300, 640, 128),
            DamageRect::new(10, 900, 32, 32),
            DamageRect::new(1800, 40, 96, 400),
        ];
        let (cells, (w, h)) = pack_regions(&regions, (1024, 1024)).unwrap();
        let boxes: Vec<_> = regions
            .iter()
            .zip(&cells)
            .map(|(r, &(x, y))| (x, y, x + r.width, y + r.height))
            .collect();
        for (i, a) in boxes.iter().enumerate() {
            assert!(a.2 <= w && a.3 <= h && w <= 1024 && h <= 1024);
            for b in &boxes[i + 1..] {
                assert!(
                    a.2 <= b.0 || b.2 <= a.0 || a.3 <= b.1 || b.3 <= a.1,
                    "{a:?} {b:?}"
                );
            }
        }
        // Too large for the texture: drawn one by one.
        assert!(pack_regions(&[DamageRect::new(0, 0, 2000, 10)], (1024, 1024)).is_none());
        assert!(pack_regions(&[DamageRect::new(0, 0, 800, 800); 2], (1024, 1024)).is_none());
    }
}
