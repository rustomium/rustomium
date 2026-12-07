//! Messages between the renderer and the GL service.
//!
//! Commands are *resolved*: a [`Draw`] carries the complete pipeline state,
//! vertex layout, bindings and target, so the service keeps resource
//! tables but no GL state machine. Object handles ([`ObjectId`]) are
//! chosen by the renderer per context; the service checks every handle
//! against that context's table and its kind. Any command the service
//! rejects loses the context (`FromGl::Lost`), never the renderer: an
//! honest renderer with a GL corner-case bug must not be killed.

use serde::{Deserialize, Serialize};

use crate::glsl::{SamplerBinding, Stage};

/// A context of one renderer link (chosen by the renderer).
pub type ContextId = u32;
/// A buffer, texture, renderbuffer, framebuffer, program or shader module
/// handle within a context (chosen by the renderer, never 0).
pub type ObjectId = u32;

/// Largest drawing buffer side (Chrome caps canvases similarly).
pub const MAX_DRAWING_BUFFER_SIDE: u32 = 4096;
/// GPU memory a context may allocate (buffers, textures, renderbuffers).
pub const MAX_CONTEXT_MEMORY: u64 = 512 << 20;
/// Objects per context.
pub const MAX_OBJECTS: usize = 16_384;
/// Largest single buffer.
pub const MAX_BUFFER_SIZE: u64 = 256 << 20;
/// Largest translated shader accepted by the service.
pub const MAX_WGSL_LEN: usize = 1 << 20;
/// Contexts per renderer link.
pub const MAX_CONTEXTS: usize = 16;

/// `getContextAttributes()` values that matter to the service.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextAttrs {
    pub alpha: bool,
    pub depth: bool,
    pub stencil: bool,
    pub antialias: bool,
    pub premultiplied_alpha: bool,
    pub preserve_drawing_buffer: bool,
}

impl Default for ContextAttrs {
    fn default() -> Self {
        ContextAttrs {
            alpha: true,
            depth: true,
            stencil: false,
            antialias: true,
            premultiplied_alpha: true,
            preserve_drawing_buffer: false,
        }
    }
}

/// Limits reported to the page (bucketed, not raw adapter values).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    pub max_texture_size: u32,
    pub max_cube_map_texture_size: u32,
    pub max_3d_texture_size: u32,
    pub max_array_texture_layers: u32,
    pub max_renderbuffer_size: u32,
    pub max_viewport_dims: [u32; 2],
    pub max_vertex_attribs: u32,
    pub max_samples: u32,
    pub float_filterable: bool,
    pub float_blendable: bool,
    pub anisotropy: bool,
    pub bc_compression: bool,
}

/// Renderer → service.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ToGl {
    /// Creates a context with a drawing buffer of `size`.
    Create {
        context: ContextId,
        attrs: ContextAttrs,
        size: (u32, u32),
        webgl2: bool,
    },
    /// Commands for one context, in order.
    Batch {
        context: ContextId,
        commands: Vec<Command>,
    },
    /// Reads pixels after executing everything before it.
    Readback {
        context: ContextId,
        id: u64,
        read: Read,
    },
    /// Drops the context and its surface.
    Destroy { context: ContextId },
}

/// Service → renderer.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum FromGl {
    Created {
        context: ContextId,
        surface: u64,
        limits: Limits,
    },
    CreateFailed {
        context: ContextId,
        reason: String,
    },
    /// Rows bottom-up (GL order), tightly packed in the source format;
    /// empty when the read failed.
    Pixels {
        id: u64,
        format: TexFormat,
        width: u32,
        height: u32,
        data: Vec<u8>,
    },
    /// Buffer contents for `getBufferSubData`.
    BufferData {
        id: u64,
        data: Vec<u8>,
    },
    Lost {
        context: ContextId,
        reason: String,
    },
}

/// What a readback reads.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Read {
    /// A rectangle of a framebuffer's color attachment `attachment`
    /// (`None` = the default framebuffer).
    Pixels {
        framebuffer: Option<ObjectId>,
        attachment: u8,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
    /// The last presented image (for `toDataURL` after compositing).
    Presented,
    /// A range of a buffer (WebGL 2 `getBufferSubData`).
    Buffer {
        buffer: ObjectId,
        offset: u64,
        size: u64,
    },
}

/// Texture storage formats (wgpu formats the service allocates).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TexFormat {
    Rgba8,
    Rgba8Srgb,
    R8,
    Rg8,
    R16F,
    Rg16F,
    Rgba16F,
    R32F,
    Rg32F,
    Rgba32F,
    Rg11b10F,
    Rgb10a2,
    R8I,
    R8U,
    R16I,
    R16U,
    R32I,
    R32U,
    Rg8I,
    Rg8U,
    Rg16I,
    Rg16U,
    Rg32I,
    Rg32U,
    Rgba8I,
    Rgba8U,
    Rgba16I,
    Rgba16U,
    Rgba32I,
    Rgba32U,
    Depth16,
    Depth24,
    Depth32F,
    Depth24Stencil8,
    Depth32FStencil8,
    Stencil8,
}

impl TexFormat {
    /// Bytes per texel of the upload/readback layout.
    pub fn bytes_per_texel(self) -> u32 {
        use TexFormat::*;
        match self {
            R8 | R8I | R8U | Stencil8 => 1,
            Rg8 | R16F | R16I | R16U | Rg8I | Rg8U | Depth16 => 2,
            Rgba8 | Rgba8Srgb | Rg16F | R32F | Rg11b10F | Rgb10a2 | R32I | R32U | Rg16I | Rg16U
            | Rgba8I | Rgba8U | Depth24 | Depth32F | Depth24Stencil8 => 4,
            Rgba16F | Rg32F | Rg32I | Rg32U | Rgba16I | Rgba16U | Depth32FStencil8 => 8,
            Rgba32F | Rgba32I | Rgba32U => 16,
        }
    }
    pub fn is_depth_or_stencil(self) -> bool {
        matches!(
            self,
            TexFormat::Depth16
                | TexFormat::Depth24
                | TexFormat::Depth32F
                | TexFormat::Depth24Stencil8
                | TexFormat::Depth32FStencil8
                | TexFormat::Stencil8
        )
    }
    pub fn has_stencil(self) -> bool {
        matches!(
            self,
            TexFormat::Depth24Stencil8 | TexFormat::Depth32FStencil8 | TexFormat::Stencil8
        )
    }
    pub fn has_depth(self) -> bool {
        self.is_depth_or_stencil() && self != TexFormat::Stencil8
    }
    /// Integer formats (sampled as `i32`/`u32`, not filterable).
    pub fn integer(self) -> Option<bool> {
        use TexFormat::*;
        match self {
            R8I | R16I | R32I | Rg8I | Rg16I | Rg32I | Rgba8I | Rgba16I | Rgba32I => Some(true),
            R8U | R16U | R32U | Rg8U | Rg16U | Rg32U | Rgba8U | Rgba16U | Rgba32U => Some(false),
            _ => None,
        }
    }
    /// Float formats that need `FLOAT32_FILTERABLE` to be filtered.
    pub fn is_float32(self) -> bool {
        matches!(
            self,
            TexFormat::R32F | TexFormat::Rg32F | TexFormat::Rgba32F
        )
    }
}

/// Texture dimensionality.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TexDim {
    D2,
    Cube,
    D3,
    D2Array,
}

/// A texture allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TextureDesc {
    pub dim: TexDim,
    pub format: TexFormat,
    pub width: u32,
    pub height: u32,
    /// Depth (3D) or layers (2D array); 1 for 2D, 6 for cube maps.
    pub depth: u32,
    pub levels: u32,
    /// Sample count (renderbuffers only; textures are 1).
    pub samples: u32,
}

/// Sampler state (texture parameters or a WebGL 2 sampler object).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SamplerDesc {
    pub wrap: [Wrap; 3],
    pub mag_linear: bool,
    pub min_linear: bool,
    /// Mipmap filter: None = no mipmaps (`NEAREST`/`LINEAR` min filters).
    pub mip: Option<bool>,
    pub min_lod: u16,
    pub max_lod: u16,
    /// `TEXTURE_MAX_ANISOTROPY_EXT`, 1–16.
    pub anisotropy: u8,
    /// Depth comparison for shadow samplers.
    pub compare: Option<Compare>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Wrap {
    Repeat,
    Clamp,
    Mirror,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Compare {
    Never,
    Less,
    Equal,
    LessEqual,
    Greater,
    NotEqual,
    GreaterEqual,
    Always,
}

/// One framebuffer attachment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Attachment {
    /// A texture level and face/layer.
    Texture {
        texture: ObjectId,
        level: u32,
        layer: u32,
    },
    Renderbuffer(ObjectId),
}

/// Vertex attribute formats (subset of `wgpu::VertexFormat`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VertexFormat {
    Float32,
    Float32x2,
    Float32x3,
    Float32x4,
    Float16x2,
    Float16x4,
    Unorm8x2,
    Unorm8x4,
    Snorm8x2,
    Snorm8x4,
    Uint8x2,
    Uint8x4,
    Sint8x2,
    Sint8x4,
    Unorm16x2,
    Unorm16x4,
    Snorm16x2,
    Snorm16x4,
    Uint16x2,
    Uint16x4,
    Sint16x2,
    Sint16x4,
    Uint32,
    Uint32x2,
    Uint32x3,
    Uint32x4,
    Sint32,
    Sint32x2,
    Sint32x3,
    Sint32x4,
    Unorm8,
    Snorm8,
    Uint8,
    Sint8,
    Unorm16,
    Snorm16,
    Uint16,
    Sint16,
    Float16,
}

impl VertexFormat {
    pub fn size(self) -> u32 {
        use VertexFormat::*;
        match self {
            Unorm8 | Snorm8 | Uint8 | Sint8 => 1,
            Unorm8x2 | Snorm8x2 | Uint8x2 | Sint8x2 | Unorm16 | Snorm16 | Uint16 | Sint16
            | Float16 => 2,
            Float32 | Float16x2 | Unorm8x4 | Snorm8x4 | Uint8x4 | Sint8x4 | Unorm16x2
            | Snorm16x2 | Uint16x2 | Sint16x2 | Uint32 | Sint32 => 4,
            Float32x2 | Float16x4 | Unorm16x4 | Snorm16x4 | Uint16x4 | Sint16x4 | Uint32x2
            | Sint32x2 => 8,
            Float32x3 | Uint32x3 | Sint32x3 => 12,
            Float32x4 | Uint32x4 | Sint32x4 => 16,
        }
    }
}

/// A vertex buffer slot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VertexBuffer {
    pub source: VertexSource,
    /// Byte offset of the slot in the buffer.
    pub offset: u64,
    /// Multiple of 4; 0 = every vertex reads the same data.
    pub stride: u32,
    pub per_instance: bool,
    pub attributes: Vec<VertexAttribute>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum VertexSource {
    Buffer(ObjectId),
    /// A generic attribute value (`vertexAttrib4f` and friends), 16 bytes.
    Constant([u32; 4]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VertexAttribute {
    pub location: u32,
    pub format: VertexFormat,
    /// Offset within the slot's stride.
    pub offset: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IndexFormat {
    U8,
    U16,
    U32,
}

impl IndexFormat {
    pub fn size(self) -> u64 {
        match self {
            IndexFormat::U8 => 1,
            IndexFormat::U16 => 2,
            IndexFormat::U32 => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Topology {
    Points,
    Lines,
    LineLoop,
    LineStrip,
    Triangles,
    TriangleStrip,
    TriangleFan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BlendFactor {
    Zero,
    One,
    Src,
    OneMinusSrc,
    Dst,
    OneMinusDst,
    SrcAlpha,
    OneMinusSrcAlpha,
    DstAlpha,
    OneMinusDstAlpha,
    Constant,
    OneMinusConstant,
    ConstantAlpha,
    OneMinusConstantAlpha,
    SrcAlphaSaturated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BlendOp {
    Add,
    Subtract,
    ReverseSubtract,
    Min,
    Max,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BlendComponent {
    pub src: BlendFactor,
    pub dst: BlendFactor,
    pub op: BlendOp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StencilOp {
    Keep,
    Zero,
    Replace,
    Incr,
    Decr,
    Invert,
    IncrWrap,
    DecrWrap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StencilFace {
    pub compare: Compare,
    pub fail: StencilOp,
    pub depth_fail: StencilOp,
    pub pass: StencilOp,
}

/// Everything that becomes part of a `wgpu::RenderPipeline`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PipelineState {
    pub topology: Topology,
    /// Cull mode: None, Some(true) = front, Some(false) = back.
    pub cull_front: Option<bool>,
    pub front_ccw: bool,
    /// Depth test (None = disabled: always pass, no writes).
    pub depth: Option<(Compare, bool)>,
    /// Stencil test (None = disabled).
    pub stencil: Option<(StencilFace, StencilFace, u8, u8)>,
    pub blend: Option<(BlendComponent, BlendComponent)>,
    pub color_mask: [bool; 4],
    /// `polygonOffset(factor, units)` as raw bits of the factor and units.
    pub polygon_offset: Option<(u32, i32)>,
    pub alpha_to_coverage: bool,
}

/// A texture binding of a draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TextureBinding {
    /// Texture binding number (the sampler is `binding + 1`).
    pub binding: u32,
    /// `None`: incomplete or unbound → the service binds a black texture.
    pub texture: Option<ObjectId>,
    pub dim: TexDim,
    pub sampler: SamplerDesc,
}

/// A resolved draw.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Draw {
    pub framebuffer: Option<ObjectId>,
    pub program: ObjectId,
    pub vertex_module: ObjectId,
    pub fragment_module: ObjectId,
    pub state: PipelineState,
    pub buffers: Vec<VertexBuffer>,
    /// Index buffer, format and byte offset.
    pub index: Option<(ObjectId, IndexFormat, u64)>,
    /// First vertex (non-indexed) or 0.
    pub first: u32,
    pub count: u32,
    pub instances: u32,
    /// First instance (point sprites draw each point as an instance).
    pub first_instance: u32,
    /// GL viewport x, y, width, height (window coordinates, may exceed the
    /// target) and depth range.
    pub viewport: [i32; 4],
    pub depth_range: [f32; 2],
    pub scissor: Option<[i32; 4]>,
    pub stencil_ref: u32,
    pub blend_color: [f32; 4],
    pub textures: Vec<TextureBinding>,
    /// Draw buffers: which color attachments are written (`drawBuffers`).
    pub draw_buffers: u8,
}

/// Clear values (`clear()` with the current clear state, mask and scissor).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Clear {
    pub framebuffer: Option<ObjectId>,
    pub color: Option<[f32; 4]>,
    pub color_mask: [bool; 4],
    pub depth: Option<f32>,
    pub stencil: Option<(u32, u8)>,
    pub scissor: Option<[i32; 4]>,
    /// Which color attachments (bit mask) receive the color clear.
    pub draw_buffers: u8,
}

/// One command.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Command {
    /// Resizes the default framebuffer (contents become undefined:
    /// cleared to zero).
    Resize {
        width: u32,
        height: u32,
    },
    /// (Re)allocates a buffer. `index`: used as an index buffer (the
    /// service keeps a CPU copy to validate index ranges).
    BufferData {
        id: ObjectId,
        size: u64,
        index: bool,
        data: Option<Vec<u8>>,
    },
    BufferSubData {
        id: ObjectId,
        offset: u64,
        data: Vec<u8>,
    },
    CopyBuffer {
        src: ObjectId,
        dst: ObjectId,
        src_offset: u64,
        dst_offset: u64,
        size: u64,
    },
    /// (Re)allocates a texture; levels whose size is unchanged keep their
    /// contents.
    TextureStorage {
        id: ObjectId,
        desc: TextureDesc,
    },
    /// Uploads tightly packed texels in the storage format.
    TexImage {
        id: ObjectId,
        level: u32,
        layer: u32,
        x: u32,
        y: u32,
        z: u32,
        width: u32,
        height: u32,
        depth: u32,
        data: Vec<u8>,
    },
    /// Copies from a framebuffer's read attachment into a texture.
    CopyTexImage {
        id: ObjectId,
        level: u32,
        layer: u32,
        x: u32,
        y: u32,
        framebuffer: Option<ObjectId>,
        src: [i32; 4],
    },
    GenerateMipmap {
        id: ObjectId,
    },
    Renderbuffer {
        id: ObjectId,
        format: TexFormat,
        width: u32,
        height: u32,
        samples: u32,
    },
    Framebuffer {
        id: ObjectId,
        color: Vec<Option<Attachment>>,
        depth_stencil: Option<Attachment>,
    },
    /// A program's binding layout (from link reflection).
    Program {
        id: ObjectId,
        samplers: Vec<SamplerBinding>,
        vertex_uniform_size: u32,
        fragment_uniform_size: u32,
    },
    /// A translated shader module (one entry-point variant).
    Module {
        id: ObjectId,
        stage: Stage,
        wgsl: String,
    },
    /// Replaces a program's uniform block for `stage` (the first 16 bytes
    /// of the vertex block are reserved for the service).
    Uniforms {
        program: ObjectId,
        stage: Stage,
        data: Vec<u8>,
    },
    Draw(Box<Draw>),
    Clear(Clear),
    BlitFramebuffer {
        read: Option<ObjectId>,
        draw: Option<ObjectId>,
        src: [i32; 4],
        dst: [i32; 4],
        color: bool,
        depth: bool,
        stencil: bool,
        linear: bool,
    },
    Delete(ObjectId),
    /// Copies the drawing buffer to the surface the compositor shows.
    Present,
    /// A new (cleared) drawing buffer replaces the current one, whatever
    /// `preserveDrawingBuffer` (`OffscreenCanvas.transferToImageBitmap()`).
    Discard,
}
