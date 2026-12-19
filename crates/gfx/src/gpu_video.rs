//! Video frames on the GPU path (docs/design-media.md §5.3, §15.1).
//!
//! Per player, the frame's YUV planes are uploaded into integer plane
//! textures and a render pass converts them into an `Rgba8Unorm` texture of
//! exactly the frame's size. The scene draws a *placeholder* image of that
//! size (an empty blob); `Renderer::override_image` makes Vello copy the
//! texture into the placeholder's atlas slot instead of reading its pixels,
//! and `mark_override_image_dirty` makes it copy again after a new frame.
//!
//! Vello panics if it draws a placeholder without its override, so:
//! every scene is checked right before it is rendered ([`prepare_scene`]):
//! each placeholder it draws must still be registered (re-encoding the
//! scene otherwise); overrides are only removed for players no render has
//! drawn for a while; a size or format change makes a new placeholder.
//!
//! Vello's image atlas (at most 8192², shared with page images) cannot
//! hold any number of frames, and drops what does not fit. Frames beyond
//! [`ATLAS_VIDEO_PIXELS`] per scene (or larger than the device allows) are
//! converted on the CPU, shrunk, and drawn as normal images instead.
//!
//! When neither the display list nor the drawn placeholders changed, the
//! encoded scene is reused: a new frame then costs an upload, the YUV
//! pass, an atlas copy and the Vello render, and no encoding.

use std::collections::HashMap;

use vello::{Renderer, Scene};

use crate::display_list::DisplayList;
use crate::encode::SceneStats;
use crate::image::Image;
use crate::video::{CpuVideos, VideoFrame, VideoFrames, YuvFormat, placeholder};

/// Most video pixels one scene sends through Vello's image atlas (half of
/// its largest size; four 4K frames). Further frames are shrunk on the CPU.
pub(crate) const ATLAS_VIDEO_PIXELS: u64 = 8192 * 8192 / 2;
/// The size frames that do not fit are shrunk to, at most (1080p) and at
/// least.
const DEGRADED_MAX_PIXELS: u64 = 1920 * 1080;
const DEGRADED_MIN_PIXELS: u64 = 320 * 180;
/// Renders after which an unused player's textures and override go.
const UNUSED_RENDERS: u64 = 120;

/// What the GPU video code needs of a device.
pub(crate) struct Gpu<'a> {
    pub(crate) device: &'a wgpu::Device,
    pub(crate) queue: &'a wgpu::Queue,
    pub(crate) renderer: &'a mut Renderer,
}

/// How a scene draws a player.
#[derive(Clone)]
enum Resolved {
    /// No frame: nothing.
    Nothing,
    /// The placeholder of the player's override texture.
    Override(Image),
    /// A frame converted on the CPU (it is part of the encoded scene).
    Baked(Image),
}

impl Resolved {
    fn image(&self) -> Option<Image> {
        match self {
            Resolved::Nothing => None,
            Resolved::Override(i) | Resolved::Baked(i) => Some(i.clone()),
        }
    }
}

/// The YUV → RGBA pipeline.
struct Pipeline {
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
}

const SHADER: &str = r"
struct Params {
    m0: vec4<f32>,
    m1: vec4<f32>,
    m2: vec4<f32>,
    offset: vec4<f32>,
    // shift, mask, interleaved
    unpack: vec4<u32>,
    // 1 / largest sample
    norm: vec4<f32>,
}

@group(0) @binding(0) var y_plane: texture_2d<u32>;
@group(0) @binding(1) var u_plane: texture_2d<u32>;
@group(0) @binding(2) var v_plane: texture_2d<u32>;
@group(0) @binding(3) var<uniform> p: Params;

@vertex
fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    return vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
}

fn sample(v: u32) -> f32 {
    return f32((v >> p.unpack.x) & p.unpack.y) * p.norm.x;
}

@fragment
fn fs(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let xy = vec2<i32>(pos.xy);
    let c = xy / 2;
    let y = sample(textureLoad(y_plane, xy, 0).x);
    var u: f32;
    var v: f32;
    if p.unpack.z == 1u {
        let uv = textureLoad(u_plane, c, 0);
        u = sample(uv.x);
        v = sample(uv.y);
    } else {
        u = sample(textureLoad(u_plane, c, 0).x);
        v = sample(textureLoad(v_plane, c, 0).x);
    }
    let yuv = vec3<f32>(y, u, v) - p.offset.xyz;
    let rgb = vec3<f32>(dot(p.m0.xyz, yuv), dot(p.m1.xyz, yuv), dot(p.m2.xyz, yuv));
    return vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
";

/// Bytes of the shader's `Params`.
const PARAMS_SIZE: u64 = 96;

impl Pipeline {
    fn new(device: &wgpu::Device) -> Pipeline {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("rustomium yuv"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let plane = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Uint,
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rustomium yuv"),
            entries: &[
                plane(0),
                plane(1),
                plane(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(PARAMS_SIZE),
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("rustomium yuv"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("rustomium yuv"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        Pipeline { layout, pipeline }
    }
}

/// One player's textures.
struct GpuPlayer {
    placeholder: Image,
    format: YuvFormat,
    rgba: wgpu::Texture,
    rgba_view: wgpu::TextureView,
    planes: Vec<wgpu::Texture>,
    params: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    /// The frame in `rgba`.
    frame: Option<u64>,
    /// The override is registered with the renderer.
    registered: bool,
    last_used: u64,
}

fn texture(
    device: &wgpu::Device,
    (width, height): (u32, u32),
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("rustomium video"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage,
        view_formats: &[],
    })
}

impl GpuPlayer {
    fn new(device: &wgpu::Device, pipeline: &Pipeline, frame: &VideoFrame) -> GpuPlayer {
        use wgpu::TextureFormat as F;
        let (w, h) = (frame.width(), frame.height());
        let format = frame.format();
        let planes: Vec<wgpu::Texture> = (0..format.planes())
            .map(|p| {
                let tf = match (format.is_wide(), p > 0 && format.is_interleaved()) {
                    (false, false) => F::R8Uint,
                    (false, true) => F::Rg8Uint,
                    (true, false) => F::R16Uint,
                    (true, true) => F::Rg16Uint,
                };
                texture(
                    device,
                    format.plane_texels(p, w, h),
                    tf,
                    wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                )
            })
            .collect();
        let rgba = texture(
            device,
            (w, h),
            F::Rgba8Unorm,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        );
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rustomium yuv"),
            size: PARAMS_SIZE,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let views: Vec<wgpu::TextureView> = planes
            .iter()
            .map(|t| t.create_view(&wgpu::TextureViewDescriptor::default()))
            .collect();
        // NV12/P010: the UV plane stands in for the (unused) V plane.
        let v = views.get(2).unwrap_or(&views[1]);
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("rustomium yuv"),
            layout: &pipeline.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&views[0]),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&views[1]),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(v),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: params.as_entire_binding(),
                },
            ],
        });
        GpuPlayer {
            placeholder: placeholder(w, h),
            format,
            rgba_view: rgba.create_view(&wgpu::TextureViewDescriptor::default()),
            rgba,
            planes,
            params,
            bind_group,
            frame: None,
            registered: false,
            last_used: 0,
        }
    }

    fn fits(&self, frame: &VideoFrame) -> bool {
        self.format == frame.format()
            && self.rgba.width() == frame.width()
            && self.rgba.height() == frame.height()
    }

    /// Uploads `frame`'s planes and converts them into `rgba`.
    fn convert(&self, gpu: &Gpu<'_>, pipeline: &Pipeline, frame: &VideoFrame) {
        let format = frame.format();
        for (p, texture) in self.planes.iter().enumerate() {
            let plane = frame.plane(p);
            let (texels, rows) = format.plane_texels(p, frame.width(), frame.height());
            gpu.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &frame.data()[plane.offset..],
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(plane.stride as u32),
                    rows_per_image: Some(rows),
                },
                wgpu::Extent3d {
                    width: texels,
                    height: rows,
                    depth_or_array_layers: 1,
                },
            );
        }
        gpu.queue.write_buffer(&self.params, 0, &params(frame));
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("rustomium yuv"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("rustomium yuv"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.rgba_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&pipeline.pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        gpu.queue.submit([encoder.finish()]);
    }
}

/// The shader's `Params` for `frame`.
fn params(frame: &VideoFrame) -> [u8; PARAMS_SIZE as usize] {
    let c = frame.color();
    let format = frame.format();
    let (shift, mask) = format.unpack();
    let mut out = [0u8; PARAMS_SIZE as usize];
    let mut put = |at: usize, bytes: [u8; 4]| out[at..at + 4].copy_from_slice(&bytes);
    for (row, m) in c.matrix.iter().enumerate() {
        for (k, v) in m.iter().enumerate() {
            put(row * 16 + k * 4, v.to_le_bytes());
        }
    }
    for (k, v) in c.offset.iter().enumerate() {
        put(48 + k * 4, v.to_le_bytes());
    }
    put(64, shift.to_le_bytes());
    put(68, mask.to_le_bytes());
    put(72, u32::from(format.is_interleaved()).to_le_bytes());
    put(80, (1.0 / format.max_sample() as f32).to_le_bytes());
    out
}

/// The video frames of one Vello renderer (see the module documentation).
#[derive(Default)]
pub(crate) struct GpuVideos {
    pipeline: Option<Pipeline>,
    players: HashMap<u64, GpuPlayer>,
    /// Frames converted on the CPU (those that do not fit the atlas).
    cpu: CpuVideos,
    /// How the scene being prepared draws each player it met.
    scene: HashMap<u64, Resolved>,
    /// Atlas pixels the scene's frames take.
    budget: u64,
    renders: u64,
    warned: bool,
    /// WebGL surfaces drawn through overrides (see `gpu_webgl`).
    pub(crate) surfaces: crate::gpu_webgl::GlSurfaces,
}

impl GpuVideos {
    /// Starts preparing a scene for a render.
    fn begin_render(&mut self) {
        self.renders += 1;
        self.cpu.begin();
        self.restart_scene();
    }

    fn restart_scene(&mut self) {
        self.scene.clear();
        self.budget = 0;
    }

    /// The image the scene draws for `player` (uploading and converting
    /// its frame first if it is new).
    fn resolve(&mut self, player: u64, frames: &dyn VideoFrames, gpu: &mut Gpu<'_>) -> Resolved {
        if let Some(r) = self.scene.get(&player) {
            return r.clone();
        }
        if player & crate::video::GL_SURFACE_BIT != 0 {
            let r = match frames.gl_surface(player) {
                Some(s) => match self.surfaces.resolve(
                    player,
                    &s,
                    &mut self.budget,
                    ATLAS_VIDEO_PIXELS,
                    self.renders,
                    gpu,
                ) {
                    Some(image) => Resolved::Override(image),
                    None => Resolved::Nothing,
                },
                None => Resolved::Nothing,
            };
            self.scene.insert(player, r.clone());
            return r;
        }
        let r = match frames.frame(player) {
            Some(frame) => self.resolve_frame(player, &frame, gpu),
            None => Resolved::Nothing,
        };
        self.scene.insert(player, r.clone());
        r
    }

    fn resolve_frame(&mut self, player: u64, frame: &VideoFrame, gpu: &mut Gpu<'_>) -> Resolved {
        let (w, h) = (frame.width(), frame.height());
        let area = u64::from(w) * u64::from(h);
        let max = gpu.device.limits().max_texture_dimension_2d;
        if w > max || h > max || self.budget + area > ATLAS_VIDEO_PIXELS {
            if !self.warned {
                self.warned = true;
                eprintln!(
                    "rustomium: a {w}x{h} video frame does not fit the GPU image atlas with the other videos; drawing it shrunk (converted on the CPU)"
                );
            }
            let room = ATLAS_VIDEO_PIXELS
                .saturating_sub(self.budget)
                .clamp(DEGRADED_MIN_PIXELS, DEGRADED_MAX_PIXELS);
            return match self.cpu.image(player, frame, room) {
                Some(image) => {
                    self.budget += u64::from(image.width()) * u64::from(image.height());
                    Resolved::Baked(image)
                }
                None => Resolved::Nothing,
            };
        }
        self.budget += area;
        let pipeline = self
            .pipeline
            .get_or_insert_with(|| Pipeline::new(gpu.device));
        if self.players.get(&player).is_some_and(|p| !p.fits(frame))
            && let Some(old) = self.players.remove(&player)
            && old.registered
        {
            // A new size: a new placeholder (scenes drawing the old one
            // are encoded again before they render).
            gpu.renderer.override_image(&old.placeholder.data, None);
        }
        let p = self
            .players
            .entry(player)
            .or_insert_with(|| GpuPlayer::new(gpu.device, pipeline, frame));
        p.last_used = self.renders;
        if p.frame != Some(frame.id()) {
            p.convert(gpu, pipeline, frame);
            p.frame = Some(frame.id());
            if p.registered {
                gpu.renderer.mark_override_image_dirty(&p.placeholder.data);
            }
        }
        if !p.registered {
            gpu.renderer.override_image(
                &p.placeholder.data,
                Some(wgpu::TexelCopyTextureInfoBase {
                    texture: p.rgba.clone(),
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                }),
            );
            p.registered = true;
        }
        Resolved::Override(p.placeholder.clone())
    }

    /// After a render: players no render drew for a while lose their
    /// override and textures.
    fn finish_render(&mut self, renderer: &mut Renderer) {
        let renders = self.renders;
        self.surfaces
            .finish_render(renderer, renders, UNUSED_RENDERS);
        self.players.retain(|_, p| {
            let keep = p.last_used + UNUSED_RENDERS >= renders;
            if !keep && p.registered {
                renderer.override_image(&p.placeholder.data, None);
            }
            keep
        });
    }
}

/// What a surface's encoded scene was made from (see [`prepare_scene`]).
#[derive(Default)]
pub(crate) struct SceneCache {
    /// The display list (`None`: the scene cannot be reused).
    list: Option<DisplayList>,
    scale: f32,
    size: (u32, u32),
    /// Players drawn through overrides, with their placeholders' ids.
    overrides: Vec<(u64, u64)>,
    /// Players whose items drew nothing (no frame).
    missing: Vec<u64>,
    stats: SceneStats,
    /// Scenes encoded (rather than reused) so far.
    pub(crate) encodes: u64,
}

/// Makes `scene` show `list` with the current video frames, reusing it as
/// encoded for the previous render if only frames changed; every
/// placeholder it draws has its override registered when this returns.
/// Call [`finish_render`] after rendering it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_scene(
    scene: &mut Scene,
    cache: &mut SceneCache,
    videos: &mut GpuVideos,
    list: &DisplayList,
    scale: f32,
    size: (u32, u32),
    frames: &dyn VideoFrames,
    gpu: &mut Gpu<'_>,
) -> SceneStats {
    videos.begin_render();
    let same = cache.scale == scale
        && cache.size == size
        && cache.list.as_ref().is_some_and(|l| l.same_as(list));
    if same {
        let current = cache.overrides.iter().all(|&(player, id)| {
            matches!(videos.resolve(player, frames, gpu), Resolved::Override(i) if i.id() == id)
        }) && cache.missing.iter().all(|p| frames.frame(*p).is_none() && frames.gl_surface(*p).is_none());
        if current {
            return cache.stats;
        }
        videos.restart_scene();
    }
    let stats = crate::gpu::encode_scene_with_videos(scene, list, scale, size, &mut |player| {
        videos.resolve(player, frames, gpu).image()
    });
    cache.encodes += 1;
    cache.scale = scale;
    cache.size = size;
    cache.stats = stats;
    cache.overrides.clear();
    cache.missing.clear();
    let mut reusable = true;
    for (&player, r) in &videos.scene {
        match r {
            Resolved::Nothing => cache.missing.push(player),
            Resolved::Override(i) => cache.overrides.push((player, i.id())),
            Resolved::Baked(_) => reusable = false,
        }
    }
    cache.list = reusable.then(|| list.clone());
    stats
}

/// Makes `scene` show the part `region` of a `size` frame of `list` (see
/// [`crate::gpu::encode_region_scene`]) with the current video frames,
/// their overrides registered. Never reused; call [`finish_render`] after
/// rendering it. Several regions may be prepared for one render.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_region_scene(
    scene: &mut Scene,
    videos: &mut GpuVideos,
    first: bool,
    list: &DisplayList,
    scale: f32,
    size: (u32, u32),
    region: crate::DamageRect,
    frames: &dyn VideoFrames,
    gpu: &mut Gpu<'_>,
) -> SceneStats {
    if first {
        videos.begin_render();
    }
    crate::gpu::encode_region_scene(scene, list, scale, size, region, &mut |player| {
        videos.resolve(player, frames, gpu).image()
    })
}

/// [`prepare_region_scene`] for all the regions of a render at once,
/// side by side (see [`crate::gpu::encode_atlas_scene`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_atlas_scene(
    scene: &mut Scene,
    videos: &mut GpuVideos,
    list: &DisplayList,
    scale: f32,
    size: (u32, u32),
    regions: &[(crate::DamageRect, (u32, u32))],
    atlas: (u32, u32),
    frames: &dyn VideoFrames,
    gpu: &mut Gpu<'_>,
) -> SceneStats {
    videos.begin_render();
    crate::gpu::encode_atlas_scene(scene, list, scale, size, regions, atlas, &mut |player| {
        videos.resolve(player, frames, gpu).image()
    })
}

/// Ends a render of a scene made by [`prepare_scene`].
pub(crate) fn finish_render(videos: &mut GpuVideos, renderer: &mut Renderer) {
    videos.finish_render(renderer);
}
