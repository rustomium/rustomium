//! One WebGL context on the service side: resource tables, validation and
//! command recording.

use std::collections::{HashMap, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::time::Duration;

use rustomium_webgl::glsl::{SamplerBinding, SamplerDim, Scalar, Stage};
use rustomium_webgl::protocol::*;
use wgpu::util::DeviceExt;

use crate::blit::{Blit, BlitMode, ClearKey};
use crate::{Gpu, Surface};

/// MSAA sample count for `antialias: true` and multisampled renderbuffers.
pub const MAX_SAMPLES: u32 = 4;
/// Per-batch arena for uniforms, generic attributes and converted indices.
const ARENA_SIZE: u64 = 4 << 20;
/// Storage-buffer offset alignment used for uniform blocks.
const UNIFORM_ALIGN: u64 = 256;
/// Readback wait before the context is considered hung.
const READBACK_TIMEOUT: Duration = Duration::from_secs(5);

type R<T> = Result<T, String>;

fn err<T>(msg: &str) -> R<T> {
    Err(msg.to_string())
}

pub(crate) fn wgpu_format(f: TexFormat) -> wgpu::TextureFormat {
    use TexFormat::*;
    use wgpu::TextureFormat as W;
    match f {
        Rgba8 => W::Rgba8Unorm,
        Rgba8Srgb => W::Rgba8UnormSrgb,
        R8 => W::R8Unorm,
        Rg8 => W::Rg8Unorm,
        R16F => W::R16Float,
        Rg16F => W::Rg16Float,
        Rgba16F => W::Rgba16Float,
        R32F => W::R32Float,
        Rg32F => W::Rg32Float,
        Rgba32F => W::Rgba32Float,
        Rg11b10F => W::Rg11b10Ufloat,
        Rgb10a2 => W::Rgb10a2Unorm,
        R8I => W::R8Sint,
        R8U => W::R8Uint,
        R16I => W::R16Sint,
        R16U => W::R16Uint,
        R32I => W::R32Sint,
        R32U => W::R32Uint,
        Rg8I => W::Rg8Sint,
        Rg8U => W::Rg8Uint,
        Rg16I => W::Rg16Sint,
        Rg16U => W::Rg16Uint,
        Rg32I => W::Rg32Sint,
        Rg32U => W::Rg32Uint,
        Rgba8I => W::Rgba8Sint,
        Rgba8U => W::Rgba8Uint,
        Rgba16I => W::Rgba16Sint,
        Rgba16U => W::Rgba16Uint,
        Rgba32I => W::Rgba32Sint,
        Rgba32U => W::Rgba32Uint,
        Depth16 => W::Depth16Unorm,
        Depth24 => W::Depth24Plus,
        Depth32F => W::Depth32Float,
        Depth24Stencil8 => W::Depth24PlusStencil8,
        Depth32FStencil8 => W::Depth32FloatStencil8,
        Stencil8 => W::Stencil8,
    }
}

fn renderable(f: TexFormat) -> bool {
    !matches!(f, TexFormat::Rg11b10F)
}

fn compare(c: Compare) -> wgpu::CompareFunction {
    use wgpu::CompareFunction as C;
    match c {
        Compare::Never => C::Never,
        Compare::Less => C::Less,
        Compare::Equal => C::Equal,
        Compare::LessEqual => C::LessEqual,
        Compare::Greater => C::Greater,
        Compare::NotEqual => C::NotEqual,
        Compare::GreaterEqual => C::GreaterEqual,
        Compare::Always => C::Always,
    }
}

fn stencil_op(o: StencilOp) -> wgpu::StencilOperation {
    use wgpu::StencilOperation as S;
    match o {
        StencilOp::Keep => S::Keep,
        StencilOp::Zero => S::Zero,
        StencilOp::Replace => S::Replace,
        StencilOp::Incr => S::IncrementClamp,
        StencilOp::Decr => S::DecrementClamp,
        StencilOp::Invert => S::Invert,
        StencilOp::IncrWrap => S::IncrementWrap,
        StencilOp::DecrWrap => S::DecrementWrap,
    }
}

fn blend_factor(f: BlendFactor) -> wgpu::BlendFactor {
    use wgpu::BlendFactor as B;
    match f {
        BlendFactor::Zero => B::Zero,
        BlendFactor::One => B::One,
        BlendFactor::Src => B::Src,
        BlendFactor::OneMinusSrc => B::OneMinusSrc,
        BlendFactor::Dst => B::Dst,
        BlendFactor::OneMinusDst => B::OneMinusDst,
        BlendFactor::SrcAlpha => B::SrcAlpha,
        BlendFactor::OneMinusSrcAlpha => B::OneMinusSrcAlpha,
        BlendFactor::DstAlpha => B::DstAlpha,
        BlendFactor::OneMinusDstAlpha => B::OneMinusDstAlpha,
        BlendFactor::Constant | BlendFactor::ConstantAlpha => B::Constant,
        BlendFactor::OneMinusConstant | BlendFactor::OneMinusConstantAlpha => B::OneMinusConstant,
        BlendFactor::SrcAlphaSaturated => B::SrcAlphaSaturated,
    }
}

fn blend_component(c: BlendComponent) -> wgpu::BlendComponent {
    let operation = match c.op {
        BlendOp::Add => wgpu::BlendOperation::Add,
        BlendOp::Subtract => wgpu::BlendOperation::Subtract,
        BlendOp::ReverseSubtract => wgpu::BlendOperation::ReverseSubtract,
        BlendOp::Min => wgpu::BlendOperation::Min,
        BlendOp::Max => wgpu::BlendOperation::Max,
    };
    // Min/max ignore the factors (WebGPU requires One).
    let (src, dst) = if matches!(c.op, BlendOp::Min | BlendOp::Max) {
        (wgpu::BlendFactor::One, wgpu::BlendFactor::One)
    } else {
        (blend_factor(c.src), blend_factor(c.dst))
    };
    wgpu::BlendComponent {
        src_factor: src,
        dst_factor: dst,
        operation,
    }
}

fn vertex_format(f: VertexFormat) -> wgpu::VertexFormat {
    use VertexFormat::*;
    use wgpu::VertexFormat as W;
    match f {
        Float32 => W::Float32,
        Float32x2 => W::Float32x2,
        Float32x3 => W::Float32x3,
        Float32x4 => W::Float32x4,
        Float16x2 => W::Float16x2,
        Float16x4 => W::Float16x4,
        Unorm8x2 => W::Unorm8x2,
        Unorm8x4 => W::Unorm8x4,
        Snorm8x2 => W::Snorm8x2,
        Snorm8x4 => W::Snorm8x4,
        Uint8x2 => W::Uint8x2,
        Uint8x4 => W::Uint8x4,
        Sint8x2 => W::Sint8x2,
        Sint8x4 => W::Sint8x4,
        Unorm16x2 => W::Unorm16x2,
        Unorm16x4 => W::Unorm16x4,
        Snorm16x2 => W::Snorm16x2,
        Snorm16x4 => W::Snorm16x4,
        Uint16x2 => W::Uint16x2,
        Uint16x4 => W::Uint16x4,
        Sint16x2 => W::Sint16x2,
        Sint16x4 => W::Sint16x4,
        Uint32 => W::Uint32,
        Uint32x2 => W::Uint32x2,
        Uint32x3 => W::Uint32x3,
        Uint32x4 => W::Uint32x4,
        Sint32 => W::Sint32,
        Sint32x2 => W::Sint32x2,
        Sint32x3 => W::Sint32x3,
        Sint32x4 => W::Sint32x4,
        Unorm8 => W::Unorm8,
        Snorm8 => W::Snorm8,
        Uint8 => W::Uint8,
        Sint8 => W::Sint8,
        Unorm16 => W::Unorm16,
        Snorm16 => W::Snorm16,
        Uint16 => W::Uint16,
        Sint16 => W::Sint16,
        Float16 => W::Float16,
    }
}

fn level_size(v: u32, level: u32) -> u32 {
    (v >> level.min(31)).max(1)
}

struct Buffer {
    buffer: wgpu::Buffer,
    size: u64,
    /// CPU copy (unaligned updates, index validation, `getBufferSubData`).
    shadow: Vec<u8>,
    generation: u64,
}

struct Texture {
    texture: wgpu::Texture,
    desc: TextureDesc,
    view: wgpu::TextureView,
}

struct Program {
    samplers: Vec<SamplerBinding>,
    vs_size: u32,
    fs_size: u32,
    vs_data: Vec<u8>,
    fs_data: Vec<u8>,
}

enum Obj {
    Buffer(Buffer),
    Texture(Texture),
    Renderbuffer(Texture),
    Framebuffer {
        color: Vec<Option<Attachment>>,
        depth: Option<Attachment>,
    },
    Program(Program),
    Module(wgpu::ShaderModule, Stage),
}

/// A resolved render target.
struct Target {
    colors: Vec<Option<(wgpu::TextureView, Option<wgpu::TextureView>, TexFormat)>>,
    depth: Option<(wgpu::TextureView, TexFormat)>,
    samples: u32,
    size: (u32, u32),
    /// Textures attached (feedback-loop detection).
    textures: Vec<ObjectId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SampleKind {
    Filterable,
    Unfilterable,
    Sint,
    Uint,
    Depth,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct PassTarget(Option<ObjectId>);

struct OpenPass {
    target: PassTarget,
    pass: wgpu::RenderPass<'static>,
}

pub(crate) struct Context {
    pub(crate) attrs: ContextAttrs,
    pub(crate) surface_key: u64,
    pub(crate) generation: u64,
    pub(crate) presented: bool,
    width: u32,
    height: u32,
    max_texture: u32,
    surface: wgpu::Texture,
    color: wgpu::Texture,
    color_view: wgpu::TextureView,
    msaa: Option<wgpu::TextureView>,
    depth: Option<(wgpu::TextureView, TexFormat)>,
    /// The default framebuffer must be cleared before its next use
    /// (`preserveDrawingBuffer: false` after a present).
    clear_pending: bool,
    objects: HashMap<ObjectId, Obj>,
    memory: u64,
    next_generation: u64,
    pipelines: HashMap<u64, wgpu::RenderPipeline>,
    layouts: HashMap<u64, (wgpu::BindGroupLayout, wgpu::PipelineLayout)>,
    samplers: HashMap<(SamplerDesc, bool), wgpu::Sampler>,
    dummies: HashMap<(TexDim, SampleKind), (wgpu::Texture, wgpu::TextureView)>,
    arena: wgpu::Buffer,
    arena_data: Vec<u8>,
    encoder: Option<wgpu::CommandEncoder>,
    pass: Option<OpenPass>,
    /// Index ranges already scanned: (buffer, generation, format, offset, count) → max.
    index_cache: HashMap<(ObjectId, u64, IndexFormat, u64, u32), u32>,
}

impl Context {
    pub(crate) fn new(
        gpu: &Gpu,
        attrs: ContextAttrs,
        size: (u32, u32),
        _webgl2: bool,
        surface_key: u64,
        max_texture: u32,
    ) -> R<Context> {
        let device = &gpu.device;
        let arena = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("webgl arena"),
            size: ARENA_SIZE,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::VERTEX
                | wgpu::BufferUsages::INDEX
                | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let placeholder = |label| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
        };
        let color = placeholder("webgl color");
        let color_view = color.create_view(&Default::default());
        let mut c = Context {
            attrs,
            surface_key,
            generation: 0,
            presented: false,
            width: 0,
            height: 0,
            max_texture,
            surface: placeholder("webgl surface"),
            color,
            color_view,
            msaa: None,
            depth: None,
            clear_pending: true,
            objects: HashMap::new(),
            memory: 0,
            next_generation: 1,
            pipelines: HashMap::new(),
            layouts: HashMap::new(),
            samplers: HashMap::new(),
            dummies: HashMap::new(),
            arena,
            arena_data: Vec::new(),
            encoder: None,
            pass: None,
            index_cache: HashMap::new(),
        };
        c.resize(gpu, size.0, size.1)?;
        Ok(c)
    }

    pub(crate) fn surface(&self, owner: u64) -> Surface {
        Surface {
            texture: self.surface.clone(),
            generation: self.generation,
            width: self.width,
            height: self.height,
            owner,
        }
    }

    fn next_gen(&mut self) -> u64 {
        self.next_generation += 1;
        self.next_generation
    }

    fn resize(&mut self, gpu: &Gpu, width: u32, height: u32) -> R<()> {
        let max = MAX_DRAWING_BUFFER_SIDE.min(self.max_texture);
        let (w, h) = (width.clamp(1, max), height.clamp(1, max));
        self.end_pass();
        let device = &gpu.device;
        let tex = |label, format, samples, usage| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: samples,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            })
        };
        use wgpu::TextureUsages as U;
        self.color = tex(
            "webgl color",
            wgpu::TextureFormat::Rgba8Unorm,
            1,
            U::RENDER_ATTACHMENT | U::TEXTURE_BINDING | U::COPY_SRC | U::COPY_DST,
        );
        self.color_view = self.color.create_view(&Default::default());
        self.msaa = self.attrs.antialias.then(|| {
            tex(
                "webgl msaa",
                wgpu::TextureFormat::Rgba8Unorm,
                MAX_SAMPLES,
                U::RENDER_ATTACHMENT,
            )
            .create_view(&Default::default())
        });
        let samples = if self.attrs.antialias { MAX_SAMPLES } else { 1 };
        self.depth = (self.attrs.depth || self.attrs.stencil).then(|| {
            let t = tex(
                "webgl depth",
                wgpu::TextureFormat::Depth24PlusStencil8,
                samples,
                U::RENDER_ATTACHMENT,
            );
            (
                t.create_view(&Default::default()),
                TexFormat::Depth24Stencil8,
            )
        });
        self.surface = tex(
            "webgl surface",
            wgpu::TextureFormat::Rgba8Unorm,
            1,
            U::RENDER_ATTACHMENT | U::TEXTURE_BINDING | U::COPY_SRC,
        );
        self.width = w;
        self.height = h;
        self.clear_pending = true;
        // A new surface is shown blank until the next present.
        self.generation += 1;
        self.presented = true;
        let _ = gpu;
        Ok(())
    }

    // ---- recording ----

    fn encoder(&mut self, gpu: &Gpu) -> &mut wgpu::CommandEncoder {
        self.encoder.get_or_insert_with(|| {
            gpu.device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("webgl"),
                })
        })
    }

    fn end_pass(&mut self) {
        self.pass = None;
    }

    /// Submits recorded work.
    pub(crate) fn flush(&mut self, gpu: &Gpu) {
        self.end_pass();
        if !self.arena_data.is_empty() {
            gpu.queue.write_buffer(&self.arena, 0, &self.arena_data);
            self.arena_data.clear();
        }
        if let Some(e) = self.encoder.take() {
            gpu.queue.submit([e.finish()]);
        }
    }

    /// Reserves `data` in the arena; returns its offset, or a dedicated
    /// buffer when it does not fit.
    fn arena_put(&mut self, gpu: &Gpu, data: &[u8], align: u64) -> (wgpu::Buffer, u64) {
        if data.len() as u64 > ARENA_SIZE / 2 {
            let b = gpu
                .device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("webgl data"),
                    contents: data,
                    usage: wgpu::BufferUsages::STORAGE
                        | wgpu::BufferUsages::VERTEX
                        | wgpu::BufferUsages::INDEX,
                });
            return (b, 0);
        }
        let mut off = (self.arena_data.len() as u64).div_ceil(align) * align;
        if off + data.len() as u64 > ARENA_SIZE {
            self.flush(gpu);
            off = 0;
        }
        self.arena_data.resize(off as usize, 0);
        self.arena_data.extend_from_slice(data);
        // Keep the next allocation 4-aligned.
        while !self.arena_data.len().is_multiple_of(4) {
            self.arena_data.push(0);
        }
        (self.arena.clone(), off)
    }

    fn charge(&mut self, bytes: u64) -> R<()> {
        if self.memory.saturating_add(bytes) > MAX_CONTEXT_MEMORY {
            return err("context memory limit exceeded");
        }
        self.memory += bytes;
        Ok(())
    }

    fn release(&mut self, obj: &Obj) {
        let bytes = match obj {
            Obj::Buffer(b) => b.size,
            Obj::Texture(t) | Obj::Renderbuffer(t) => texture_bytes(&t.desc),
            _ => 0,
        };
        self.memory = self.memory.saturating_sub(bytes);
    }

    fn insert(&mut self, id: ObjectId, obj: Obj) -> R<()> {
        if id == 0 {
            return err("object id 0");
        }
        if !self.objects.contains_key(&id) && self.objects.len() >= MAX_OBJECTS {
            return err("too many objects");
        }
        if let Some(old) = self.objects.insert(id, obj) {
            self.release(&old);
        }
        Ok(())
    }

    fn buffer(&self, id: ObjectId) -> R<&Buffer> {
        match self.objects.get(&id) {
            Some(Obj::Buffer(b)) => Ok(b),
            _ => err("not a buffer"),
        }
    }

    fn texture(&self, id: ObjectId) -> R<&Texture> {
        match self.objects.get(&id) {
            Some(Obj::Texture(t)) => Ok(t),
            _ => err("not a texture"),
        }
    }

    // ---- commands ----

    pub(crate) fn command(&mut self, gpu: &Gpu, blit: &mut Blit, cmd: Command) -> R<()> {
        match cmd {
            Command::Resize { width, height } => self.resize(gpu, width, height),
            Command::BufferData {
                id,
                size,
                index: _,
                data,
            } => {
                if size > MAX_BUFFER_SIZE {
                    return err("buffer too large");
                }
                if let Some(d) = &data
                    && d.len() as u64 != size
                {
                    return err("buffer data size mismatch");
                }
                if let Some(old) = self.objects.get(&id)
                    && !matches!(old, Obj::Buffer(_))
                {
                    return err("not a buffer");
                }
                if let Some(old) = self.objects.remove(&id) {
                    self.release(&old);
                }
                self.charge(size)?;
                // Padding: 4-byte copies and 4-component reads of the last
                // vertex never leave the allocation.
                let alloc = (size + 4).div_ceil(4) * 4;
                let shadow = data.unwrap_or_else(|| vec![0; size as usize]);
                let mut contents = shadow.clone();
                contents.resize(alloc as usize, 0);
                let buffer = gpu
                    .device
                    .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                        label: Some("webgl buffer"),
                        contents: &contents,
                        usage: wgpu::BufferUsages::VERTEX
                            | wgpu::BufferUsages::INDEX
                            | wgpu::BufferUsages::COPY_DST
                            | wgpu::BufferUsages::COPY_SRC,
                    });
                let generation = self.next_gen();
                self.insert(
                    id,
                    Obj::Buffer(Buffer {
                        buffer,
                        size,
                        shadow,
                        generation,
                    }),
                )
            }
            Command::BufferSubData { id, offset, data } => {
                let generation = self.next_gen();
                let (start, end, staging) = {
                    let Some(Obj::Buffer(b)) = self.objects.get_mut(&id) else {
                        return err("not a buffer");
                    };
                    let end = offset.checked_add(data.len() as u64).ok_or("overflow")?;
                    if end > b.size {
                        return err("bufferSubData out of range");
                    }
                    if data.is_empty() {
                        return Ok(());
                    }
                    b.shadow[offset as usize..end as usize].copy_from_slice(&data);
                    b.generation = generation;
                    let start = offset / 4 * 4;
                    let aend = end.div_ceil(4) * 4;
                    let mut chunk = b.shadow[start as usize..(end as usize)].to_vec();
                    chunk.resize((aend - start) as usize, 0);
                    // Bytes past `size` are padding (zero).
                    (start, aend, chunk)
                };
                self.end_pass();
                let src = gpu
                    .device
                    .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                        label: Some("webgl upload"),
                        contents: &staging,
                        usage: wgpu::BufferUsages::COPY_SRC,
                    });
                let dst = self.buffer(id)?.buffer.clone();
                self.encoder(gpu)
                    .copy_buffer_to_buffer(&src, 0, &dst, start, end - start);
                Ok(())
            }
            Command::CopyBuffer {
                src,
                dst,
                src_offset,
                dst_offset,
                size,
            } => {
                let s = self.buffer(src)?;
                let d = self.buffer(dst)?;
                let se = src_offset.checked_add(size).ok_or("overflow")?;
                let de = dst_offset.checked_add(size).ok_or("overflow")?;
                if se > s.size || de > d.size {
                    return err("copyBufferSubData out of range");
                }
                if src == dst && src_offset < de && dst_offset < se {
                    return err("overlapping copy");
                }
                let bytes = s.shadow[src_offset as usize..se as usize].to_vec();
                self.command(
                    gpu,
                    blit,
                    Command::BufferSubData {
                        id: dst,
                        offset: dst_offset,
                        data: bytes,
                    },
                )
            }
            Command::TextureStorage { id, desc } => self.texture_storage(gpu, id, desc, false),
            Command::Renderbuffer {
                id,
                format,
                width,
                height,
                samples,
            } => {
                let desc = TextureDesc {
                    dim: TexDim::D2,
                    format,
                    width,
                    height,
                    depth: 1,
                    levels: 1,
                    samples: if samples > 1 { MAX_SAMPLES } else { 1 },
                };
                self.texture_storage(gpu, id, desc, true)
            }
            Command::TexImage {
                id,
                level,
                layer,
                x,
                y,
                z,
                width,
                height,
                depth,
                data,
            } => {
                let t = self.texture(id)?;
                let d = t.desc;
                if level >= d.levels {
                    return err("level out of range");
                }
                let (lw, lh) = (level_size(d.width, level), level_size(d.height, level));
                let ld = if d.dim == TexDim::D3 {
                    level_size(d.depth, level)
                } else {
                    d.depth
                };
                let (xe, ye) = (
                    x.checked_add(width).ok_or("overflow")?,
                    y.checked_add(height).ok_or("overflow")?,
                );
                let layers = if d.dim == TexDim::D3 {
                    z.checked_add(depth).ok_or("overflow")?
                } else {
                    layer.checked_add(depth).ok_or("overflow")?
                };
                if xe > lw || ye > lh || layers > ld {
                    return err("texImage out of range");
                }
                let bpt = d.format.bytes_per_texel() as u64;
                let row = width as u64 * bpt;
                if data.len() as u64 != row * height as u64 * depth as u64 {
                    return err("texImage data size mismatch");
                }
                if width == 0 || height == 0 || depth == 0 {
                    return Ok(());
                }
                if d.format.is_depth_or_stencil() {
                    // Depth uploads (WebGL 2 texImage with DEPTH_COMPONENT
                    // data) are not supported: contents stay zero.
                    return Ok(());
                }
                // copy_buffer_to_texture needs 256-byte rows.
                let padded = row.div_ceil(256) * 256;
                let mut staging = vec![0u8; (padded * height as u64 * depth as u64) as usize];
                for r in 0..(height as u64 * depth as u64) {
                    let s = (r * row) as usize;
                    let o = (r * padded) as usize;
                    staging[o..o + row as usize].copy_from_slice(&data[s..s + row as usize]);
                }
                let texture = t.texture.clone();
                self.end_pass();
                let src = gpu
                    .device
                    .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                        label: Some("webgl texture upload"),
                        contents: &staging,
                        usage: wgpu::BufferUsages::COPY_SRC,
                    });
                let origin_z = if d.dim == TexDim::D3 { z } else { layer };
                self.encoder(gpu).copy_buffer_to_texture(
                    wgpu::TexelCopyBufferInfo {
                        buffer: &src,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(padded as u32),
                            rows_per_image: Some(height),
                        },
                    },
                    wgpu::TexelCopyTextureInfo {
                        texture: &texture,
                        mip_level: level,
                        origin: wgpu::Origin3d { x, y, z: origin_z },
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: depth,
                    },
                );
                Ok(())
            }
            Command::CopyTexImage {
                id,
                level,
                layer,
                x,
                y,
                framebuffer,
                src,
            } => {
                let t = self.texture(id)?;
                let d = t.desc;
                let dst = t.texture.clone();
                if level >= d.levels || layer >= d.depth {
                    return err("level out of range");
                }
                let target = self.target(framebuffer)?;
                let Some(Some((_, _, fmt))) = target.colors.first() else {
                    return Ok(());
                };
                if *fmt != d.format {
                    // Format conversion copies are not supported.
                    return Ok(());
                }
                let src_tex = self.color_texture(framebuffer)?;
                let [sx, sy, w, h] = src;
                let (tw, th) = target.size;
                // Clip the source rectangle to the framebuffer.
                let x0 = sx.max(0) as u32;
                let y0 = sy.max(0) as u32;
                let x1 = (sx.saturating_add(w)).clamp(0, tw as i32) as u32;
                let y1 = (sy.saturating_add(h)).clamp(0, th as i32) as u32;
                if x1 <= x0 || y1 <= y0 {
                    return Ok(());
                }
                let dx = x + (x0 as i32 - sx) as u32;
                let dy = y + (y0 as i32 - sy) as u32;
                let (lw, lh) = (level_size(d.width, level), level_size(d.height, level));
                let cw = (x1 - x0).min(lw.saturating_sub(dx));
                let ch = (y1 - y0).min(lh.saturating_sub(dy));
                if cw == 0 || ch == 0 {
                    return Ok(());
                }
                self.prepare_default(gpu, framebuffer);
                self.end_pass();
                let (src_tex, src_level, src_layer) = src_tex;
                self.encoder(gpu).copy_texture_to_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &src_tex,
                        mip_level: src_level,
                        origin: wgpu::Origin3d {
                            x: x0,
                            y: y0,
                            z: src_layer,
                        },
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::TexelCopyTextureInfo {
                        texture: &dst,
                        mip_level: level,
                        origin: wgpu::Origin3d {
                            x: dx,
                            y: dy,
                            z: layer,
                        },
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::Extent3d {
                        width: cw,
                        height: ch,
                        depth_or_array_layers: 1,
                    },
                );
                Ok(())
            }
            Command::GenerateMipmap { id } => {
                let t = self.texture(id)?;
                let d = t.desc;
                if d.format.integer().is_some()
                    || d.format.is_depth_or_stencil()
                    || d.dim == TexDim::D3
                    || d.format.is_float32()
                {
                    return Ok(());
                }
                let texture = t.texture.clone();
                self.end_pass();
                let format = wgpu_format(d.format);
                let enc = self
                    .encoder
                    .get_or_insert_with(|| gpu.device.create_command_encoder(&Default::default()));
                for layer in 0..d.depth {
                    for level in 1..d.levels {
                        let view = |l| {
                            texture.create_view(&wgpu::TextureViewDescriptor {
                                dimension: Some(wgpu::TextureViewDimension::D2),
                                base_mip_level: l,
                                mip_level_count: Some(1),
                                base_array_layer: layer,
                                array_layer_count: Some(1),
                                ..Default::default()
                            })
                        };
                        blit.run(
                            &gpu.device,
                            enc,
                            &view(level - 1),
                            &view(level),
                            format,
                            false,
                            BlitMode::Copy,
                            true,
                            None,
                        );
                    }
                }
                Ok(())
            }
            Command::Framebuffer {
                id,
                color,
                depth_stencil,
            } => {
                if color.len() > 8 {
                    return err("too many attachments");
                }
                if let Some(o) = self.objects.get(&id)
                    && !matches!(o, Obj::Framebuffer { .. })
                {
                    return err("not a framebuffer");
                }
                self.end_pass();
                self.insert(
                    id,
                    Obj::Framebuffer {
                        color,
                        depth: depth_stencil,
                    },
                )
            }
            Command::Program {
                id,
                samplers,
                vertex_uniform_size,
                fragment_uniform_size,
            } => {
                if samplers.len() > 32
                    || vertex_uniform_size > 1 << 20
                    || fragment_uniform_size > 1 << 20
                    || vertex_uniform_size < 32
                {
                    return err("invalid program layout");
                }
                for (i, s) in samplers.iter().enumerate() {
                    if s.binding != 2 + 2 * i as u32 {
                        return err("invalid sampler binding");
                    }
                }
                self.pipelines.clear();
                self.insert(
                    id,
                    Obj::Program(Program {
                        samplers,
                        vs_size: vertex_uniform_size,
                        fs_size: fragment_uniform_size,
                        vs_data: vec![0; vertex_uniform_size as usize],
                        fs_data: vec![0; fragment_uniform_size as usize],
                    }),
                )
            }
            Command::Module { id, stage, wgsl } => {
                if wgsl.len() > MAX_WGSL_LEN {
                    return err("shader too large");
                }
                let module = gpu
                    .device
                    .create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some("webgl shader"),
                        source: wgpu::ShaderSource::Wgsl(wgsl.into()),
                    });
                self.pipelines.clear();
                self.insert(id, Obj::Module(module, stage))
            }
            Command::Uniforms {
                program,
                stage,
                data,
            } => {
                let Some(Obj::Program(p)) = self.objects.get_mut(&program) else {
                    return err("not a program");
                };
                let target = if stage == Stage::Vertex {
                    &mut p.vs_data
                } else {
                    &mut p.fs_data
                };
                if data.len() != target.len() {
                    return err("uniform block size mismatch");
                }
                *target = data;
                Ok(())
            }
            Command::Draw(d) => self.draw(gpu, &d),
            Command::Clear(c) => self.clear(gpu, blit, &c),
            Command::BlitFramebuffer {
                read,
                draw,
                src,
                dst,
                color,
                depth: _,
                stencil: _,
                linear,
            } => {
                if !color {
                    return Ok(());
                }
                self.blit_framebuffer(gpu, blit, read, draw, src, dst, linear)
            }
            Command::Delete(id) => {
                if let Some(o) = self.objects.remove(&id) {
                    self.release(&o);
                    if matches!(o, Obj::Module(..) | Obj::Program(_)) {
                        self.pipelines.clear();
                    }
                }
                Ok(())
            }
            Command::Present => self.present(gpu, blit),
        }
    }

    fn texture_storage(
        &mut self,
        gpu: &Gpu,
        id: ObjectId,
        desc: TextureDesc,
        renderbuffer: bool,
    ) -> R<()> {
        let max = self.max_texture;
        let max_layers = 2048;
        let ok = desc.width >= 1
            && desc.height >= 1
            && desc.depth >= 1
            && desc.width <= max
            && desc.height <= max
            && desc.levels >= 1
            && desc.levels <= 32 - desc.width.max(desc.height).max(1).leading_zeros()
            && match desc.dim {
                TexDim::D2 => desc.depth == 1,
                TexDim::Cube => desc.depth == 6 && desc.width == desc.height,
                TexDim::D3 => desc.depth <= 2048 && desc.width <= 2048 && desc.height <= 2048,
                TexDim::D2Array => desc.depth <= max_layers,
            }
            && (desc.samples == 1
                || (renderbuffer && desc.samples == MAX_SAMPLES && desc.levels == 1));
        if !ok {
            return err("invalid texture size");
        }
        if desc.dim == TexDim::D3
            && desc.levels > 32 - desc.width.max(desc.height).max(desc.depth).leading_zeros()
        {
            return err("invalid texture levels");
        }
        let bytes = texture_bytes(&desc);
        let old = self.objects.remove(&id);
        if let Some(o) = &old {
            if !matches!(o, Obj::Texture(_) | Obj::Renderbuffer(_)) {
                self.objects.insert(id, old.expect("some"));
                return err("not a texture");
            }
            self.release(o);
        }
        self.charge(bytes)?;
        let format = wgpu_format(desc.format);
        use wgpu::TextureUsages as U;
        let mut usage = U::TEXTURE_BINDING | U::COPY_DST | U::COPY_SRC;
        if renderable(desc.format) && desc.dim != TexDim::D3 {
            usage |= U::RENDER_ATTACHMENT;
        }
        if desc.samples > 1 {
            usage = U::RENDER_ATTACHMENT;
        }
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(if renderbuffer {
                "webgl renderbuffer"
            } else {
                "webgl texture"
            }),
            size: wgpu::Extent3d {
                width: desc.width,
                height: desc.height,
                depth_or_array_layers: desc.depth,
            },
            mip_level_count: desc.levels,
            sample_count: desc.samples,
            dimension: if desc.dim == TexDim::D3 {
                wgpu::TextureDimension::D3
            } else {
                wgpu::TextureDimension::D2
            },
            format,
            usage,
            view_formats: &[],
        });
        // Keep levels whose size did not change.
        if let Some(Obj::Texture(old) | Obj::Renderbuffer(old)) = &old
            && old.desc.format == desc.format
            && old.desc.dim == desc.dim
            && old.desc.samples == 1
            && desc.samples == 1
            && old.desc.depth == desc.depth
        {
            let oldt = old.texture.clone();
            let od = old.desc;
            self.end_pass();
            let enc = self.encoder(gpu);
            for level in 0..od.levels.min(desc.levels) {
                let (w, h) = (
                    level_size(desc.width, level),
                    level_size(desc.height, level),
                );
                if (level_size(od.width, level), level_size(od.height, level)) != (w, h) {
                    continue;
                }
                let layers = if desc.dim == TexDim::D3 {
                    level_size(desc.depth, level)
                } else {
                    desc.depth
                };
                enc.copy_texture_to_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &oldt,
                        mip_level: level,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::TexelCopyTextureInfo {
                        texture: &texture,
                        mip_level: level,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::Extent3d {
                        width: w,
                        height: h,
                        depth_or_array_layers: layers,
                    },
                );
            }
        }
        let view_dim = match desc.dim {
            TexDim::D2 => wgpu::TextureViewDimension::D2,
            TexDim::Cube => wgpu::TextureViewDimension::Cube,
            TexDim::D3 => wgpu::TextureViewDimension::D3,
            TexDim::D2Array => wgpu::TextureViewDimension::D2Array,
        };
        let aspect = if desc.format.has_depth() {
            wgpu::TextureAspect::DepthOnly
        } else {
            wgpu::TextureAspect::All
        };
        let view = texture.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(view_dim),
            aspect,
            ..Default::default()
        });
        let t = Texture {
            texture,
            desc,
            view,
        };
        self.end_pass();
        self.objects.insert(
            id,
            if renderbuffer {
                Obj::Renderbuffer(t)
            } else {
                Obj::Texture(t)
            },
        );
        if !self.objects.contains_key(&id) || self.objects.len() > MAX_OBJECTS {
            return err("too many objects");
        }
        Ok(())
    }

    /// The color texture, level and layer of a framebuffer's first color
    /// attachment (the resolved default buffer for `None`).
    fn color_texture(&self, fb: Option<ObjectId>) -> R<(wgpu::Texture, u32, u32)> {
        let Some(fb) = fb else {
            return Ok((self.color.clone(), 0, 0));
        };
        let Some(Obj::Framebuffer { color, .. }) = self.objects.get(&fb) else {
            return err("not a framebuffer");
        };
        match color.first().copied().flatten() {
            Some(Attachment::Texture {
                texture,
                level,
                layer,
            }) => Ok((self.texture(texture)?.texture.clone(), level, layer)),
            Some(Attachment::Renderbuffer(r)) => match self.objects.get(&r) {
                Some(Obj::Renderbuffer(t)) if t.desc.samples == 1 => Ok((t.texture.clone(), 0, 0)),
                _ => err("unreadable attachment"),
            },
            None => err("no color attachment"),
        }
    }

    fn attachment_view(
        &self,
        a: Attachment,
    ) -> R<(
        wgpu::TextureView,
        TexFormat,
        (u32, u32),
        u32,
        Option<ObjectId>,
    )> {
        match a {
            Attachment::Texture {
                texture,
                level,
                layer,
            } => {
                let t = self.texture(texture)?;
                if level >= t.desc.levels || layer >= t.desc.depth || t.desc.dim == TexDim::D3 {
                    return err("invalid attachment");
                }
                let view = t.texture.create_view(&wgpu::TextureViewDescriptor {
                    dimension: Some(wgpu::TextureViewDimension::D2),
                    base_mip_level: level,
                    mip_level_count: Some(1),
                    base_array_layer: layer,
                    array_layer_count: Some(1),
                    ..Default::default()
                });
                Ok((
                    view,
                    t.desc.format,
                    (
                        level_size(t.desc.width, level),
                        level_size(t.desc.height, level),
                    ),
                    1,
                    Some(texture),
                ))
            }
            Attachment::Renderbuffer(r) => match self.objects.get(&r) {
                Some(Obj::Renderbuffer(t)) => Ok((
                    t.texture.create_view(&Default::default()),
                    t.desc.format,
                    (t.desc.width, t.desc.height),
                    t.desc.samples,
                    None,
                )),
                _ => err("not a renderbuffer"),
            },
        }
    }

    fn target(&self, fb: Option<ObjectId>) -> R<Target> {
        let Some(fb) = fb else {
            let samples = if self.msaa.is_some() { MAX_SAMPLES } else { 1 };
            let color = match &self.msaa {
                Some(m) => (m.clone(), Some(self.color_view.clone()), TexFormat::Rgba8),
                None => (self.color_view.clone(), None, TexFormat::Rgba8),
            };
            return Ok(Target {
                colors: vec![Some(color)],
                depth: self.depth.clone(),
                samples,
                size: (self.width, self.height),
                textures: Vec::new(),
            });
        };
        let Some(Obj::Framebuffer { color, depth }) = self.objects.get(&fb) else {
            return err("not a framebuffer");
        };
        let mut size = (u32::MAX, u32::MAX);
        let mut samples = None;
        let mut colors = Vec::new();
        let mut textures = Vec::new();
        for a in color {
            match a {
                Some(a) => {
                    let (v, f, s, n, t) = self.attachment_view(*a)?;
                    if f.is_depth_or_stencil() {
                        return err("depth format as color attachment");
                    }
                    size = (size.0.min(s.0), size.1.min(s.1));
                    if *samples.get_or_insert(n) != n {
                        return err("mixed sample counts");
                    }
                    textures.extend(t);
                    colors.push(Some((v, None, f)));
                }
                None => colors.push(None),
            }
        }
        let depth = match depth {
            Some(a) => {
                let (v, f, s, n, t) = self.attachment_view(*a)?;
                if !f.is_depth_or_stencil() {
                    return err("color format as depth attachment");
                }
                size = (size.0.min(s.0), size.1.min(s.1));
                if *samples.get_or_insert(n) != n {
                    return err("mixed sample counts");
                }
                textures.extend(t);
                Some((v, f))
            }
            None => None,
        };
        while colors.last().is_some_and(Option::is_none) {
            colors.pop();
        }
        if colors.is_empty() && depth.is_none() {
            return err("incomplete framebuffer");
        }
        Ok(Target {
            colors,
            depth,
            samples: samples.unwrap_or(1),
            size,
            textures,
        })
    }

    /// Applies a pending default-framebuffer clear before `fb` is used.
    fn prepare_default(&mut self, gpu: &Gpu, fb: Option<ObjectId>) {
        if fb.is_none() && self.clear_pending {
            self.clear_pending = false;
            self.end_pass();
            if let Ok(t) = self.target(None) {
                let alpha = if self.attrs.alpha { 0.0 } else { 1.0 };
                self.begin_pass(
                    gpu,
                    PassTarget(None),
                    &t,
                    Some([0.0, 0.0, 0.0, alpha]),
                    Some(1.0),
                    Some(0),
                );
            }
        }
    }

    fn begin_pass(
        &mut self,
        gpu: &Gpu,
        key: PassTarget,
        t: &Target,
        color: Option<[f32; 4]>,
        depth: Option<f32>,
        stencil: Option<u32>,
    ) {
        self.end_pass();
        let colors: Vec<Option<wgpu::RenderPassColorAttachment<'_>>> = t
            .colors
            .iter()
            .map(|c| {
                c.as_ref()
                    .map(|(view, resolve, _)| wgpu::RenderPassColorAttachment {
                        view,
                        depth_slice: None,
                        resolve_target: resolve.as_ref(),
                        ops: wgpu::Operations {
                            load: match color {
                                Some([r, g, b, a]) => wgpu::LoadOp::Clear(wgpu::Color {
                                    r: r as f64,
                                    g: g as f64,
                                    b: b as f64,
                                    a: a as f64,
                                }),
                                None => wgpu::LoadOp::Load,
                            },
                            store: wgpu::StoreOp::Store,
                        },
                    })
            })
            .collect();
        let ds = t
            .depth
            .as_ref()
            .map(|(view, f)| wgpu::RenderPassDepthStencilAttachment {
                view,
                depth_ops: f.has_depth().then_some(wgpu::Operations {
                    load: match depth {
                        Some(d) => wgpu::LoadOp::Clear(d),
                        None => wgpu::LoadOp::Load,
                    },
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: f.has_stencil().then_some(wgpu::Operations {
                    load: match stencil {
                        Some(s) => wgpu::LoadOp::Clear(s),
                        None => wgpu::LoadOp::Load,
                    },
                    store: wgpu::StoreOp::Store,
                }),
            });
        let enc = self
            .encoder
            .get_or_insert_with(|| gpu.device.create_command_encoder(&Default::default()));
        let pass = enc
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("webgl"),
                color_attachments: &colors,
                depth_stencil_attachment: ds,
                ..Default::default()
            })
            .forget_lifetime();
        self.pass = Some(OpenPass { target: key, pass });
    }

    fn ensure_pass(&mut self, gpu: &Gpu, fb: Option<ObjectId>, t: &Target) {
        self.prepare_default(gpu, fb);
        if self
            .pass
            .as_ref()
            .is_some_and(|p| p.target == PassTarget(fb))
        {
            return;
        }
        self.begin_pass(gpu, PassTarget(fb), t, None, None, None);
    }

    fn clear(&mut self, gpu: &Gpu, blit: &mut Blit, c: &Clear) -> R<()> {
        // An incomplete framebuffer is a GL error the renderer reports.
        let Ok(t) = self.target(c.framebuffer) else {
            return Ok(());
        };
        self.prepare_default(gpu, c.framebuffer);
        let (tw, th) = t.size;
        let full_scissor = match c.scissor {
            None => true,
            Some([x, y, w, h]) => {
                x <= 0
                    && y <= 0
                    && x.saturating_add(w) >= tw as i32
                    && y.saturating_add(h) >= th as i32
            }
        };
        let alpha_forced = c.framebuffer.is_none() && !self.attrs.alpha;
        let mut color = c.color.filter(|_| c.draw_buffers != 0);
        if let Some(col) = &mut color
            && alpha_forced
        {
            col[3] = 1.0;
        }
        let mask_all =
            c.color_mask.iter().all(|m| *m) || alpha_forced && c.color_mask[..3].iter().all(|m| *m);
        let stencil_all = c.stencil.is_none_or(|(_, m)| m == 0xff);
        let all_buffers = t.colors.len() <= 1
            || c.draw_buffers.count_ones() as usize
                >= t.colors.iter().filter(|x| x.is_some()).count();
        if full_scissor && (color.is_none() || (mask_all && all_buffers)) && stencil_all {
            // Load-op clear. Aspects not cleared are loaded.
            let has_depth = t.depth.as_ref().is_some_and(|d| d.1.has_depth());
            let has_stencil = t.depth.as_ref().is_some_and(|d| d.1.has_stencil());
            if color.is_none()
                && (c.depth.is_none() || !has_depth)
                && (c.stencil.is_none() || !has_stencil)
            {
                return Ok(());
            }
            if color.is_some() || t.colors.is_empty() {
                self.begin_pass(
                    gpu,
                    PassTarget(c.framebuffer),
                    &t,
                    color,
                    c.depth,
                    c.stencil.map(|s| s.0),
                );
            } else {
                // Clear depth/stencil only: color must be loaded.
                self.begin_pass(
                    gpu,
                    PassTarget(c.framebuffer),
                    &t,
                    None,
                    c.depth,
                    c.stencil.map(|s| s.0),
                );
            }
            return Ok(());
        }
        // Scissored or masked: draw a full-screen triangle.
        let Some(scissor) = clip_rect(c.scissor, t.size) else {
            return Ok(());
        };
        let key = ClearKey {
            colors: t
                .colors
                .iter()
                .enumerate()
                .map(|(i, x)| {
                    x.as_ref().map(|(_, _, f)| {
                        let mut mask = 0u8;
                        if color.is_some() && c.draw_buffers & (1 << i) != 0 && i == 0 {
                            for (k, m) in c.color_mask.iter().enumerate() {
                                if *m {
                                    mask |= 1 << k;
                                }
                            }
                        }
                        (wgpu_format(*f), mask)
                    })
                })
                .collect(),
            depth: t.depth.as_ref().map(|(_, f)| {
                (
                    wgpu_format(*f),
                    c.depth.is_some() && f.has_depth(),
                    c.stencil.filter(|_| f.has_stencil()).map(|s| s.1),
                )
            }),
            samples: t.samples,
        };
        let (pipeline, bind) = blit.clear(
            &gpu.device,
            &key,
            color.unwrap_or([0.0; 4]),
            c.depth.unwrap_or(1.0),
        );
        self.ensure_pass(gpu, c.framebuffer, &t);
        let pass = &mut self.pass.as_mut().expect("open").pass;
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.set_viewport(0.0, 0.0, tw as f32, th as f32, 0.0, 1.0);
        pass.set_scissor_rect(scissor[0], scissor[1], scissor[2], scissor[3]);
        if let Some((s, _)) = c.stencil {
            pass.set_stencil_reference(s);
        }
        pass.draw(0..3, 0..1);
        Ok(())
    }

    fn sampler(&mut self, gpu: &Gpu, d: SamplerDesc, filtering: bool) -> wgpu::Sampler {
        let key = (d, filtering);
        if let Some(s) = self.samplers.get(&key) {
            return s.clone();
        }
        let addr = |w: Wrap| match w {
            Wrap::Repeat => wgpu::AddressMode::Repeat,
            Wrap::Clamp => wgpu::AddressMode::ClampToEdge,
            Wrap::Mirror => wgpu::AddressMode::MirrorRepeat,
        };
        let f = |l: bool| {
            if l && filtering {
                wgpu::FilterMode::Linear
            } else {
                wgpu::FilterMode::Nearest
            }
        };
        let mip = match d.mip {
            Some(true) if filtering => wgpu::MipmapFilterMode::Linear,
            _ => wgpu::MipmapFilterMode::Nearest,
        };
        let (mag, min) = (f(d.mag_linear), f(d.min_linear));
        let all_linear = mag == wgpu::FilterMode::Linear
            && min == wgpu::FilterMode::Linear
            && mip == wgpu::MipmapFilterMode::Linear;
        let max_lod = if d.mip.is_none() {
            0.0
        } else {
            d.max_lod as f32
        };
        let s = gpu.device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("webgl sampler"),
            address_mode_u: addr(d.wrap[0]),
            address_mode_v: addr(d.wrap[1]),
            address_mode_w: addr(d.wrap[2]),
            mag_filter: mag,
            min_filter: min,
            mipmap_filter: mip,
            lod_min_clamp: (d.min_lod as f32).min(max_lod),
            lod_max_clamp: max_lod,
            compare: d.compare.map(compare),
            anisotropy_clamp: if all_linear {
                d.anisotropy.clamp(1, 16) as u16
            } else {
                1
            },
            border_color: None,
        });
        self.samplers.insert(key, s.clone());
        s
    }

    fn dummy(&mut self, gpu: &Gpu, dim: TexDim, kind: SampleKind) -> wgpu::TextureView {
        if let Some((_, v)) = self.dummies.get(&(dim, kind)) {
            return v.clone();
        }
        let format = match kind {
            SampleKind::Filterable | SampleKind::Unfilterable => wgpu::TextureFormat::Rgba8Unorm,
            SampleKind::Sint => wgpu::TextureFormat::Rgba8Sint,
            SampleKind::Uint => wgpu::TextureFormat::Rgba8Uint,
            SampleKind::Depth => wgpu::TextureFormat::Depth32Float,
        };
        let layers = if dim == TexDim::Cube { 6 } else { 1 };
        let usage = wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | if kind == SampleKind::Depth {
                wgpu::TextureUsages::RENDER_ATTACHMENT
            } else {
                wgpu::TextureUsages::empty()
            };
        let t = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("webgl incomplete"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: layers,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: if dim == TexDim::D3 {
                wgpu::TextureDimension::D3
            } else {
                wgpu::TextureDimension::D2
            },
            format,
            usage,
            view_formats: &[],
        });
        if kind != SampleKind::Depth {
            // Incomplete textures sample as (0, 0, 0, 1).
            let px: [u8; 4] = [
                0,
                0,
                0,
                if kind == SampleKind::Filterable || kind == SampleKind::Unfilterable {
                    255
                } else {
                    1
                },
            ];
            let data: Vec<u8> = (0..layers).flat_map(|_| px).collect();
            gpu.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &t,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(4),
                    rows_per_image: Some(1),
                },
                wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: layers,
                },
            );
        }
        let view_dim = match dim {
            TexDim::D2 => wgpu::TextureViewDimension::D2,
            TexDim::Cube => wgpu::TextureViewDimension::Cube,
            TexDim::D3 => wgpu::TextureViewDimension::D3,
            TexDim::D2Array => wgpu::TextureViewDimension::D2Array,
        };
        let v = t.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(view_dim),
            ..Default::default()
        });
        self.dummies.insert((dim, kind), (t, v.clone()));
        v
    }

    /// Validates the vertex range a draw reads: `last` is the highest
    /// vertex index, `instances` the instance count.
    fn check_vertex_range(&self, d: &Draw, last: Option<u64>) -> R<()> {
        for vb in &d.buffers {
            let VertexSource::Buffer(id) = vb.source else {
                if vb.stride != 0
                    || vb
                        .attributes
                        .iter()
                        .any(|a| a.offset + a.format.size() > 16)
                {
                    return err("invalid constant attribute");
                }
                continue;
            };
            let b = self.buffer(id)?;
            if vb.stride % 4 != 0 || vb.stride > 2048 {
                return err("invalid vertex stride");
            }
            let extent = vb
                .attributes
                .iter()
                .map(|a| a.offset as u64 + a.format.size() as u64)
                .max()
                .unwrap_or(0);
            if vb.attributes.iter().any(|a| {
                a.offset % a.format.size().min(4) != 0
                    || (vb.stride != 0
                        && a.offset as u64 + a.format.size() as u64 > vb.stride as u64)
            }) {
                return err("invalid attribute offset");
            }
            let n = if vb.per_instance {
                if d.instances == 0 {
                    None
                } else {
                    Some(d.first_instance as u64 + d.instances as u64 - 1)
                }
            } else {
                last
            };
            let Some(n) = n else { continue };
            let need = vb
                .offset
                .checked_add(n.checked_mul(vb.stride as u64).ok_or("overflow")?)
                .and_then(|v| v.checked_add(extent))
                .ok_or("overflow")?;
            // The allocation is padded with at least 4 zero bytes
            // (`FloatPadW` reads one component past 3-component data);
            // reads stay inside it.
            if need > b.size + 4 {
                return err("vertex attribute out of range");
            }
        }
        Ok(())
    }

    fn max_index(&mut self, id: ObjectId, format: IndexFormat, offset: u64, count: u32) -> R<u32> {
        let b = self.buffer(id)?;
        let key = (id, b.generation, format, offset, count);
        if let Some(m) = self.index_cache.get(&key) {
            return Ok(*m);
        }
        let size = format.size();
        if !offset.is_multiple_of(size) {
            return err("unaligned index offset");
        }
        let end = offset.checked_add(count as u64 * size).ok_or("overflow")?;
        if end > b.size {
            return err("index range out of bounds");
        }
        let data = &b.shadow[offset as usize..end as usize];
        let max = match format {
            IndexFormat::U8 => data.iter().copied().max().unwrap_or(0) as u32,
            IndexFormat::U16 => data
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .filter(|&i| i != 0xffff)
                .max()
                .unwrap_or(0) as u32,
            IndexFormat::U32 => data
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .filter(|&i| i != u32::MAX)
                .max()
                .unwrap_or(0),
        };
        if self.index_cache.len() > 4096 {
            self.index_cache.clear();
        }
        self.index_cache.insert(key, max);
        Ok(max)
    }

    fn indices(&self, id: ObjectId, format: IndexFormat, offset: u64, count: u32) -> R<Vec<u32>> {
        let b = self.buffer(id)?;
        let size = format.size();
        let end = offset.checked_add(count as u64 * size).ok_or("overflow")?;
        if end > b.size || !offset.is_multiple_of(size) {
            return err("index range out of bounds");
        }
        let data = &b.shadow[offset as usize..end as usize];
        Ok(match format {
            IndexFormat::U8 => data.iter().map(|&i| i as u32).collect(),
            IndexFormat::U16 => data
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes([c[0], c[1]]) as u32)
                .collect(),
            IndexFormat::U32 => data
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect(),
        })
    }

    fn draw(&mut self, gpu: &Gpu, d: &Draw) -> R<()> {
        if d.count == 0 || d.instances == 0 {
            return Ok(());
        }
        if d.instances > 1 << 24
            || d.first_instance > 1 << 30
            || d.buffers.len() > 16
            || d.textures.len() > 32
        {
            return err("draw too large");
        }
        let t = match self.target(d.framebuffer) {
            Ok(t) => t,
            // Incomplete framebuffers are a GL error the renderer reports.
            Err(_) => return Ok(()),
        };
        // Index handling and validation.
        let mut index: Option<(wgpu::Buffer, u64, wgpu::IndexFormat, u32)> = None;
        let mut first = d.first;
        let mut count = d.count;
        let fan_or_loop = matches!(d.state.topology, Topology::TriangleFan | Topology::LineLoop);
        match d.index {
            Some((id, format, offset)) => {
                let max = self.max_index(id, format, offset, d.count)?;
                self.check_vertex_range(d, Some(max as u64))?;
                if fan_or_loop || format == IndexFormat::U8 {
                    let src = self.indices(id, format, offset, d.count)?;
                    let list = expand_topology(d.state.topology, &src);
                    let bytes: Vec<u8> = list.iter().flat_map(|i| i.to_le_bytes()).collect();
                    count = list.len() as u32;
                    let (b, off) = self.arena_put(gpu, &bytes, 4);
                    index = Some((b, off, wgpu::IndexFormat::Uint32, count));
                } else {
                    let b = self.buffer(id)?.buffer.clone();
                    let f = if format == IndexFormat::U16 {
                        wgpu::IndexFormat::Uint16
                    } else {
                        wgpu::IndexFormat::Uint32
                    };
                    index = Some((b, offset, f, d.count));
                }
            }
            None => {
                let last = (d.first as u64)
                    .checked_add(d.count as u64 - 1)
                    .ok_or("overflow")?;
                if last > u32::MAX as u64 {
                    return err("vertex range overflow");
                }
                self.check_vertex_range(d, Some(last))?;
                if fan_or_loop {
                    let src: Vec<u32> = (d.first..d.first + d.count).collect();
                    let list = expand_topology(d.state.topology, &src);
                    let bytes: Vec<u8> = list.iter().flat_map(|i| i.to_le_bytes()).collect();
                    count = list.len() as u32;
                    first = 0;
                    let (b, off) = self.arena_put(gpu, &bytes, 4);
                    index = Some((b, off, wgpu::IndexFormat::Uint32, count));
                }
            }
        }
        if count == 0 {
            return Ok(());
        }
        // Viewport: clamp to the target and correct in the vertex shader.
        let (tw, th) = t.size;
        let [vx, vy, vw, vh] = d.viewport;
        if vw <= 0 || vh <= 0 {
            return Ok(());
        }
        let cx0 = vx.max(0).min(tw as i32);
        let cy0 = vy.max(0).min(th as i32);
        let cx1 = vx.saturating_add(vw).min(tw as i32).max(0);
        let cy1 = vy.saturating_add(vh).min(th as i32).max(0);
        if cx1 <= cx0 || cy1 <= cy0 {
            return Ok(());
        }
        let (cw, ch) = ((cx1 - cx0) as f32, (cy1 - cy0) as f32);
        let (gw, gh) = (vw as f32, vh as f32);
        let vp: [f32; 4] = [
            gw / cw,
            -gh / ch,
            (gw + 2.0 * (vx - cx0) as f32) / cw - 1.0,
            1.0 - (gh + 2.0 * (vy - cy0) as f32) / ch,
        ];
        let scissor = match clip_rect(d.scissor, t.size) {
            Some(s) => s,
            None => return Ok(()),
        };
        // Program and uniforms.
        let (samplers, mut vs_data, fs_data, vs_size, fs_size) = match self.objects.get(&d.program)
        {
            Some(Obj::Program(p)) => (
                p.samplers.clone(),
                p.vs_data.clone(),
                p.fs_data.clone(),
                p.vs_size,
                p.fs_size,
            ),
            _ => return err("not a program"),
        };
        for (i, f) in vp.iter().enumerate() {
            vs_data[i * 4..i * 4 + 4].copy_from_slice(&f.to_le_bytes());
        }
        let (vs_mod, fs_mod) = match (
            self.objects.get(&d.vertex_module),
            self.objects.get(&d.fragment_module),
        ) {
            (Some(Obj::Module(v, Stage::Vertex)), Some(Obj::Module(f, Stage::Fragment))) => {
                (v.clone(), f.clone())
            }
            _ => return err("invalid shader modules"),
        };
        // Textures.
        if d.textures.len() != samplers.len() {
            return err("texture bindings do not match the program");
        }
        let mut bindings: Vec<(wgpu::TextureView, wgpu::Sampler, SampleKind, TexDim)> = Vec::new();
        for (tb, sb) in d.textures.iter().zip(&samplers) {
            if tb.binding != sb.binding {
                return err("texture binding mismatch");
            }
            let want_dim = match sb.ty.dim {
                SamplerDim::D2 => TexDim::D2,
                SamplerDim::Cube => TexDim::Cube,
                SamplerDim::D3 => TexDim::D3,
                SamplerDim::D2Array => TexDim::D2Array,
            };
            let want_kind = if sb.ty.shadow {
                SampleKind::Depth
            } else {
                match sb.ty.kind {
                    Scalar::Int => SampleKind::Sint,
                    Scalar::Uint => SampleKind::Uint,
                    _ => SampleKind::Filterable,
                }
            };
            let tex = tb.texture.and_then(|id| self.texture(id).ok()).filter(|x| {
                x.desc.dim == want_dim && !t.textures.contains(&tb.texture.unwrap_or(0))
            });
            let resolved = tex.and_then(|x| {
                let kind = match x.desc.format.integer() {
                    Some(true) => SampleKind::Sint,
                    Some(false) => SampleKind::Uint,
                    None if x.desc.format.has_depth() => SampleKind::Depth,
                    None if x.desc.format.is_float32()
                        && !gpu
                            .device
                            .features()
                            .contains(wgpu::Features::FLOAT32_FILTERABLE) =>
                    {
                        SampleKind::Unfilterable
                    }
                    None => SampleKind::Filterable,
                };
                let compatible = match want_kind {
                    SampleKind::Filterable => {
                        matches!(kind, SampleKind::Filterable | SampleKind::Unfilterable)
                    }
                    k => k == kind,
                };
                compatible.then(|| (x.view.clone(), kind))
            });
            let (view, kind) = match resolved {
                Some(v) => v,
                None => {
                    let k = if want_kind == SampleKind::Filterable {
                        SampleKind::Filterable
                    } else {
                        want_kind
                    };
                    (self.dummy(gpu, want_dim, k), k)
                }
            };
            let filtering = kind == SampleKind::Filterable;
            let mut sd = tb.sampler;
            if !sb.ty.shadow {
                sd.compare = None;
            } else if sd.compare.is_none() {
                sd.compare = Some(Compare::LessEqual);
            }
            let sampler = self.sampler(gpu, sd, filtering || kind == SampleKind::Depth);
            bindings.push((view, sampler, kind, want_dim));
        }
        // Layouts.
        let layout_key = {
            let mut h = DefaultHasher::new();
            (vs_size, fs_size).hash(&mut h);
            for ((_, _, k, dim), sb) in bindings.iter().zip(&samplers) {
                (k, dim, sb.ty.shadow).hash(&mut h);
            }
            h.finish()
        };
        self.layouts.entry(layout_key).or_insert_with(|| {
            let mut entries = vec![wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(vs_size as u64),
                },
                count: None,
            }];
            if fs_size > 0 {
                entries.push(wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: true,
                        min_binding_size: wgpu::BufferSize::new(fs_size as u64),
                    },
                    count: None,
                });
            }
            for ((_, _, kind, dim), sb) in bindings.iter().zip(&samplers) {
                let view_dimension = match dim {
                    TexDim::D2 => wgpu::TextureViewDimension::D2,
                    TexDim::Cube => wgpu::TextureViewDimension::Cube,
                    TexDim::D3 => wgpu::TextureViewDimension::D3,
                    TexDim::D2Array => wgpu::TextureViewDimension::D2Array,
                };
                let sample_type = match kind {
                    SampleKind::Filterable => wgpu::TextureSampleType::Float { filterable: true },
                    SampleKind::Unfilterable => {
                        wgpu::TextureSampleType::Float { filterable: false }
                    }
                    SampleKind::Sint => wgpu::TextureSampleType::Sint,
                    SampleKind::Uint => wgpu::TextureSampleType::Uint,
                    SampleKind::Depth => wgpu::TextureSampleType::Depth,
                };
                entries.push(wgpu::BindGroupLayoutEntry {
                    binding: sb.binding,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type,
                        view_dimension,
                        multisampled: false,
                    },
                    count: None,
                });
                let st = if sb.ty.shadow {
                    wgpu::SamplerBindingType::Comparison
                } else if *kind == SampleKind::Filterable {
                    wgpu::SamplerBindingType::Filtering
                } else {
                    wgpu::SamplerBindingType::NonFiltering
                };
                entries.push(wgpu::BindGroupLayoutEntry {
                    binding: sb.binding + 1,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Sampler(st),
                    count: None,
                });
            }
            let bgl = gpu
                .device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("webgl"),
                    entries: &entries,
                });
            let pl = gpu
                .device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("webgl"),
                    bind_group_layouts: &[Some(&bgl)],
                    immediate_size: 0,
                });
            (bgl, pl)
        });
        let (bgl, pl) = self.layouts.get(&layout_key).cloned().expect("inserted");
        // Pipeline.
        let color_formats: Vec<Option<TexFormat>> =
            t.colors.iter().map(|c| c.as_ref().map(|x| x.2)).collect();
        let depth_format = t.depth.as_ref().map(|d| d.1);
        let pkey = {
            let mut h = DefaultHasher::new();
            (
                d.vertex_module,
                d.fragment_module,
                layout_key,
                d.state,
                &color_formats,
                depth_format,
                t.samples,
                d.draw_buffers,
            )
                .hash(&mut h);
            for vb in &d.buffers {
                (
                    vb.stride,
                    vb.per_instance,
                    &vb.attributes,
                    matches!(vb.source, VertexSource::Constant(_)),
                )
                    .hash(&mut h);
            }
            (
                index.is_some(),
                index.as_ref().map(|i| i.2 == wgpu::IndexFormat::Uint16),
            )
                .hash(&mut h);
            h.finish()
        };
        if !self.pipelines.contains_key(&pkey) {
            let p = self.create_pipeline(
                gpu,
                d,
                &pl,
                &vs_mod,
                &fs_mod,
                &color_formats,
                depth_format,
                t.samples,
                index.as_ref().map(|i| i.2),
            )?;
            if self.pipelines.len() > 2048 {
                self.pipelines.clear();
            }
            self.pipelines.insert(pkey, p);
        }
        let pipeline = self.pipelines.get(&pkey).cloned().expect("inserted");
        // Uniform blocks and generic attributes in the arena.
        let (vbuf, voff) = self.arena_put(gpu, &vs_data, UNIFORM_ALIGN);
        let fs_alloc = if fs_size > 0 {
            Some(self.arena_put(gpu, &fs_data, UNIFORM_ALIGN))
        } else {
            None
        };
        let mut consts = Vec::new();
        for vb in &d.buffers {
            if let VertexSource::Constant(v) = &vb.source {
                let bytes: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
                consts.push(Some(self.arena_put(gpu, &bytes, 16)));
            } else {
                consts.push(None);
            }
        }
        // Bind group.
        let mut entries = vec![wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer: &vbuf,
                offset: 0,
                size: wgpu::BufferSize::new(vs_size as u64),
            }),
        }];
        let fbuf = fs_alloc.as_ref().map(|(b, _)| b.clone());
        if let Some(fb) = &fbuf {
            entries.push(wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: fb,
                    offset: 0,
                    size: wgpu::BufferSize::new(fs_size as u64),
                }),
            });
        }
        for ((view, sampler, _, _), sb) in bindings.iter().zip(&samplers) {
            entries.push(wgpu::BindGroupEntry {
                binding: sb.binding,
                resource: wgpu::BindingResource::TextureView(view),
            });
            entries.push(wgpu::BindGroupEntry {
                binding: sb.binding + 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            });
        }
        let bind = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("webgl"),
            layout: &bgl,
            entries: &entries,
        });
        let mut offsets = vec![voff as u32];
        if let Some((_, o)) = fs_alloc {
            offsets.push(o as u32);
        }
        // Record.
        let vbufs: Vec<(wgpu::Buffer, u64)> = d
            .buffers
            .iter()
            .zip(&consts)
            .map(|(vb, c)| match (&vb.source, c) {
                (VertexSource::Buffer(id), _) => Ok((self.buffer(*id)?.buffer.clone(), vb.offset)),
                (VertexSource::Constant(_), Some((b, o))) => Ok((b.clone(), *o)),
                _ => err("constant"),
            })
            .collect::<R<_>>()?;
        self.ensure_pass(gpu, d.framebuffer, &t);
        let pass = &mut self.pass.as_mut().expect("open").pass;
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bind, &offsets);
        for (i, (b, off)) in vbufs.iter().enumerate() {
            pass.set_vertex_buffer(i as u32, b.slice(*off..));
        }
        let [dn, df] = d.depth_range;
        pass.set_viewport(
            cx0 as f32,
            cy0 as f32,
            cw,
            ch,
            dn.clamp(0.0, 1.0),
            df.clamp(0.0, 1.0).max(dn.clamp(0.0, 1.0)),
        );
        pass.set_scissor_rect(scissor[0], scissor[1], scissor[2], scissor[3]);
        pass.set_stencil_reference(d.stencil_ref & 0xff);
        let [r, g, b, a] = d.blend_color;
        pass.set_blend_constant(wgpu::Color {
            r: r as f64,
            g: g as f64,
            b: b as f64,
            a: a as f64,
        });
        match index {
            Some((buf, off, format, n)) => {
                pass.set_index_buffer(buf.slice(off..), format);
                pass.draw_indexed(0..n, 0, d.first_instance..d.first_instance + d.instances);
            }
            None => pass.draw(
                first..first + count,
                d.first_instance..d.first_instance + d.instances,
            ),
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn create_pipeline(
        &self,
        gpu: &Gpu,
        d: &Draw,
        layout: &wgpu::PipelineLayout,
        vs: &wgpu::ShaderModule,
        fs: &wgpu::ShaderModule,
        colors: &[Option<TexFormat>],
        depth: Option<TexFormat>,
        samples: u32,
        index_format: Option<wgpu::IndexFormat>,
    ) -> R<wgpu::RenderPipeline> {
        let s = &d.state;
        let topology = match s.topology {
            Topology::Points => wgpu::PrimitiveTopology::PointList,
            Topology::Lines | Topology::LineLoop => wgpu::PrimitiveTopology::LineList,
            Topology::LineStrip => wgpu::PrimitiveTopology::LineStrip,
            Topology::Triangles | Topology::TriangleFan => wgpu::PrimitiveTopology::TriangleList,
            Topology::TriangleStrip => wgpu::PrimitiveTopology::TriangleStrip,
        };
        let strip = matches!(
            topology,
            wgpu::PrimitiveTopology::LineStrip | wgpu::PrimitiveTopology::TriangleStrip
        );
        let triangles = matches!(
            topology,
            wgpu::PrimitiveTopology::TriangleList | wgpu::PrimitiveTopology::TriangleStrip
        );
        let attrs: Vec<Vec<wgpu::VertexAttribute>> = d
            .buffers
            .iter()
            .map(|vb| {
                vb.attributes
                    .iter()
                    .map(|a| wgpu::VertexAttribute {
                        format: vertex_format(a.format),
                        offset: a.offset as u64,
                        shader_location: a.location,
                    })
                    .collect()
            })
            .collect();
        let buffers: Vec<Option<wgpu::VertexBufferLayout<'_>>> = d
            .buffers
            .iter()
            .zip(&attrs)
            .map(|(vb, a)| {
                Some(wgpu::VertexBufferLayout {
                    array_stride: vb.stride as u64,
                    step_mode: if vb.per_instance {
                        wgpu::VertexStepMode::Instance
                    } else {
                        wgpu::VertexStepMode::Vertex
                    },
                    attributes: a,
                })
            })
            .collect();
        let float_blendable = gpu
            .device
            .features()
            .contains(wgpu::Features::FLOAT32_BLENDABLE);
        let targets: Vec<Option<wgpu::ColorTargetState>> = colors
            .iter()
            .enumerate()
            .map(|(i, c)| {
                c.map(|f| {
                    let blendable = f.integer().is_none() && (!f.is_float32() || float_blendable);
                    let mut mask = wgpu::ColorWrites::empty();
                    if d.draw_buffers & (1 << i) != 0 {
                        for (k, m) in s.color_mask.iter().enumerate() {
                            if *m {
                                mask |= wgpu::ColorWrites::from_bits_truncate(1 << k);
                            }
                        }
                    }
                    if d.framebuffer.is_none() && !self.attrs.alpha {
                        mask.remove(wgpu::ColorWrites::ALPHA);
                    }
                    wgpu::ColorTargetState {
                        format: wgpu_format(f),
                        blend: s
                            .blend
                            .filter(|_| blendable)
                            .map(|(c, a)| wgpu::BlendState {
                                color: blend_component(c),
                                alpha: blend_component(a),
                            }),
                        write_mask: mask,
                    }
                })
            })
            .collect();
        let depth_stencil = depth.map(|f| {
            let (cmp, write) = match s.depth {
                Some((c, w)) if f.has_depth() => (compare(c), w),
                _ => (wgpu::CompareFunction::Always, false),
            };
            let stencil = match s.stencil {
                Some((front, back, read, write)) if f.has_stencil() => {
                    let face = |x: StencilFace| wgpu::StencilFaceState {
                        compare: compare(x.compare),
                        fail_op: stencil_op(x.fail),
                        depth_fail_op: stencil_op(x.depth_fail),
                        pass_op: stencil_op(x.pass),
                    };
                    // The Y flip swaps the winding, hence front/back.
                    wgpu::StencilState {
                        front: face(front),
                        back: face(back),
                        read_mask: read as u32,
                        write_mask: write as u32,
                    }
                }
                _ => wgpu::StencilState::default(),
            };
            let bias = match s.polygon_offset {
                Some((factor, units)) if triangles => wgpu::DepthBiasState {
                    constant: units,
                    slope_scale: f32::from_bits(factor),
                    clamp: 0.0,
                },
                _ => wgpu::DepthBiasState::default(),
            };
            wgpu::DepthStencilState {
                format: wgpu_format(f),
                depth_write_enabled: Some(write),
                depth_compare: Some(cmp),
                stencil,
                bias,
            }
        });
        Ok(gpu
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("webgl"),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module: vs,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &buffers,
                },
                primitive: wgpu::PrimitiveState {
                    topology,
                    strip_index_format: if strip { index_format } else { None },
                    // The vertex shader flips Y, which flips the winding.
                    front_face: if s.front_ccw {
                        wgpu::FrontFace::Cw
                    } else {
                        wgpu::FrontFace::Ccw
                    },
                    cull_mode: if triangles {
                        match s.cull_front {
                            Some(true) => Some(wgpu::Face::Front),
                            Some(false) => Some(wgpu::Face::Back),
                            None => None,
                        }
                    } else {
                        None
                    },
                    unclipped_depth: false,
                    polygon_mode: wgpu::PolygonMode::Fill,
                    conservative: false,
                },
                depth_stencil,
                multisample: wgpu::MultisampleState {
                    count: samples,
                    mask: !0,
                    alpha_to_coverage_enabled: s.alpha_to_coverage && samples > 1,
                },
                fragment: Some(wgpu::FragmentState {
                    module: fs,
                    entry_point: Some("fs_main"),
                    compilation_options: Default::default(),
                    targets: &targets,
                }),
                multiview_mask: None,
                cache: None,
            }))
    }

    #[allow(clippy::too_many_arguments)]
    fn blit_framebuffer(
        &mut self,
        gpu: &Gpu,
        blit: &mut Blit,
        read: Option<ObjectId>,
        draw: Option<ObjectId>,
        src: [i32; 4],
        dst: [i32; 4],
        linear: bool,
    ) -> R<()> {
        let (Ok(rt), Ok(dt)) = (self.target(read), self.target(draw)) else {
            return Ok(());
        };
        self.prepare_default(gpu, read);
        self.prepare_default(gpu, draw);
        self.end_pass();
        let (Some(Some(r)), Some(Some(dcol))) = (rt.colors.first(), dt.colors.first()) else {
            return Ok(());
        };
        let [sx0, sy0, sx1, sy1] = src.map(i64::from);
        let [dx0, dy0, dx1, dy1] = dst.map(i64::from);
        let same_size =
            (sx1 - sx0) == (dx1 - dx0) && (sy1 - sy0) == (dy1 - dy0) && sx1 > sx0 && sy1 > sy0;
        // Multisampled → single-sampled resolve of the whole image.
        if rt.samples > 1 && dt.samples == 1 {
            if !same_size || rt.size != dt.size || r.2 != dcol.2 {
                return Ok(());
            }
            let target = dcol.1.clone().unwrap_or_else(|| dcol.0.clone());
            let enc = self
                .encoder
                .get_or_insert_with(|| gpu.device.create_command_encoder(&Default::default()));
            let _ = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("webgl resolve"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &r.0,
                    depth_slice: None,
                    resolve_target: Some(&target),
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            return Ok(());
        }
        if rt.samples > 1 || dt.samples > 1 {
            return Ok(());
        }
        // Single-sampled: sample the source into the destination rectangle.
        let (src_tex, level, layer) = match read {
            None => (self.color.clone(), 0, 0),
            Some(_) => self.color_texture(read)?,
        };
        if r.2 != TexFormat::Rgba8 && r.2 != dcol.2 {
            return Ok(());
        }
        let src_view = src_tex.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2),
            base_mip_level: level,
            mip_level_count: Some(1),
            base_array_layer: layer,
            array_layer_count: Some(1),
            ..Default::default()
        });
        if same_size
            && sx0 == 0
            && sy0 == 0
            && dx0 == 0
            && dy0 == 0
            && (sx1 as u32, sy1 as u32) == rt.size
            && rt.size == dt.size
            && r.2 == dcol.2
        {
            let (dst_tex, dl, dlayer) = self.color_texture(draw)?;
            self.encoder(gpu).copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &src_tex,
                    mip_level: level,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: 0,
                        z: layer,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyTextureInfo {
                    texture: &dst_tex,
                    mip_level: dl,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: 0,
                        z: dlayer,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: rt.size.0,
                    height: rt.size.1,
                    depth_or_array_layers: 1,
                },
            );
            return Ok(());
        }
        if (sx0, sy0) != (0, 0) || (sx1 as u32, sy1 as u32) != rt.size {
            // Sub-rectangle sources would need texture-coordinate offsets.
            return Ok(());
        }
        let dview = dcol.1.clone().unwrap_or_else(|| dcol.0.clone());
        let (w, h) = ((dx1 - dx0) as f32, (dy1 - dy0) as f32);
        if w <= 0.0 || h <= 0.0 {
            return Ok(());
        }
        let enc = self
            .encoder
            .get_or_insert_with(|| gpu.device.create_command_encoder(&Default::default()));
        blit.run(
            &gpu.device,
            enc,
            &src_view,
            &dview,
            wgpu_format(dcol.2),
            true,
            BlitMode::Copy,
            linear,
            Some([dx0 as f32, dy0 as f32, w, h]),
        );
        Ok(())
    }

    fn present(&mut self, gpu: &Gpu, blit: &mut Blit) -> R<()> {
        self.prepare_default(gpu, None);
        self.end_pass();
        let mode = if !self.attrs.alpha {
            BlitMode::Opaque
        } else if self.attrs.premultiplied_alpha {
            BlitMode::Copy
        } else {
            BlitMode::Premultiply
        };
        let dst = self.surface.create_view(&Default::default());
        let src = self.color_view.clone();
        let enc = self
            .encoder
            .get_or_insert_with(|| gpu.device.create_command_encoder(&Default::default()));
        blit.run(
            &gpu.device,
            enc,
            &src,
            &dst,
            wgpu::TextureFormat::Rgba8Unorm,
            true,
            mode,
            false,
            None,
        );
        self.flush(gpu);
        if !self.attrs.preserve_drawing_buffer {
            self.clear_pending = true;
        }
        self.generation += 1;
        self.presented = true;
        Ok(())
    }

    pub(crate) fn readback(
        &mut self,
        gpu: &Gpu,
        _blit: &mut Blit,
        id: u64,
        read: Read,
    ) -> R<FromGl> {
        match read {
            Read::Buffer {
                buffer,
                offset,
                size,
            } => {
                let b = self.buffer(buffer)?;
                let end = offset.checked_add(size).ok_or("overflow")?;
                if end > b.size {
                    return err("getBufferSubData out of range");
                }
                Ok(FromGl::BufferData {
                    id,
                    data: b.shadow[offset as usize..end as usize].to_vec(),
                })
            }
            Read::Presented => {
                self.flush(gpu);
                let (w, h) = (self.width, self.height);
                let data = self.read_texture(gpu, &self.surface.clone(), 0, 0, 0, 0, w, h, 4)?;
                // The surface is top-down; return GL order.
                let row = (w * 4) as usize;
                let mut out = Vec::with_capacity(data.len());
                for r in (0..h as usize).rev() {
                    out.extend_from_slice(&data[r * row..(r + 1) * row]);
                }
                Ok(FromGl::Pixels {
                    id,
                    format: TexFormat::Rgba8,
                    width: w,
                    height: h,
                    data: out,
                })
            }
            Read::Pixels {
                framebuffer,
                attachment,
                x,
                y,
                width,
                height,
            } => {
                self.prepare_default(gpu, framebuffer);
                self.flush(gpu);
                let t = self.target(framebuffer)?;
                let Some(Some((_, _, format))) = t.colors.get(attachment as usize) else {
                    return err("no color attachment to read");
                };
                let format = *format;
                if t.samples > 1 && framebuffer.is_some() {
                    return err("cannot read a multisampled framebuffer");
                }
                let (tex, level, layer) = if attachment == 0 {
                    self.color_texture(framebuffer)?
                } else {
                    return err("readBuffer > 0 is not supported");
                };
                let (tw, th) = t.size;
                let (x1, y1) = (
                    (x.saturating_add(width)).min(tw),
                    (y.saturating_add(height)).min(th),
                );
                if x >= x1 || y >= y1 {
                    return Ok(FromGl::Pixels {
                        id,
                        format,
                        width: 0,
                        height: 0,
                        data: Vec::new(),
                    });
                }
                let (w, h) = (x1 - x, y1 - y);
                let data = self.read_texture(
                    gpu,
                    &tex,
                    level,
                    layer,
                    x,
                    y,
                    w,
                    h,
                    format.bytes_per_texel(),
                )?;
                Ok(FromGl::Pixels {
                    id,
                    format,
                    width: w,
                    height: h,
                    data,
                })
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn read_texture(
        &self,
        gpu: &Gpu,
        tex: &wgpu::Texture,
        level: u32,
        layer: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        bpt: u32,
    ) -> R<Vec<u8>> {
        let row = w as u64 * bpt as u64;
        let padded = row.div_ceil(256) * 256;
        let buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("webgl readback"),
            size: padded * h as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = gpu.device.create_command_encoder(&Default::default());
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: tex,
                mip_level: level,
                origin: wgpu::Origin3d { x, y, z: layer },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded as u32),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        let index = gpu.queue.submit([enc.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        buf.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        gpu.device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(index),
                timeout: Some(READBACK_TIMEOUT),
            })
            .map_err(|e| format!("readback wait: {e}"))?;
        match rx.recv_timeout(READBACK_TIMEOUT) {
            Ok(Ok(())) => {}
            _ => return err("readback failed"),
        }
        let mapped = buf
            .slice(..)
            .get_mapped_range()
            .map_err(|e| format!("readback map: {e:?}"))?;
        let mut out = Vec::with_capacity((row * h as u64) as usize);
        for r in 0..h as u64 {
            let s = (r * padded) as usize;
            out.extend_from_slice(&mapped[s..s + row as usize]);
        }
        drop(mapped);
        buf.unmap();
        Ok(out)
    }
}

fn texture_bytes(d: &TextureDesc) -> u64 {
    let base = d.width as u64
        * d.height as u64
        * d.depth as u64
        * d.format.bytes_per_texel() as u64
        * d.samples.max(1) as u64;
    // A full mip chain adds a third.
    if d.levels > 1 { base + base / 3 } else { base }
}

/// Clips a GL scissor rectangle to the target; `None` when empty.
fn clip_rect(s: Option<[i32; 4]>, (tw, th): (u32, u32)) -> Option<[u32; 4]> {
    let [x, y, w, h] = s.unwrap_or([0, 0, tw as i32, th as i32]);
    let x0 = x.clamp(0, tw as i32);
    let y0 = y.clamp(0, th as i32);
    let x1 = x.saturating_add(w.max(0)).clamp(0, tw as i32);
    let y1 = y.saturating_add(h.max(0)).clamp(0, th as i32);
    (x1 > x0 && y1 > y0).then(|| [x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32])
}

/// Converts fans and loops to lists; other topologies pass through.
fn expand_topology(t: Topology, idx: &[u32]) -> Vec<u32> {
    match t {
        Topology::TriangleFan => {
            let mut out = Vec::with_capacity(idx.len().saturating_sub(2) * 3);
            for i in 1..idx.len().saturating_sub(1) {
                out.extend_from_slice(&[idx[0], idx[i], idx[i + 1]]);
            }
            out
        }
        Topology::LineLoop => {
            if idx.len() < 2 {
                return Vec::new();
            }
            let mut out = Vec::with_capacity(idx.len() * 2);
            for i in 0..idx.len() {
                out.extend_from_slice(&[idx[i], idx[(i + 1) % idx.len()]]);
            }
            out
        }
        _ => idx.to_vec(),
    }
}
