//! The WebGL context on the renderer side: the GL state machine, object
//! tables, error generation and the command encoder (design §5).
//!
//! Every call validates its arguments here and records GL errors
//! (`getError` never needs the service). Draws are resolved into
//! self-contained [`Draw`] commands. Commands collect in a batch that is
//! flushed at paint time, before round trips, or when it grows large.

#![allow(
    clippy::too_many_arguments,
    clippy::neg_cmp_op_on_partial_ord,
    clippy::needless_range_loop,
    clippy::manual_checked_ops
)]

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::formats::{self, Unpack};
use crate::gl::*;
use crate::glsl::{self, AttrInput, SamplerDim, Scalar, Stage, TargetKind, Ty};
use crate::protocol::*;

/// The link to the GL service.
pub trait Transport {
    /// Sends a message; false when the link is gone.
    fn send(&self, msg: ToGl) -> bool;
    /// Sends `msg` and waits for the first reply `want` accepts (other
    /// replies are kept for [`Transport::poll`]).
    fn call(&self, msg: ToGl, want: &dyn Fn(&FromGl) -> bool) -> Option<FromGl>;
    /// Replies that arrived without being waited for (context loss).
    fn poll(&self) -> Vec<FromGl>;
    /// Puts back replies for other contexts of the link.
    fn requeue(&self, msgs: Vec<FromGl>);
}

/// Flush the batch beyond this many payload bytes.
const BATCH_BYTES: usize = 4 << 20;
/// … or this many draws.
const BATCH_DRAWS: usize = 1000;
/// `MAX_UNIFORM_BUFFER_BINDINGS`.
const MAX_UBO_BINDINGS: usize = 24;
/// Uploads above this size are split.
const UPLOAD_CHUNK: usize = 4 << 20;

/// Extensions offered (WebGL 1 / WebGL 2).
const EXT1: &[&str] = &[
    "ANGLE_instanced_arrays",
    "EXT_blend_minmax",
    "EXT_color_buffer_half_float",
    "EXT_frag_depth",
    "EXT_shader_texture_lod",
    "EXT_texture_filter_anisotropic",
    "EXT_sRGB",
    "OES_element_index_uint",
    "OES_standard_derivatives",
    "OES_texture_float",
    "OES_texture_float_linear",
    "OES_texture_half_float",
    "OES_texture_half_float_linear",
    "OES_vertex_array_object",
    "WEBGL_color_buffer_float",
    "WEBGL_debug_renderer_info",
    "WEBGL_depth_texture",
    "WEBGL_lose_context",
    "KHR_parallel_shader_compile",
];
const EXT2: &[&str] = &[
    "EXT_color_buffer_float",
    "EXT_color_buffer_half_float",
    "EXT_texture_filter_anisotropic",
    "OES_texture_float_linear",
    "WEBGL_debug_renderer_info",
    "WEBGL_lose_context",
    "KHR_parallel_shader_compile",
];

/// Client pixels for `texImage*`.
#[derive(Debug)]
pub enum Pixels<'a> {
    /// `null`: zero-filled storage.
    Null,
    /// An `ArrayBufferView`'s bytes in the call's format/type.
    Data(&'a [u8]),
    /// A DOM source: straight-alpha RGBA8, top row first.
    Rgba8 {
        width: u32,
        height: u32,
        data: &'a [u8],
    },
}

/// `getParameter` & co. results.
#[derive(Clone, Debug, PartialEq)]
pub enum Param {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Ints(Vec<i32>),
    Uints(Vec<u32>),
    Floats(Vec<f32>),
    Bools(Vec<bool>),
    /// A WebGL object of `kind` ("buffer", "texture", …) with this id.
    Object(&'static str, u32),
    Objects(&'static str, Vec<u32>),
}

/// A uniform location.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Location {
    pub program: u32,
    /// Link generation (locations die with a relink).
    pub link: u32,
    pub uniform: u32,
    pub element: u32,
}

#[derive(Clone, Debug, Default)]
struct Buffer {
    /// ELEMENT_ARRAY_BUFFER vs. other targets (fixed at first bind).
    element: Option<bool>,
    /// Deleted by the page but still attached to a vertex array: kept
    /// until no vertex array uses it (GL semantics).
    deleted: bool,
    ever_bound: bool,
    usage: u32,
    data: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Level {
    w: u32,
    h: u32,
    d: u32,
    internal: u32,
    storage: TexFormat,
    ty: u32,
}

#[derive(Clone, Debug)]
struct Texture {
    target: u32,
    /// Levels per face (1 face, or 6 for cube maps).
    faces: Vec<Vec<Option<Level>>>,
    sampler: SamplerState,
    base_level: u32,
    max_level: u32,
    immutable: Option<u32>,
    /// What the service holds.
    alloc: Option<TextureDesc>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct SamplerState {
    min: u32,
    mag: u32,
    wrap: [u32; 3],
    min_lod: f32,
    max_lod: f32,
    anisotropy: f32,
    compare_mode: u32,
    compare_func: u32,
}

impl Default for SamplerState {
    fn default() -> Self {
        SamplerState {
            min: NEAREST_MIPMAP_LINEAR,
            mag: LINEAR,
            wrap: [REPEAT; 3],
            min_lod: -1000.0,
            max_lod: 1000.0,
            anisotropy: 1.0,
            compare_mode: NONE,
            compare_func: LEQUAL,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Renderbuffer {
    internal: u32,
    storage: Option<TexFormat>,
    w: u32,
    h: u32,
    samples: u32,
    ever_bound: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Att {
    Texture {
        id: u32,
        level: u32,
        layer: u32,
        target: u32,
    },
    Renderbuffer(u32),
}

#[derive(Clone, Debug, Default)]
struct Framebuffer {
    color: [Option<Att>; 4],
    depth: Option<Att>,
    stencil: Option<Att>,
    /// DEPTH_STENCIL_ATTACHMENT binds both.
    draw_buffers: [u32; 4],
    read_buffer: u32,
    ever_bound: bool,
    /// What the service was last told.
    sent: Option<(Vec<Option<Attachment>>, Option<Attachment>)>,
}

#[derive(Clone, Debug)]
struct Shader {
    kind: u32,
    source: String,
    compiled: Option<glsl::Compiled>,
    log: String,
    compile_status: bool,
    deleted: bool,
}

#[derive(Debug)]
struct Linked {
    program: glsl::Program,
    /// Service-side program id.
    service: u32,
    generation: u32,
    vs_data: Vec<u8>,
    fs_data: Vec<u8>,
    vs_dirty: bool,
    fs_dirty: bool,
    /// Texture unit of each sampler binding.
    units: Vec<u32>,
    vertex_modules: HashMap<(Vec<AttrInput>, bool), u32>,
    fragment_modules: HashMap<(Vec<Option<TargetKind>>, bool), u32>,
    /// Binding point of each uniform block.
    block_bindings: Vec<u32>,
}

#[derive(Debug, Default)]
struct Program {
    shaders: Vec<u32>,
    bound: HashMap<String, u32>,
    linked: Option<Linked>,
    link_status: bool,
    log: String,
    deleted: bool,
    generation: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Attrib {
    enabled: bool,
    buffer: Option<u32>,
    size: u32,
    ty: u32,
    normalized: bool,
    integer: bool,
    stride: u32,
    offset: u64,
    divisor: u32,
}

impl Default for Attrib {
    fn default() -> Self {
        Attrib {
            enabled: false,
            buffer: None,
            size: 4,
            ty: FLOAT,
            normalized: false,
            integer: false,
            stride: 0,
            offset: 0,
            divisor: 0,
        }
    }
}

#[derive(Clone, Debug)]
struct Vao {
    attribs: Vec<Attrib>,
    element: Option<u32>,
    ever_bound: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct Unit {
    d2: Option<u32>,
    cube: Option<u32>,
    d3: Option<u32>,
    d2array: Option<u32>,
    sampler: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct StencilSide {
    func: u32,
    reference: i32,
    value_mask: u32,
    fail: u32,
    zfail: u32,
    zpass: u32,
    writemask: u32,
}

impl Default for StencilSide {
    fn default() -> Self {
        StencilSide {
            func: ALWAYS,
            reference: 0,
            value_mask: 0xffff_ffff,
            fail: KEEP,
            zfail: KEEP,
            zpass: KEEP,
            writemask: 0xffff_ffff,
        }
    }
}

#[derive(Clone, Debug)]
struct State {
    blend: bool,
    cull: bool,
    depth_test: bool,
    stencil_test: bool,
    scissor_test: bool,
    polygon_offset_fill: bool,
    alpha_to_coverage: bool,
    sample_coverage: bool,
    dither: bool,
    rasterizer_discard: bool,
    blend_src: [u32; 2],
    blend_dst: [u32; 2],
    blend_eq: [u32; 2],
    blend_color: [f32; 4],
    color_mask: [bool; 4],
    depth_func: u32,
    depth_mask: bool,
    depth_range: [f32; 2],
    stencil: [StencilSide; 2],
    clear_color: [f32; 4],
    clear_depth: f32,
    clear_stencil: i32,
    cull_face: u32,
    front_face: u32,
    line_width: f32,
    polygon_offset: [f32; 2],
    scissor: [i32; 4],
    viewport: [i32; 4],
    sample_coverage_value: f32,
    sample_coverage_invert: bool,
    generate_mipmap_hint: u32,
    derivative_hint: u32,
}

/// A WebGL context.
pub struct Context {
    pub id: ContextId,
    pub webgl2: bool,
    pub attrs: ContextAttrs,
    pub limits: Limits,
    /// The surface the canvas paints.
    pub surface: u64,
    transport: Rc<dyn Transport>,
    lost: bool,
    /// The page called `preventDefault()` on `webglcontextlost`.
    pub restorable: bool,
    lost_by_extension: bool,
    error: u32,
    batch: Vec<Command>,
    batch_bytes: usize,
    batch_draws: usize,
    next_id: u32,
    next_read: u64,
    width: u32,
    height: u32,
    buffers: HashMap<u32, Buffer>,
    textures: HashMap<u32, Texture>,
    renderbuffers: HashMap<u32, Renderbuffer>,
    framebuffers: HashMap<u32, Framebuffer>,
    shaders: HashMap<u32, Shader>,
    programs: HashMap<u32, Program>,
    vaos: HashMap<u32, Vao>,
    samplers: HashMap<u32, SamplerState>,
    queries: HashSet<u32>,
    default_vao: Vao,
    vao: Option<u32>,
    array_buffer: Option<u32>,
    copy_read: Option<u32>,
    copy_write: Option<u32>,
    uniform_buffer: Option<u32>,
    /// `bindBufferBase/Range(UNIFORM_BUFFER, i, …)`: buffer, offset, size
    /// (0: the whole buffer).
    ubo_bindings: Vec<(Option<u32>, u64, u64)>,
    pixel_pack: Option<u32>,
    pixel_unpack: Option<u32>,
    units: Vec<Unit>,
    active_unit: u32,
    program: Option<u32>,
    draw_fb: Option<u32>,
    read_fb: Option<u32>,
    renderbuffer: Option<u32>,
    st: State,
    generic: Vec<([u32; 4], Scalar)>,
    unpack: Unpack,
    pack_alignment: u32,
    colorspace_conversion: u32,
    default_draw_buffer: u32,
    default_read_buffer: u32,
    extensions: HashSet<String>,
    /// Drawn since the last present.
    pub drawn: bool,
    /// Presented at least once.
    pub presented: bool,
}

impl std::fmt::Debug for Context {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Context")
            .field("id", &self.id)
            .field("webgl2", &self.webgl2)
            .field("lost", &self.lost)
            .finish()
    }
}

fn is_pot(v: u32) -> bool {
    v != 0 && v & (v - 1) == 0
}

fn mip_count(w: u32, h: u32, d: u32) -> u32 {
    32 - w.max(h).max(d).max(1).leading_zeros()
}

fn compare_of(f: u32) -> Option<Compare> {
    Some(match f {
        NEVER => Compare::Never,
        LESS => Compare::Less,
        EQUAL => Compare::Equal,
        LEQUAL => Compare::LessEqual,
        GREATER => Compare::Greater,
        NOTEQUAL => Compare::NotEqual,
        GEQUAL => Compare::GreaterEqual,
        ALWAYS => Compare::Always,
        _ => return None,
    })
}

fn stencil_op_of(o: u32) -> StencilOp {
    match o {
        ZERO => StencilOp::Zero,
        REPLACE => StencilOp::Replace,
        INCR => StencilOp::Incr,
        DECR => StencilOp::Decr,
        INVERT => StencilOp::Invert,
        INCR_WRAP => StencilOp::IncrWrap,
        DECR_WRAP => StencilOp::DecrWrap,
        _ => StencilOp::Keep,
    }
}

fn blend_factor_of(f: u32) -> BlendFactor {
    match f {
        ZERO => BlendFactor::Zero,
        SRC_COLOR => BlendFactor::Src,
        ONE_MINUS_SRC_COLOR => BlendFactor::OneMinusSrc,
        DST_COLOR => BlendFactor::Dst,
        ONE_MINUS_DST_COLOR => BlendFactor::OneMinusDst,
        SRC_ALPHA => BlendFactor::SrcAlpha,
        ONE_MINUS_SRC_ALPHA => BlendFactor::OneMinusSrcAlpha,
        DST_ALPHA => BlendFactor::DstAlpha,
        ONE_MINUS_DST_ALPHA => BlendFactor::OneMinusDstAlpha,
        CONSTANT_COLOR => BlendFactor::Constant,
        ONE_MINUS_CONSTANT_COLOR => BlendFactor::OneMinusConstant,
        CONSTANT_ALPHA => BlendFactor::ConstantAlpha,
        ONE_MINUS_CONSTANT_ALPHA => BlendFactor::OneMinusConstantAlpha,
        SRC_ALPHA_SATURATE => BlendFactor::SrcAlphaSaturated,
        _ => BlendFactor::One,
    }
}

fn blend_op_of(e: u32) -> BlendOp {
    match e {
        FUNC_SUBTRACT => BlendOp::Subtract,
        FUNC_REVERSE_SUBTRACT => BlendOp::ReverseSubtract,
        MIN => BlendOp::Min,
        MAX => BlendOp::Max,
        _ => BlendOp::Add,
    }
}

fn valid_blend_factor(f: u32) -> bool {
    matches!(
        f,
        ZERO | ONE
            | SRC_COLOR
            | ONE_MINUS_SRC_COLOR
            | DST_COLOR
            | ONE_MINUS_DST_COLOR
            | SRC_ALPHA
            | ONE_MINUS_SRC_ALPHA
            | DST_ALPHA
            | ONE_MINUS_DST_ALPHA
            | CONSTANT_COLOR
            | ONE_MINUS_CONSTANT_COLOR
            | CONSTANT_ALPHA
            | ONE_MINUS_CONSTANT_ALPHA
            | SRC_ALPHA_SATURATE
    )
}

fn type_size(ty: u32) -> u32 {
    match ty {
        BYTE | UNSIGNED_BYTE => 1,
        SHORT | UNSIGNED_SHORT | HALF_FLOAT | HALF_FLOAT_OES => 2,
        _ => 4,
    }
}

/// Bits per channel reported for a storage format (r, g, b, a, depth, stencil).
fn format_bits(f: TexFormat) -> [i32; 6] {
    use TexFormat::*;
    match f {
        Rgba8 | Rgba8Srgb | Rgba8I | Rgba8U => [8, 8, 8, 8, 0, 0],
        R8 | R8I | R8U => [8, 0, 0, 0, 0, 0],
        Rg8 | Rg8I | Rg8U => [8, 8, 0, 0, 0, 0],
        R16F | R16I | R16U => [16, 0, 0, 0, 0, 0],
        Rg16F | Rg16I | Rg16U => [16, 16, 0, 0, 0, 0],
        Rgba16F | Rgba16I | Rgba16U => [16, 16, 16, 16, 0, 0],
        R32F | R32I | R32U => [32, 0, 0, 0, 0, 0],
        Rg32F | Rg32I | Rg32U => [32, 32, 0, 0, 0, 0],
        Rgba32F | Rgba32I | Rgba32U => [32, 32, 32, 32, 0, 0],
        Rg11b10F => [11, 11, 10, 0, 0, 0],
        Rgb10a2 => [10, 10, 10, 2, 0, 0],
        Depth16 => [0, 0, 0, 0, 16, 0],
        Depth24 => [0, 0, 0, 0, 24, 0],
        Depth32F => [0, 0, 0, 0, 32, 0],
        Depth24Stencil8 => [0, 0, 0, 0, 24, 8],
        Depth32FStencil8 => [0, 0, 0, 0, 32, 8],
        Stencil8 => [0, 0, 0, 0, 0, 8],
    }
}

fn color_renderable(f: TexFormat, ctx: &Context) -> bool {
    use TexFormat::*;
    match f {
        Rgba8 | Rgba8Srgb | R8 | Rg8 | Rgb10a2 => true,
        R8I | R8U | R16I | R16U | R32I | R32U | Rg8I | Rg8U | Rg16I | Rg16U | Rg32I | Rg32U
        | Rgba8I | Rgba8U | Rgba16I | Rgba16U | Rgba32I | Rgba32U => ctx.webgl2,
        R16F | Rg16F | Rgba16F => {
            ctx.extensions.contains("EXT_color_buffer_half_float")
                || ctx.extensions.contains("EXT_color_buffer_float")
        }
        R32F | Rg32F | Rgba32F => {
            ctx.extensions.contains("EXT_color_buffer_float")
                || ctx.extensions.contains("WEBGL_color_buffer_float")
                || (!ctx.webgl2 && ctx.extensions.contains("OES_texture_float"))
        }
        _ => false,
    }
}

fn target_kind(f: TexFormat) -> TargetKind {
    match f.integer() {
        Some(true) => TargetKind::Sint,
        Some(false) => TargetKind::Uint,
        None => TargetKind::Float,
    }
}

impl Context {
    /// Creates a context through `transport`. Errors are the reason the
    /// creation failed (`webglcontextcreationerror`).
    pub fn new(
        transport: Rc<dyn Transport>,
        id: ContextId,
        attrs: ContextAttrs,
        webgl2: bool,
        width: u32,
        height: u32,
    ) -> Result<Context, String> {
        let reply = transport.call(
            ToGl::Create { context: id, attrs, size: (width.max(1), height.max(1)), webgl2 },
            &|m| matches!(m, FromGl::Created { context, .. } | FromGl::CreateFailed { context, .. } if *context == id),
        );
        let (surface, limits) = match reply {
            Some(FromGl::Created {
                surface, limits, ..
            }) => (surface, limits),
            Some(FromGl::CreateFailed { reason, .. }) => return Err(reason),
            _ => return Err("the GPU service is not available".into()),
        };
        let max = MAX_DRAWING_BUFFER_SIDE.min(limits.max_texture_size);
        let (w, h) = (width.clamp(1, max), height.clamp(1, max));
        let attribs = limits.max_vertex_attribs as usize;
        let mut c = Context {
            id,
            webgl2,
            attrs,
            limits,
            surface,
            transport,
            lost: false,
            restorable: false,
            lost_by_extension: false,
            error: NO_ERROR,
            batch: Vec::new(),
            batch_bytes: 0,
            batch_draws: 0,
            next_id: 1,
            next_read: 1,
            width: w,
            height: h,
            buffers: HashMap::new(),
            textures: HashMap::new(),
            renderbuffers: HashMap::new(),
            framebuffers: HashMap::new(),
            shaders: HashMap::new(),
            programs: HashMap::new(),
            vaos: HashMap::new(),
            samplers: HashMap::new(),
            queries: HashSet::new(),
            default_vao: Vao {
                attribs: vec![Attrib::default(); attribs],
                element: None,
                ever_bound: true,
            },
            vao: None,
            array_buffer: None,
            copy_read: None,
            copy_write: None,
            uniform_buffer: None,
            ubo_bindings: vec![(None, 0, 0); MAX_UBO_BINDINGS],
            pixel_pack: None,
            pixel_unpack: None,
            units: vec![Unit::default(); 32],
            active_unit: 0,
            program: None,
            draw_fb: None,
            read_fb: None,
            renderbuffer: None,
            st: State {
                blend: false,
                cull: false,
                depth_test: false,
                stencil_test: false,
                scissor_test: false,
                polygon_offset_fill: false,
                alpha_to_coverage: false,
                sample_coverage: false,
                dither: true,
                rasterizer_discard: false,
                blend_src: [ONE, ONE],
                blend_dst: [ZERO, ZERO],
                blend_eq: [FUNC_ADD, FUNC_ADD],
                blend_color: [0.0; 4],
                color_mask: [true; 4],
                depth_func: LESS,
                depth_mask: true,
                depth_range: [0.0, 1.0],
                stencil: [StencilSide::default(); 2],
                clear_color: [0.0; 4],
                clear_depth: 1.0,
                clear_stencil: 0,
                cull_face: BACK,
                front_face: CCW,
                line_width: 1.0,
                polygon_offset: [0.0, 0.0],
                scissor: [0, 0, w as i32, h as i32],
                viewport: [0, 0, w as i32, h as i32],
                sample_coverage_value: 1.0,
                sample_coverage_invert: false,
                generate_mipmap_hint: DONT_CARE,
                derivative_hint: DONT_CARE,
            },
            generic: vec![([0, 0, 0, 1.0f32.to_bits()], Scalar::Float); attribs],
            unpack: Unpack::default(),
            pack_alignment: 4,
            colorspace_conversion: BROWSER_DEFAULT_WEBGL,
            default_draw_buffer: BACK,
            default_read_buffer: BACK,
            extensions: HashSet::new(),
            drawn: false,
            presented: false,
        };
        if webgl2 {
            // Core in WebGL 2.
            for e in [
                "OES_texture_float",
                "OES_texture_half_float",
                "OES_element_index_uint",
                "OES_standard_derivatives",
                "WEBGL_depth_texture",
                "EXT_frag_depth",
                "EXT_shader_texture_lod",
                "ANGLE_instanced_arrays",
                "OES_vertex_array_object",
                "EXT_blend_minmax",
            ] {
                c.extensions.insert(e.into());
            }
        }
        Ok(c)
    }

    // ---- infrastructure ----

    fn err(&mut self, e: u32) {
        if self.error == NO_ERROR {
            self.error = e;
        }
    }

    fn new_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn push(&mut self, c: Command) {
        if self.lost {
            return;
        }
        // Large uploads go in pieces so no message nears the IPC limit.
        let c = match c {
            Command::BufferData {
                id,
                size,
                index,
                data: Some(d),
            } if d.len() > UPLOAD_CHUNK => {
                self.push(Command::BufferData {
                    id,
                    size,
                    index,
                    data: None,
                });
                for (k, chunk) in d.chunks(UPLOAD_CHUNK).enumerate() {
                    self.push(Command::BufferSubData {
                        id,
                        offset: (k * UPLOAD_CHUNK) as u64,
                        data: chunk.to_vec(),
                    });
                }
                return;
            }
            Command::BufferSubData { id, offset, data } if data.len() > UPLOAD_CHUNK => {
                for (k, chunk) in data.chunks(UPLOAD_CHUNK).enumerate() {
                    self.push(Command::BufferSubData {
                        id,
                        offset: offset + (k * UPLOAD_CHUNK) as u64,
                        data: chunk.to_vec(),
                    });
                }
                return;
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
            } if data.len() > UPLOAD_CHUNK && height > 0 && depth > 0 => {
                let slice = data.len() / depth as usize;
                let row = slice / height as usize;
                if depth > 1 {
                    for d in 0..depth as usize {
                        let is_3d = self
                            .textures
                            .get(&id)
                            .is_some_and(|t| t.target == TEXTURE_3D);
                        let (l, zz) = if is_3d {
                            (layer, z + d as u32)
                        } else {
                            (layer + d as u32, z)
                        };
                        self.push(Command::TexImage {
                            id,
                            level,
                            layer: l,
                            x,
                            y,
                            z: zz,
                            width,
                            height,
                            depth: 1,
                            data: data[d * slice..(d + 1) * slice].to_vec(),
                        });
                    }
                } else {
                    let rows = (UPLOAD_CHUNK / row.max(1)).max(1);
                    let mut r = 0;
                    while r < height as usize {
                        let n = rows.min(height as usize - r);
                        self.push(Command::TexImage {
                            id,
                            level,
                            layer,
                            x,
                            y: y + r as u32,
                            z,
                            width,
                            height: n as u32,
                            depth: 1,
                            data: data[r * row..(r + n) * row].to_vec(),
                        });
                        r += n;
                    }
                }
                return;
            }
            c => c,
        };
        let bytes = match &c {
            Command::BufferData { data: Some(d), .. }
            | Command::BufferSubData { data: d, .. }
            | Command::TexImage { data: d, .. }
            | Command::Uniforms { data: d, .. } => d.len(),
            Command::Module { wgsl, .. } => wgsl.len(),
            _ => 64,
        };
        if self.batch_bytes + bytes > BATCH_BYTES && !self.batch.is_empty() {
            self.flush();
        }
        if matches!(c, Command::Draw(_)) {
            self.batch_draws += 1;
        }
        self.batch_bytes += bytes;
        self.batch.push(c);
        if self.batch_bytes > BATCH_BYTES || self.batch_draws > BATCH_DRAWS {
            self.flush();
        }
    }

    /// Sends pending commands.
    pub fn flush(&mut self) {
        if self.batch.is_empty() {
            return;
        }
        let commands = std::mem::take(&mut self.batch);
        self.batch_bytes = 0;
        self.batch_draws = 0;
        if !self.lost
            && !self.transport.send(ToGl::Batch {
                context: self.id,
                commands,
            })
        {
            self.lose_now_because("the GL link is gone");
        }
    }

    /// Handles service notifications; returns true if the context was
    /// lost by them (fire `webglcontextlost`).
    pub fn poll(&mut self) -> bool {
        let mut lost = false;
        let mut others = Vec::new();
        for m in self.transport.poll() {
            match m {
                FromGl::Lost { context, reason } if context == self.id => {
                    if !self.lost {
                        self.lose_now_because(&format!("the GL service lost it: {reason}"));
                        lost = true;
                    }
                }
                FromGl::Lost { .. } => others.push(m),
                // Stale answers of timed-out readbacks.
                _ => {}
            }
        }
        if !others.is_empty() {
            self.transport.requeue(others);
        }
        lost
    }

    fn lose_now_because(&mut self, why: &str) {
        if std::env::var_os("RUSTOMIUM_WEBGL_DEBUG").is_some() {
            eprintln!("rustomium: WebGL context {} lost: {why}", self.id);
        }
        self.lose_now();
    }

    fn lose_now(&mut self) {
        self.lost = true;
        self.batch.clear();
        self.error = CONTEXT_LOST_WEBGL;
    }

    pub fn is_lost(&self) -> bool {
        self.lost
    }

    /// `WEBGL_lose_context.loseContext()`.
    pub fn lose_context(&mut self) -> bool {
        if self.lost {
            self.err(INVALID_OPERATION);
            return false;
        }
        self.flush();
        self.transport.send(ToGl::Destroy { context: self.id });
        self.lose_now_because("WEBGL_lose_context.loseContext()");
        self.lost_by_extension = true;
        true
    }

    /// Loses the context for good (the per-link context limit: a newer
    /// context needed its place). The service frees its resources.
    pub fn force_lose(&mut self, why: &str) {
        if self.lost {
            return;
        }
        self.batch.clear();
        self.transport.send(ToGl::Destroy { context: self.id });
        self.lose_now_because(why);
    }

    /// Whether `restoreContext()` may run.
    pub fn can_restore(&self) -> bool {
        self.lost && self.lost_by_extension
    }

    /// Presents what was drawn since the last present (paint time).
    /// Returns whether a present was sent.
    pub fn present(&mut self) -> bool {
        if self.lost {
            return false;
        }
        let sent = self.drawn;
        if self.drawn {
            self.push(Command::Present);
            self.drawn = false;
            self.presented = true;
        }
        self.flush();
        sent
    }

    /// `OffscreenCanvas.transferToImageBitmap()` took the drawing buffer:
    /// a cleared one replaces it (also with `preserveDrawingBuffer`).
    pub fn discard_drawing_buffer(&mut self) {
        if self.lost {
            return;
        }
        self.push(Command::Discard);
        self.drawn = false;
        self.presented = false;
    }

    pub fn drawing_buffer_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// The canvas size changed: the drawing buffer is reallocated
    /// (cleared) and the default viewport is unchanged (spec).
    pub fn resize(&mut self, width: u32, height: u32) {
        let max = MAX_DRAWING_BUFFER_SIDE.min(self.limits.max_texture_size);
        let (w, h) = (width.clamp(1, max), height.clamp(1, max));
        if (w, h) == (self.width, self.height) {
            return;
        }
        self.width = w;
        self.height = h;
        self.push(Command::Resize {
            width: w,
            height: h,
        });
        self.drawn = true;
    }

    pub fn get_error(&mut self) -> u32 {
        if self.lost {
            let e = self.error;
            self.error = NO_ERROR;
            return if e == CONTEXT_LOST_WEBGL { e } else { NO_ERROR };
        }
        std::mem::replace(&mut self.error, NO_ERROR)
    }

    pub fn supported_extensions(&self) -> Vec<&'static str> {
        let list = if self.webgl2 { EXT2 } else { EXT1 };
        list.iter()
            .copied()
            .filter(|e| match *e {
                "OES_texture_float_linear" => self.limits.float_filterable,
                "EXT_texture_filter_anisotropic" => self.limits.anisotropy,
                _ => true,
            })
            .collect()
    }

    /// Enables an extension; false when unsupported.
    pub fn enable_extension(&mut self, name: &str) -> bool {
        let Some(&canonical) = self
            .supported_extensions()
            .iter()
            .find(|e| e.eq_ignore_ascii_case(name))
        else {
            return false;
        };
        self.extensions.insert(canonical.to_string());
        if canonical == "OES_texture_float" && !self.webgl2 {
            // Implicitly enables rendering to float textures (WebGL 1).
            self.extensions.insert("WEBGL_color_buffer_float".into());
        }
        true
    }

    fn ext(&self, e: &str) -> bool {
        self.extensions.contains(e)
    }

    // ---- objects ----

    pub fn create_buffer(&mut self) -> u32 {
        let id = self.new_id();
        self.buffers.insert(id, Buffer::default());
        id
    }

    pub fn create_texture(&mut self) -> u32 {
        let id = self.new_id();
        self.textures.insert(
            id,
            Texture {
                target: 0,
                faces: Vec::new(),
                sampler: SamplerState::default(),
                base_level: 0,
                max_level: 1000,
                immutable: None,
                alloc: None,
            },
        );
        id
    }

    pub fn create_renderbuffer(&mut self) -> u32 {
        let id = self.new_id();
        self.renderbuffers.insert(
            id,
            Renderbuffer {
                internal: RGBA4,
                storage: None,
                w: 0,
                h: 0,
                samples: 0,
                ever_bound: false,
            },
        );
        id
    }

    pub fn create_framebuffer(&mut self) -> u32 {
        let id = self.new_id();
        self.framebuffers.insert(
            id,
            Framebuffer {
                draw_buffers: [COLOR_ATTACHMENT0, NONE, NONE, NONE],
                read_buffer: COLOR_ATTACHMENT0,
                ..Default::default()
            },
        );
        id
    }

    pub fn create_shader(&mut self, kind: u32) -> Option<u32> {
        if kind != VERTEX_SHADER && kind != FRAGMENT_SHADER {
            self.err(INVALID_ENUM);
            return None;
        }
        let id = self.new_id();
        self.shaders.insert(
            id,
            Shader {
                kind,
                source: String::new(),
                compiled: None,
                log: String::new(),
                compile_status: false,
                deleted: false,
            },
        );
        Some(id)
    }

    pub fn create_program(&mut self) -> u32 {
        let id = self.new_id();
        self.programs.insert(id, Program::default());
        id
    }

    pub fn create_vertex_array(&mut self) -> u32 {
        let id = self.new_id();
        let n = self.default_vao.attribs.len();
        self.vaos.insert(
            id,
            Vao {
                attribs: vec![Attrib::default(); n],
                element: None,
                ever_bound: false,
            },
        );
        id
    }

    pub fn create_sampler(&mut self) -> u32 {
        let id = self.new_id();
        self.samplers.insert(id, SamplerState::default());
        id
    }

    pub fn create_query(&mut self) -> u32 {
        let id = self.new_id();
        self.queries.insert(id);
        id
    }

    pub fn delete_query(&mut self, id: u32) {
        self.queries.remove(&id);
    }

    /// `is*` for every kind.
    pub fn is_object(&self, kind: &str, id: u32) -> bool {
        if self.lost {
            return false;
        }
        match kind {
            "buffer" => self
                .buffers
                .get(&id)
                .is_some_and(|b| b.ever_bound && !b.deleted),
            "texture" => self.textures.get(&id).is_some_and(|t| t.target != 0),
            "renderbuffer" => self.renderbuffers.get(&id).is_some_and(|r| r.ever_bound),
            "framebuffer" => self.framebuffers.get(&id).is_some_and(|f| f.ever_bound),
            "shader" => self.shaders.contains_key(&id),
            "program" => self.programs.contains_key(&id),
            "vertexArray" => self.vaos.get(&id).is_some_and(|v| v.ever_bound),
            "sampler" => self.samplers.contains_key(&id),
            "query" => self.queries.contains(&id),
            _ => false,
        }
    }

    pub fn delete_buffer(&mut self, id: u32) {
        if self.buffers.get(&id).is_none_or(|b| b.deleted) {
            return;
        }
        if self.array_buffer == Some(id) {
            self.array_buffer = None;
        }
        for slot in [
            &mut self.copy_read,
            &mut self.copy_write,
            &mut self.uniform_buffer,
            &mut self.pixel_pack,
            &mut self.pixel_unpack,
        ] {
            if *slot == Some(id) {
                *slot = None;
            }
        }
        let vao = self.cur_vao_mut();
        if vao.element == Some(id) {
            vao.element = None;
        }
        for a in &mut vao.attribs {
            if a.buffer == Some(id) {
                a.buffer = None;
            }
        }
        // Still attached to another vertex array: deleted when released.
        let used =
            |v: &Vao| v.element == Some(id) || v.attribs.iter().any(|a| a.buffer == Some(id));
        if used(&self.default_vao) || self.vaos.values().any(used) {
            if let Some(b) = self.buffers.get_mut(&id) {
                b.deleted = true;
            }
            return;
        }
        self.buffers.remove(&id);
        self.push(Command::Delete(id));
    }

    pub fn delete_texture(&mut self, id: u32) {
        if self.textures.remove(&id).is_none() {
            return;
        }
        for u in &mut self.units {
            for s in [&mut u.d2, &mut u.cube, &mut u.d3, &mut u.d2array] {
                if *s == Some(id) {
                    *s = None;
                }
            }
        }
        self.detach_everywhere(|a| matches!(a, Att::Texture { id: t, .. } if t == id));
        self.push(Command::Delete(id));
    }

    pub fn delete_renderbuffer(&mut self, id: u32) {
        if self.renderbuffers.remove(&id).is_none() {
            return;
        }
        if self.renderbuffer == Some(id) {
            self.renderbuffer = None;
        }
        self.detach_everywhere(|a| a == Att::Renderbuffer(id));
        self.push(Command::Delete(id));
    }

    fn detach_everywhere(&mut self, f: impl Fn(Att) -> bool) {
        let bound: Vec<u32> = [self.draw_fb, self.read_fb].into_iter().flatten().collect();
        for fid in bound {
            if let Some(fb) = self.framebuffers.get_mut(&fid) {
                for s in fb.color.iter_mut().chain([&mut fb.depth, &mut fb.stencil]) {
                    if s.is_some_and(&f) {
                        *s = None;
                    }
                }
            }
        }
    }

    pub fn delete_framebuffer(&mut self, id: u32) {
        if self.framebuffers.remove(&id).is_none() {
            return;
        }
        if self.draw_fb == Some(id) {
            self.draw_fb = None;
        }
        if self.read_fb == Some(id) {
            self.read_fb = None;
        }
        self.push(Command::Delete(id));
    }

    pub fn delete_shader(&mut self, id: u32) {
        let attached = self.programs.values().any(|p| p.shaders.contains(&id));
        if attached {
            if let Some(s) = self.shaders.get_mut(&id) {
                s.deleted = true;
            }
        } else {
            self.shaders.remove(&id);
        }
    }

    pub fn delete_program(&mut self, id: u32) {
        if self.program == Some(id) {
            if let Some(p) = self.programs.get_mut(&id) {
                p.deleted = true;
            }
            return;
        }
        if let Some(p) = self.programs.remove(&id) {
            self.drop_linked(p.linked);
            for s in p.shaders {
                if self.shaders.get(&s).is_some_and(|x| x.deleted)
                    && !self.programs.values().any(|p| p.shaders.contains(&s))
                {
                    self.shaders.remove(&s);
                }
            }
        }
    }

    fn drop_linked(&mut self, l: Option<Linked>) {
        if let Some(l) = l {
            self.push(Command::Delete(l.service));
            for m in l.vertex_modules.values().chain(l.fragment_modules.values()) {
                self.push(Command::Delete(*m));
            }
        }
    }

    pub fn delete_vertex_array(&mut self, id: u32) {
        if self.vaos.remove(&id).is_some() && self.vao == Some(id) {
            self.vao = None;
        }
    }

    pub fn delete_sampler(&mut self, id: u32) {
        if self.samplers.remove(&id).is_some() {
            for u in &mut self.units {
                if u.sampler == Some(id) {
                    u.sampler = None;
                }
            }
        }
    }

    fn cur_vao(&self) -> &Vao {
        self.vao
            .and_then(|v| self.vaos.get(&v))
            .unwrap_or(&self.default_vao)
    }

    fn cur_vao_mut(&mut self) -> &mut Vao {
        match self.vao {
            Some(v) if self.vaos.contains_key(&v) => self.vaos.get_mut(&v).expect("checked"),
            _ => &mut self.default_vao,
        }
    }

    // ---- buffers ----

    fn buffer_slot(&mut self, target: u32) -> Option<&mut Option<u32>> {
        let w2 = self.webgl2;
        Some(match target {
            ARRAY_BUFFER => &mut self.array_buffer,
            ELEMENT_ARRAY_BUFFER => &mut self.cur_vao_mut().element,
            COPY_READ_BUFFER if w2 => &mut self.copy_read,
            COPY_WRITE_BUFFER if w2 => &mut self.copy_write,
            UNIFORM_BUFFER if w2 => &mut self.uniform_buffer,
            PIXEL_PACK_BUFFER if w2 => &mut self.pixel_pack,
            PIXEL_UNPACK_BUFFER if w2 => &mut self.pixel_unpack,
            TRANSFORM_FEEDBACK_BUFFER if w2 => return None,
            _ => return None,
        })
    }

    pub fn bind_buffer(&mut self, target: u32, id: Option<u32>) {
        if self.lost {
            return;
        }
        if let Some(id) = id {
            let Some(b) = self.buffers.get_mut(&id).filter(|b| !b.deleted) else {
                self.err(INVALID_OPERATION);
                return;
            };
            let element = target == ELEMENT_ARRAY_BUFFER;
            match b.element {
                Some(e)
                    if e != element && !matches!(target, COPY_READ_BUFFER | COPY_WRITE_BUFFER) =>
                {
                    self.err(INVALID_OPERATION);
                    return;
                }
                None if !matches!(target, COPY_READ_BUFFER | COPY_WRITE_BUFFER) => {
                    b.element = Some(element)
                }
                _ => {}
            }
            b.ever_bound = true;
        }
        match self.buffer_slot(target) {
            Some(s) => *s = id,
            None => self.err(INVALID_ENUM),
        }
    }

    fn bound_buffer(&mut self, target: u32) -> Option<u32> {
        match self.buffer_slot(target) {
            Some(s) => {
                let v = *s;
                if v.is_none() {
                    self.err(INVALID_OPERATION);
                }
                v
            }
            None => {
                self.err(INVALID_ENUM);
                None
            }
        }
    }

    fn valid_usage(&self, u: u32) -> bool {
        matches!(u, STREAM_DRAW | STATIC_DRAW | DYNAMIC_DRAW)
            || (self.webgl2
                && matches!(
                    u,
                    STREAM_READ
                        | STREAM_COPY
                        | STATIC_READ
                        | STATIC_COPY
                        | DYNAMIC_READ
                        | DYNAMIC_COPY
                ))
    }

    /// `bufferData(target, size | data, usage)`.
    pub fn buffer_data(&mut self, target: u32, data: Result<Vec<u8>, i64>, usage: u32) {
        if self.lost {
            return;
        }
        if !self.valid_usage(usage) {
            self.err(INVALID_ENUM);
            return;
        }
        let Some(id) = self.bound_buffer(target) else {
            return;
        };
        let data = match data {
            Ok(d) => d,
            Err(size) if size < 0 => {
                self.err(INVALID_VALUE);
                return;
            }
            Err(size) => {
                if size as u64 > MAX_BUFFER_SIZE {
                    self.err(OUT_OF_MEMORY);
                    return;
                }
                vec![0; size as usize]
            }
        };
        if data.len() as u64 > MAX_BUFFER_SIZE {
            self.err(OUT_OF_MEMORY);
            return;
        }
        let b = self.buffers.get_mut(&id).expect("bound");
        b.usage = usage;
        b.data = data.clone();
        let index = b.element == Some(true);
        self.push(Command::BufferData {
            id,
            size: data.len() as u64,
            index,
            data: Some(data),
        });
    }

    pub fn buffer_sub_data(&mut self, target: u32, offset: i64, data: &[u8]) {
        if self.lost {
            return;
        }
        let Some(id) = self.bound_buffer(target) else {
            return;
        };
        let b = self.buffers.get_mut(&id).expect("bound");
        if offset < 0 {
            self.err(INVALID_VALUE);
            return;
        }
        let end = offset as u64 + data.len() as u64;
        if end > b.data.len() as u64 {
            self.err(INVALID_VALUE);
            return;
        }
        b.data[offset as usize..end as usize].copy_from_slice(data);
        if data.is_empty() {
            return;
        }
        self.push(Command::BufferSubData {
            id,
            offset: offset as u64,
            data: data.to_vec(),
        });
    }

    pub fn copy_buffer_sub_data(&mut self, read: u32, write: u32, ro: i64, wo: i64, size: i64) {
        let (Some(r), Some(w)) = (self.bound_buffer(read), self.bound_buffer(write)) else {
            return;
        };
        if ro < 0 || wo < 0 || size < 0 {
            self.err(INVALID_VALUE);
            return;
        }
        let (ro, wo, size) = (ro as usize, wo as usize, size as usize);
        let rlen = self.buffers[&r].data.len();
        let wlen = self.buffers[&w].data.len();
        if ro + size > rlen || wo + size > wlen || (r == w && ro < wo + size && wo < ro + size) {
            self.err(INVALID_VALUE);
            return;
        }
        let bytes = self.buffers[&r].data[ro..ro + size].to_vec();
        self.buffers.get_mut(&w).expect("bound").data[wo..wo + size].copy_from_slice(&bytes);
        self.push(Command::BufferSubData {
            id: w,
            offset: wo as u64,
            data: bytes,
        });
    }

    /// WebGL 2 `getBufferSubData`: served from the renderer's copy.
    pub fn get_buffer_sub_data(&mut self, target: u32, offset: i64, len: usize) -> Option<Vec<u8>> {
        let id = self.bound_buffer(target)?;
        let b = &self.buffers[&id];
        if offset < 0 || offset as usize + len > b.data.len() {
            self.err(INVALID_VALUE);
            return None;
        }
        Some(b.data[offset as usize..offset as usize + len].to_vec())
    }

    pub fn get_buffer_parameter(&mut self, target: u32, pname: u32) -> Param {
        let Some(slot) = self.buffer_slot(target) else {
            self.err(INVALID_ENUM);
            return Param::Null;
        };
        let Some(id) = *slot else {
            self.err(INVALID_OPERATION);
            return Param::Null;
        };
        let b = &self.buffers[&id];
        match pname {
            BUFFER_SIZE => Param::Int(b.data.len() as i64),
            BUFFER_USAGE => Param::Int(if b.usage == 0 { STATIC_DRAW } else { b.usage } as i64),
            _ => {
                self.err(INVALID_ENUM);
                Param::Null
            }
        }
    }

    // ---- textures ----

    fn tex_slot(&mut self, target: u32) -> Option<&mut Option<u32>> {
        let w2 = self.webgl2;
        let u = &mut self.units[self.active_unit as usize];
        Some(match target {
            TEXTURE_2D => &mut u.d2,
            TEXTURE_CUBE_MAP => &mut u.cube,
            TEXTURE_3D if w2 => &mut u.d3,
            TEXTURE_2D_ARRAY if w2 => &mut u.d2array,
            _ => return None,
        })
    }

    pub fn active_texture(&mut self, unit: u32) {
        if !(TEXTURE0..TEXTURE0 + 32).contains(&unit) {
            self.err(INVALID_ENUM);
            return;
        }
        self.active_unit = unit - TEXTURE0;
    }

    pub fn bind_texture(&mut self, target: u32, id: Option<u32>) {
        if self.lost {
            return;
        }
        if self.tex_slot(target).is_none() {
            self.err(INVALID_ENUM);
            return;
        }
        if let Some(id) = id {
            let Some(t) = self.textures.get_mut(&id) else {
                self.err(INVALID_OPERATION);
                return;
            };
            if t.target != 0 && t.target != target {
                self.err(INVALID_OPERATION);
                return;
            }
            if t.target == 0 {
                t.target = target;
                t.faces = vec![Vec::new(); if target == TEXTURE_CUBE_MAP { 6 } else { 1 }];
            }
        }
        *self.tex_slot(target).expect("checked") = id;
    }

    fn bound_texture(&mut self, target: u32) -> Option<u32> {
        let base = match target {
            TEXTURE_CUBE_MAP_POSITIVE_X..=TEXTURE_CUBE_MAP_NEGATIVE_Z => TEXTURE_CUBE_MAP,
            t => t,
        };
        match self.tex_slot(base) {
            Some(s) => {
                let v = *s;
                if v.is_none() {
                    self.err(INVALID_OPERATION);
                }
                v
            }
            None => {
                self.err(INVALID_ENUM);
                None
            }
        }
    }

    fn sampler_param(
        &mut self,
        s: &mut SamplerState,
        pname: u32,
        iv: i64,
        fv: f64,
        is_tex: bool,
    ) -> bool {
        let w2 = self.webgl2;
        let v = iv as u32;
        let ok = match pname {
            TEXTURE_MAG_FILTER => {
                let ok = matches!(v, NEAREST | LINEAR);
                if ok {
                    s.mag = v;
                }
                ok
            }
            TEXTURE_MIN_FILTER => {
                let ok = matches!(
                    v,
                    NEAREST
                        | LINEAR
                        | NEAREST_MIPMAP_NEAREST
                        | LINEAR_MIPMAP_NEAREST
                        | NEAREST_MIPMAP_LINEAR
                        | LINEAR_MIPMAP_LINEAR
                );
                if ok {
                    s.min = v;
                }
                ok
            }
            TEXTURE_WRAP_S | TEXTURE_WRAP_T | TEXTURE_WRAP_R if pname != TEXTURE_WRAP_R || w2 => {
                let ok = matches!(v, REPEAT | CLAMP_TO_EDGE | MIRRORED_REPEAT);
                if ok {
                    s.wrap[match pname {
                        TEXTURE_WRAP_S => 0,
                        TEXTURE_WRAP_T => 1,
                        _ => 2,
                    }] = v;
                }
                ok
            }
            TEXTURE_MIN_LOD if w2 => {
                s.min_lod = fv as f32;
                true
            }
            TEXTURE_MAX_LOD if w2 => {
                s.max_lod = fv as f32;
                true
            }
            TEXTURE_COMPARE_MODE if w2 => {
                let ok = matches!(v, NONE | COMPARE_REF_TO_TEXTURE);
                if ok {
                    s.compare_mode = v;
                }
                ok
            }
            TEXTURE_COMPARE_FUNC if w2 => {
                let ok = compare_of(v).is_some();
                if ok {
                    s.compare_func = v;
                }
                ok
            }
            TEXTURE_MAX_ANISOTROPY_EXT if self.ext("EXT_texture_filter_anisotropic") => {
                if fv < 1.0 {
                    self.err(INVALID_VALUE);
                    return true;
                }
                s.anisotropy = fv.min(16.0) as f32;
                true
            }
            _ => {
                let _ = is_tex;
                false
            }
        };
        if !ok {
            self.err(INVALID_ENUM);
        }
        ok
    }

    /// `texParameteri/f` (both values given: `iv` integer, `fv` float).
    pub fn tex_parameter(&mut self, target: u32, pname: u32, iv: i64, fv: f64) {
        if self.lost {
            return;
        }
        if !matches!(target, TEXTURE_2D | TEXTURE_CUBE_MAP)
            && !(self.webgl2 && matches!(target, TEXTURE_3D | TEXTURE_2D_ARRAY))
        {
            self.err(INVALID_ENUM);
            return;
        }
        let Some(id) = self.bound_texture(target) else {
            return;
        };
        let mut t = self.textures.get(&id).expect("bound").clone();
        match pname {
            TEXTURE_BASE_LEVEL if self.webgl2 => {
                if iv < 0 {
                    self.err(INVALID_VALUE);
                    return;
                }
                t.base_level = iv as u32;
            }
            TEXTURE_MAX_LEVEL if self.webgl2 => {
                if iv < 0 {
                    self.err(INVALID_VALUE);
                    return;
                }
                t.max_level = iv as u32;
            }
            _ => {
                let mut s = t.sampler;
                if !self.sampler_param(&mut s, pname, iv, fv, true) {
                    return;
                }
                t.sampler = s;
            }
        }
        self.textures.insert(id, t);
    }

    pub fn get_tex_parameter(&mut self, target: u32, pname: u32) -> Param {
        let Some(id) = self.bound_texture(target) else {
            return Param::Null;
        };
        let t = &self.textures[&id];
        let s = t.sampler;
        match pname {
            TEXTURE_MAG_FILTER => Param::Int(s.mag as i64),
            TEXTURE_MIN_FILTER => Param::Int(s.min as i64),
            TEXTURE_WRAP_S => Param::Int(s.wrap[0] as i64),
            TEXTURE_WRAP_T => Param::Int(s.wrap[1] as i64),
            TEXTURE_WRAP_R if self.webgl2 => Param::Int(s.wrap[2] as i64),
            TEXTURE_MIN_LOD if self.webgl2 => Param::Float(s.min_lod as f64),
            TEXTURE_MAX_LOD if self.webgl2 => Param::Float(s.max_lod as f64),
            TEXTURE_BASE_LEVEL if self.webgl2 => Param::Int(t.base_level as i64),
            TEXTURE_MAX_LEVEL if self.webgl2 => Param::Int(t.max_level as i64),
            TEXTURE_COMPARE_MODE if self.webgl2 => Param::Int(s.compare_mode as i64),
            TEXTURE_COMPARE_FUNC if self.webgl2 => Param::Int(s.compare_func as i64),
            TEXTURE_IMMUTABLE_FORMAT if self.webgl2 => Param::Bool(t.immutable.is_some()),
            TEXTURE_IMMUTABLE_LEVELS if self.webgl2 => Param::Int(t.immutable.unwrap_or(0) as i64),
            TEXTURE_MAX_ANISOTROPY_EXT if self.ext("EXT_texture_filter_anisotropic") => {
                Param::Float(s.anisotropy as f64)
            }
            _ => {
                self.err(INVALID_ENUM);
                Param::Null
            }
        }
    }

    /// The face index and texture of an image target.
    fn image_target(&mut self, target: u32, dims: u8) -> Option<(u32, usize)> {
        let ok = match dims {
            2 => matches!(
                target,
                TEXTURE_2D | TEXTURE_CUBE_MAP_POSITIVE_X..=TEXTURE_CUBE_MAP_NEGATIVE_Z
            ),
            _ => self.webgl2 && matches!(target, TEXTURE_3D | TEXTURE_2D_ARRAY),
        };
        if !ok {
            self.err(INVALID_ENUM);
            return None;
        }
        let id = self.bound_texture(target)?;
        let face = if (TEXTURE_CUBE_MAP_POSITIVE_X..=TEXTURE_CUBE_MAP_NEGATIVE_Z).contains(&target)
        {
            (target - TEXTURE_CUBE_MAP_POSITIVE_X) as usize
        } else {
            0
        };
        Some((id, face))
    }

    fn max_size_for(&self, target: u32) -> u32 {
        match target {
            TEXTURE_3D => self.limits.max_3d_texture_size,
            TEXTURE_CUBE_MAP_POSITIVE_X..=TEXTURE_CUBE_MAP_NEGATIVE_Z | TEXTURE_CUBE_MAP => {
                self.limits.max_cube_map_texture_size
            }
            _ => self.limits.max_texture_size,
        }
    }

    /// Makes the service allocation hold `level` of size (w, h, d) and
    /// `storage`; returns false when it cannot (the level is not uploaded:
    /// the texture is incomplete).
    fn ensure_alloc(
        &mut self,
        id: u32,
        level: u32,
        w: u32,
        h: u32,
        d: u32,
        storage: TexFormat,
    ) -> bool {
        let t = &self.textures[&id];
        if t.immutable.is_some() {
            let a = t.alloc.expect("immutable textures are allocated");
            return a.format == storage
                && level < a.levels
                && (a.width >> level).max(1) == w
                && (a.height >> level).max(1) == h;
        }
        let dim = match t.target {
            TEXTURE_CUBE_MAP => TexDim::Cube,
            TEXTURE_3D => TexDim::D3,
            TEXTURE_2D_ARRAY => TexDim::D2Array,
            _ => TexDim::D2,
        };
        // Base size implied by this level.
        let (bw, bh) = (w << level, h << level);
        let bd = if dim == TexDim::D3 { d << level } else { d };
        if let Some(a) = t.alloc
            && a.format == storage
            && level < a.levels
            && (a.width >> level).max(1) == w
            && (a.height >> level).max(1) == h
            && (dim != TexDim::D3 || (a.depth >> level).max(1) == d)
            && (dim != TexDim::D2Array || a.depth == d)
        {
            return true;
        }
        if level != 0 && t.alloc.is_some() {
            // A level inconsistent with level 0: incomplete, not stored.
            return false;
        }
        if bw > self.max_size_for(t.target) || bh > self.max_size_for(t.target) {
            return false;
        }
        let depth = match dim {
            TexDim::Cube => 6,
            TexDim::D2 => 1,
            _ => bd,
        };
        let levels = if dim == TexDim::D2Array {
            mip_count(bw, bh, 1)
        } else {
            mip_count(bw, bh, if dim == TexDim::D3 { bd } else { 1 })
        };
        let desc = TextureDesc {
            dim,
            format: storage,
            width: bw,
            height: bh,
            depth,
            levels,
            samples: 1,
        };
        self.textures.get_mut(&id).expect("exists").alloc = Some(desc);
        self.push(Command::TextureStorage { id, desc });
        true
    }

    /// `texImage2D/3D`.
    #[allow(clippy::too_many_arguments)]
    pub fn tex_image(
        &mut self,
        target: u32,
        level: i64,
        internal: u32,
        w: i64,
        h: i64,
        d: i64,
        border: i64,
        format: u32,
        ty: u32,
        pixels: Pixels<'_>,
    ) {
        if self.lost {
            return;
        }
        let dims = if matches!(target, TEXTURE_3D | TEXTURE_2D_ARRAY) {
            3
        } else {
            2
        };
        let Some((id, face)) = self.image_target(target, dims) else {
            return;
        };
        let (mut w, mut h) = (w, h);
        if let Pixels::Rgba8 { width, height, .. } = pixels {
            w = width as i64;
            h = height as i64;
        }
        if level < 0 || w < 0 || h < 0 || d < 0 || border != 0 || level > 31 {
            self.err(INVALID_VALUE);
            return;
        }
        let max = self.max_size_for(target) as i64;
        if w > max >> level || h > max >> level || d > 2048 {
            self.err(INVALID_VALUE);
            return;
        }
        if dims == 2
            && (TEXTURE_CUBE_MAP_POSITIVE_X..=TEXTURE_CUBE_MAP_NEGATIVE_Z).contains(&target)
            && w != h
        {
            self.err(INVALID_VALUE);
            return;
        }
        let Some(res) = formats::resolve(internal, format, ty, self.webgl2) else {
            self.err(if formats::client_bpp(format, ty).is_some() {
                INVALID_OPERATION
            } else {
                INVALID_ENUM
            });
            return;
        };
        if !self.format_allowed(&res) {
            self.err(INVALID_ENUM);
            return;
        }
        if self.textures[&id].immutable.is_some() {
            self.err(INVALID_OPERATION);
            return;
        }
        if !self.webgl2 && level > 0 && (!is_pot(w as u32) || !is_pot(h as u32)) {
            self.err(INVALID_VALUE);
            return;
        }
        let (w, h, d) = (w as u32, h as u32, d.max(1) as u32);
        let data = match self.texel_data(&pixels, w, h, d, format, ty, res.storage) {
            Ok(v) => v,
            Err(e) => {
                self.err(e);
                return;
            }
        };
        let lvl = Level {
            w,
            h,
            d,
            internal: res.internal,
            storage: res.storage,
            ty,
        };
        {
            let t = self.textures.get_mut(&id).expect("bound");
            let levels = &mut t.faces[face];
            if levels.len() <= level as usize {
                levels.resize(level as usize + 1, None);
            }
            levels[level as usize] = Some(lvl);
        }
        if w == 0 || h == 0 {
            return;
        }
        if !self.ensure_alloc(id, level as u32, w, h, d, res.storage) {
            return;
        }
        if res.storage.is_depth_or_stencil() {
            return;
        }
        let data =
            data.unwrap_or_else(|| vec![0; (w * h * d * res.storage.bytes_per_texel()) as usize]);
        self.push(Command::TexImage {
            id,
            level: level as u32,
            layer: face as u32,
            x: 0,
            y: 0,
            z: 0,
            width: w,
            height: h,
            depth: d,
            data,
        });
    }

    fn format_allowed(&self, r: &Resolved) -> bool {
        match r.ty {
            FLOAT => self.webgl2 || self.ext("OES_texture_float"),
            HALF_FLOAT_OES => !self.webgl2 && self.ext("OES_texture_half_float"),
            UNSIGNED_INT_24_8 | UNSIGNED_INT
                if r.format == DEPTH_COMPONENT || r.format == DEPTH_STENCIL =>
            {
                self.webgl2 || self.ext("WEBGL_depth_texture")
            }
            UNSIGNED_SHORT if r.format == DEPTH_COMPONENT => {
                self.webgl2 || self.ext("WEBGL_depth_texture")
            }
            _ if r.format == SRGB_EXT || r.format == SRGB_ALPHA_EXT => {
                self.webgl2 || self.ext("EXT_sRGB")
            }
            _ => true,
        }
    }

    /// Converts client pixels; `Ok(None)` = zero-filled.
    #[allow(clippy::too_many_arguments)]
    fn texel_data(
        &mut self,
        pixels: &Pixels<'_>,
        w: u32,
        h: u32,
        d: u32,
        format: u32,
        ty: u32,
        storage: TexFormat,
    ) -> Result<Option<Vec<u8>>, u32> {
        match pixels {
            Pixels::Null => Ok(None),
            Pixels::Data(bytes) => {
                if storage.is_depth_or_stencil() {
                    return Ok(None);
                }
                match formats::convert(bytes, w, h, d, format, ty, storage, &self.unpack) {
                    Some(v) => Ok(Some(v)),
                    None => Err(INVALID_OPERATION),
                }
            }
            Pixels::Rgba8 {
                width,
                height,
                data,
            } => {
                if *width != w || *height != h || data.len() < (w * h * 4) as usize {
                    return Err(INVALID_VALUE);
                }
                Ok(Some(formats::convert_rgba8(
                    data,
                    w,
                    h,
                    format,
                    ty,
                    storage,
                    self.unpack.flip_y,
                    self.unpack.premultiply,
                )))
            }
        }
    }

    /// `texSubImage2D/3D`.
    #[allow(clippy::too_many_arguments)]
    pub fn tex_sub_image(
        &mut self,
        target: u32,
        level: i64,
        x: i64,
        y: i64,
        z: i64,
        w: i64,
        h: i64,
        d: i64,
        format: u32,
        ty: u32,
        pixels: Pixels<'_>,
    ) {
        if self.lost {
            return;
        }
        let dims = if matches!(target, TEXTURE_3D | TEXTURE_2D_ARRAY) {
            3
        } else {
            2
        };
        let Some((id, face)) = self.image_target(target, dims) else {
            return;
        };
        let (mut w, mut h) = (w, h);
        if let Pixels::Rgba8 { width, height, .. } = pixels {
            w = width as i64;
            h = height as i64;
        }
        if level < 0 || x < 0 || y < 0 || z < 0 || w < 0 || h < 0 || d < 0 || level > 31 {
            self.err(INVALID_VALUE);
            return;
        }
        let Some(lvl) = self.textures[&id]
            .faces
            .get(face)
            .and_then(|l| l.get(level as usize))
            .copied()
            .flatten()
        else {
            self.err(INVALID_OPERATION);
            return;
        };
        let d = d.max(1);
        if x + w > lvl.w as i64 || y + h > lvl.h as i64 || z + d > lvl.d as i64 {
            self.err(INVALID_VALUE);
            return;
        }
        // The format/type must be compatible with the level.
        let compatible = match formats::resolve(lvl.internal, format, ty, self.webgl2) {
            Some(r) => r.storage == lvl.storage,
            None => formats::resolve(format, format, ty, self.webgl2)
                .is_some_and(|r| r.storage == lvl.storage),
        };
        if !compatible {
            self.err(INVALID_OPERATION);
            return;
        }
        let (w, h, d) = (w as u32, h as u32, d as u32);
        let data = match self.texel_data(&pixels, w, h, d, format, ty, lvl.storage) {
            Ok(Some(v)) => v,
            Ok(None) => {
                self.err(INVALID_VALUE);
                return;
            }
            Err(e) => {
                self.err(e);
                return;
            }
        };
        if w == 0 || h == 0 {
            return;
        }
        // Only levels the allocation holds are uploaded.
        let held = self.textures[&id].alloc.is_some_and(|a| {
            a.format == lvl.storage
                && (level as u32) < a.levels
                && (a.width >> level).max(1) == lvl.w
                && (a.height >> level).max(1) == lvl.h
        });
        if !held || lvl.storage.is_depth_or_stencil() {
            return;
        }
        let (layer, zz) = if target == TEXTURE_3D {
            (0, z as u32)
        } else if target == TEXTURE_2D_ARRAY {
            (z as u32, 0)
        } else {
            (face as u32, 0)
        };
        self.push(Command::TexImage {
            id,
            level: level as u32,
            layer,
            x: x as u32,
            y: y as u32,
            z: zz,
            width: w,
            height: h,
            depth: d,
            data,
        });
    }

    /// `texStorage2D/3D`.
    pub fn tex_storage(&mut self, target: u32, levels: i64, internal: u32, w: i64, h: i64, d: i64) {
        if self.lost {
            return;
        }
        if !self.webgl2
            || !matches!(
                target,
                TEXTURE_2D | TEXTURE_CUBE_MAP | TEXTURE_3D | TEXTURE_2D_ARRAY
            )
        {
            self.err(INVALID_ENUM);
            return;
        }
        let Some(id) = self.bound_texture(target) else {
            return;
        };
        if levels < 1 || w < 1 || h < 1 || d < 1 {
            self.err(INVALID_VALUE);
            return;
        }
        let Some((storage, _, _)) = formats::sized_storage(internal) else {
            self.err(INVALID_ENUM);
            return;
        };
        let (w, h, d, levels) = (w as u32, h as u32, d as u32, levels as u32);
        let dim = match target {
            TEXTURE_CUBE_MAP => TexDim::Cube,
            TEXTURE_3D => TexDim::D3,
            TEXTURE_2D_ARRAY => TexDim::D2Array,
            _ => TexDim::D2,
        };
        let max_levels = mip_count(w, h, if dim == TexDim::D3 { d } else { 1 });
        if levels > max_levels
            || w > self.max_size_for(target)
            || h > self.max_size_for(target)
            || (dim == TexDim::Cube && w != h)
        {
            self.err(INVALID_OPERATION);
            return;
        }
        if self.textures[&id].immutable.is_some() {
            self.err(INVALID_OPERATION);
            return;
        }
        let depth = match dim {
            TexDim::Cube => 6,
            TexDim::D2 => 1,
            _ => d,
        };
        let desc = TextureDesc {
            dim,
            format: storage,
            width: w,
            height: h,
            depth,
            levels,
            samples: 1,
        };
        let t = self.textures.get_mut(&id).expect("bound");
        t.immutable = Some(levels);
        t.alloc = Some(desc);
        let nfaces = t.faces.len();
        for face in 0..nfaces {
            t.faces[face] = (0..levels)
                .map(|l| {
                    Some(Level {
                        w: (w >> l).max(1),
                        h: (h >> l).max(1),
                        d: if dim == TexDim::D3 {
                            (d >> l).max(1)
                        } else if dim == TexDim::D2Array {
                            d
                        } else {
                            1
                        },
                        internal,
                        storage,
                        ty: 0,
                    })
                })
                .collect();
        }
        self.push(Command::TextureStorage { id, desc });
    }

    pub fn generate_mipmap(&mut self, target: u32) {
        if self.lost {
            return;
        }
        if !matches!(target, TEXTURE_2D | TEXTURE_CUBE_MAP)
            && !(self.webgl2 && matches!(target, TEXTURE_3D | TEXTURE_2D_ARRAY))
        {
            self.err(INVALID_ENUM);
            return;
        }
        let Some(id) = self.bound_texture(target) else {
            return;
        };
        let t = self.textures[&id].clone();
        let Some(base) = t.faces.first().and_then(|l| l.first()).copied().flatten() else {
            self.err(INVALID_OPERATION);
            return;
        };
        if (!self.webgl2 && (!is_pot(base.w) || !is_pot(base.h)))
            || base.storage.is_depth_or_stencil()
            || base.storage.integer().is_some()
        {
            self.err(INVALID_OPERATION);
            return;
        }
        if t.faces
            .iter()
            .any(|f| f.first().copied().flatten() != Some(base))
        {
            self.err(INVALID_OPERATION);
            return;
        }
        // Make sure the full chain is allocated, then mark all levels.
        if !self.ensure_alloc(id, 0, base.w, base.h, base.d, base.storage) {
            return;
        }
        let Some(a) = self.textures[&id].alloc else {
            return;
        };
        let tm = self.textures.get_mut(&id).expect("bound");
        for f in &mut tm.faces {
            f.resize(a.levels as usize, None);
            for l in 1..a.levels {
                f[l as usize] = Some(Level {
                    w: (base.w >> l).max(1),
                    h: (base.h >> l).max(1),
                    d: if a.dim == TexDim::D3 {
                        (base.d >> l).max(1)
                    } else {
                        base.d
                    },
                    ..base
                });
            }
        }
        self.push(Command::GenerateMipmap { id });
    }

    /// `copyTexImage2D` / `copyTexSubImage2D` (`sub`: the level exists).
    #[allow(clippy::too_many_arguments)]
    pub fn copy_tex_image(
        &mut self,
        target: u32,
        level: i64,
        internal: u32,
        dx: i64,
        dy: i64,
        x: i64,
        y: i64,
        w: i64,
        h: i64,
        sub: bool,
    ) {
        if self.lost {
            return;
        }
        let Some((id, face)) = self.image_target(target, 2) else {
            return;
        };
        if level < 0 || w < 0 || h < 0 || level > 31 {
            self.err(INVALID_VALUE);
            return;
        }
        if self.check_framebuffer(self.read_fb) != FRAMEBUFFER_COMPLETE {
            self.err(INVALID_FRAMEBUFFER_OPERATION);
            return;
        }
        let read_format = self.read_format();
        if !sub {
            let Some(res) = formats::resolve(internal, internal, UNSIGNED_BYTE, self.webgl2)
                .or_else(|| {
                    formats::sized_storage(internal).map(|(s, f, t)| Resolved {
                        storage: s,
                        internal,
                        format: f,
                        ty: t,
                    })
                })
            else {
                self.err(INVALID_ENUM);
                return;
            };
            let lvl = Level {
                w: w as u32,
                h: h as u32,
                d: 1,
                internal: res.internal,
                storage: res.storage,
                ty: res.ty,
            };
            {
                let t = self.textures.get_mut(&id).expect("bound");
                if t.immutable.is_some() {
                    self.err(INVALID_OPERATION);
                    return;
                }
                let levels = &mut t.faces[face];
                if levels.len() <= level as usize {
                    levels.resize(level as usize + 1, None);
                }
                levels[level as usize] = Some(lvl);
            }
            if w == 0
                || h == 0
                || !self.ensure_alloc(id, level as u32, w as u32, h as u32, 1, res.storage)
            {
                return;
            }
            if Some(res.storage) != read_format {
                // Conversions between formats are not supported: zeros.
                let data = vec![0; (w * h) as usize * res.storage.bytes_per_texel() as usize];
                self.push(Command::TexImage {
                    id,
                    level: level as u32,
                    layer: face as u32,
                    x: 0,
                    y: 0,
                    z: 0,
                    width: w as u32,
                    height: h as u32,
                    depth: 1,
                    data,
                });
                return;
            }
        } else {
            let Some(lvl) = self.textures[&id]
                .faces
                .get(face)
                .and_then(|l| l.get(level as usize))
                .copied()
                .flatten()
            else {
                self.err(INVALID_OPERATION);
                return;
            };
            if dx < 0 || dy < 0 || dx + w > lvl.w as i64 || dy + h > lvl.h as i64 {
                self.err(INVALID_VALUE);
                return;
            }
        }
        let framebuffer = self.service_fb(self.read_fb);
        self.push(Command::CopyTexImage {
            id,
            level: level as u32,
            layer: face as u32,
            x: dx.max(0) as u32,
            y: dy.max(0) as u32,
            framebuffer,
            src: [x as i32, y as i32, w as i32, h as i32],
        });
    }

    fn read_format(&self) -> Option<TexFormat> {
        match self.read_fb {
            None => Some(TexFormat::Rgba8),
            Some(f) => {
                let fb = self.framebuffers.get(&f)?;
                let idx = (fb.read_buffer.checked_sub(COLOR_ATTACHMENT0)? as usize).min(3);
                self.att_format(fb.color[idx]?)
            }
        }
    }

    // ---- renderbuffers & framebuffers ----

    pub fn bind_renderbuffer(&mut self, target: u32, id: Option<u32>) {
        if target != RENDERBUFFER {
            self.err(INVALID_ENUM);
            return;
        }
        if let Some(id) = id {
            match self.renderbuffers.get_mut(&id) {
                Some(r) => r.ever_bound = true,
                None => {
                    self.err(INVALID_OPERATION);
                    return;
                }
            }
        }
        self.renderbuffer = id;
    }

    pub fn renderbuffer_storage(
        &mut self,
        target: u32,
        samples: i64,
        internal: u32,
        w: i64,
        h: i64,
    ) {
        if self.lost {
            return;
        }
        if target != RENDERBUFFER {
            self.err(INVALID_ENUM);
            return;
        }
        let Some(id) = self.renderbuffer else {
            self.err(INVALID_OPERATION);
            return;
        };
        if w < 0 || h < 0 || samples < 0 {
            self.err(INVALID_VALUE);
            return;
        }
        if w > self.limits.max_renderbuffer_size as i64
            || h > self.limits.max_renderbuffer_size as i64
        {
            self.err(INVALID_VALUE);
            return;
        }
        let storage = match internal {
            RGBA4 | RGB565 | RGB5_A1 => Some(TexFormat::Rgba8),
            DEPTH_COMPONENT16 => Some(TexFormat::Depth16),
            STENCIL_INDEX8 | DEPTH_STENCIL => Some(TexFormat::Depth24Stencil8),
            _ if self.webgl2 => formats::sized_storage(internal).map(|s| s.0),
            SRGB8_ALPHA8 if self.ext("EXT_sRGB") => Some(TexFormat::Rgba8Srgb),
            RGBA32F if self.ext("WEBGL_color_buffer_float") => Some(TexFormat::Rgba32F),
            RGBA16F | RGB16F if self.ext("EXT_color_buffer_half_float") => Some(TexFormat::Rgba16F),
            _ => None,
        };
        let Some(storage) = storage else {
            self.err(INVALID_ENUM);
            return;
        };
        if samples as u32 > self.limits.max_samples {
            self.err(INVALID_OPERATION);
            return;
        }
        let internal = if internal == DEPTH_STENCIL && self.webgl2 {
            DEPTH24_STENCIL8
        } else {
            internal
        };
        let r = self.renderbuffers.get_mut(&id).expect("bound");
        *r = Renderbuffer {
            internal,
            storage: Some(storage),
            w: w as u32,
            h: h as u32,
            samples: samples as u32,
            ever_bound: true,
        };
        if w > 0 && h > 0 {
            self.push(Command::Renderbuffer {
                id,
                format: storage,
                width: w as u32,
                height: h as u32,
                samples: samples as u32,
            });
        }
        self.resend_framebuffers_using(Att::Renderbuffer(id));
    }

    pub fn get_renderbuffer_parameter(&mut self, target: u32, pname: u32) -> Param {
        if target != RENDERBUFFER {
            self.err(INVALID_ENUM);
            return Param::Null;
        }
        let Some(id) = self.renderbuffer else {
            self.err(INVALID_OPERATION);
            return Param::Null;
        };
        let r = self.renderbuffers[&id];
        let bits = r.storage.map(format_bits).unwrap_or_default();
        match pname {
            RENDERBUFFER_WIDTH => Param::Int(r.w as i64),
            RENDERBUFFER_HEIGHT => Param::Int(r.h as i64),
            RENDERBUFFER_INTERNAL_FORMAT => Param::Int(r.internal as i64),
            RENDERBUFFER_SAMPLES if self.webgl2 => Param::Int(r.samples as i64),
            RENDERBUFFER_RED_SIZE => Param::Int(bits[0] as i64),
            RENDERBUFFER_GREEN_SIZE => Param::Int(bits[1] as i64),
            RENDERBUFFER_BLUE_SIZE => Param::Int(bits[2] as i64),
            RENDERBUFFER_ALPHA_SIZE => Param::Int(bits[3] as i64),
            RENDERBUFFER_DEPTH_SIZE => Param::Int(bits[4] as i64),
            RENDERBUFFER_STENCIL_SIZE => Param::Int(bits[5] as i64),
            _ => {
                self.err(INVALID_ENUM);
                Param::Null
            }
        }
    }

    pub fn bind_framebuffer(&mut self, target: u32, id: Option<u32>) {
        if self.lost {
            return;
        }
        let ok = target == FRAMEBUFFER
            || (self.webgl2 && matches!(target, READ_FRAMEBUFFER | DRAW_FRAMEBUFFER));
        if !ok {
            self.err(INVALID_ENUM);
            return;
        }
        if let Some(id) = id {
            match self.framebuffers.get_mut(&id) {
                Some(f) => f.ever_bound = true,
                None => {
                    self.err(INVALID_OPERATION);
                    return;
                }
            }
        }
        if target != READ_FRAMEBUFFER {
            self.draw_fb = id;
        }
        if target != DRAW_FRAMEBUFFER {
            self.read_fb = id;
        }
    }

    fn fb_for(&mut self, target: u32) -> Option<u32> {
        let id = match target {
            FRAMEBUFFER => self.draw_fb,
            DRAW_FRAMEBUFFER if self.webgl2 => self.draw_fb,
            READ_FRAMEBUFFER if self.webgl2 => self.read_fb,
            _ => {
                self.err(INVALID_ENUM);
                return None;
            }
        };
        if id.is_none() {
            self.err(INVALID_OPERATION);
        }
        id
    }

    fn set_attachment(&mut self, fb: u32, attachment: u32, a: Option<Att>) -> bool {
        let max_color = if self.webgl2 { 4 } else { 1 };
        let f = self.framebuffers.get_mut(&fb).expect("bound");
        match attachment {
            DEPTH_ATTACHMENT => f.depth = a,
            STENCIL_ATTACHMENT => f.stencil = a,
            DEPTH_STENCIL_ATTACHMENT => {
                f.depth = a;
                f.stencil = a;
            }
            c if (COLOR_ATTACHMENT0..COLOR_ATTACHMENT0 + max_color).contains(&c) => {
                f.color[(c - COLOR_ATTACHMENT0) as usize] = a
            }
            _ => {
                self.err(INVALID_ENUM);
                return false;
            }
        }
        true
    }

    pub fn framebuffer_texture(
        &mut self,
        target: u32,
        attachment: u32,
        textarget: u32,
        texture: Option<u32>,
        level: i64,
        layer: i64,
    ) {
        if self.lost {
            return;
        }
        let Some(fb) = self.fb_for(target) else {
            return;
        };
        let att = match texture {
            None => None,
            Some(t) => {
                let Some(tex) = self.textures.get(&t) else {
                    self.err(INVALID_OPERATION);
                    return;
                };
                // 0: `framebufferTextureLayer()`, whose texture must be a
                // 3D or 2D array texture.
                let textarget = match textarget {
                    0 if matches!(tex.target, TEXTURE_3D | TEXTURE_2D_ARRAY) => tex.target,
                    0 => {
                        self.err(INVALID_OPERATION);
                        return;
                    }
                    t => t,
                };
                let face_ok = match textarget {
                    TEXTURE_2D => tex.target == TEXTURE_2D,
                    TEXTURE_CUBE_MAP_POSITIVE_X..=TEXTURE_CUBE_MAP_NEGATIVE_Z => {
                        tex.target == TEXTURE_CUBE_MAP
                    }
                    TEXTURE_3D | TEXTURE_2D_ARRAY => tex.target == textarget,
                    _ => {
                        self.err(INVALID_ENUM);
                        return;
                    }
                };
                if !face_ok {
                    self.err(INVALID_OPERATION);
                    return;
                }
                if level < 0 || layer < 0 || (!self.webgl2 && level != 0) {
                    self.err(INVALID_VALUE);
                    return;
                }
                let layer = if (TEXTURE_CUBE_MAP_POSITIVE_X..=TEXTURE_CUBE_MAP_NEGATIVE_Z)
                    .contains(&textarget)
                {
                    textarget - TEXTURE_CUBE_MAP_POSITIVE_X
                } else {
                    layer as u32
                };
                Some(Att::Texture {
                    id: t,
                    level: level as u32,
                    layer,
                    target: textarget,
                })
            }
        };
        if self.set_attachment(fb, attachment, att) {
            self.send_framebuffer(fb);
        }
    }

    pub fn framebuffer_renderbuffer(
        &mut self,
        target: u32,
        attachment: u32,
        rbtarget: u32,
        rb: Option<u32>,
    ) {
        if self.lost {
            return;
        }
        if rbtarget != RENDERBUFFER {
            self.err(INVALID_ENUM);
            return;
        }
        let Some(fb) = self.fb_for(target) else {
            return;
        };
        if let Some(r) = rb
            && !self.renderbuffers.contains_key(&r)
        {
            self.err(INVALID_OPERATION);
            return;
        }
        if self.set_attachment(fb, attachment, rb.map(Att::Renderbuffer)) {
            self.send_framebuffer(fb);
        }
    }

    fn resend_framebuffers_using(&mut self, att: Att) {
        let ids: Vec<u32> = self
            .framebuffers
            .iter()
            .filter(|(_, f)| {
                f.color
                    .iter()
                    .chain([&f.depth, &f.stencil])
                    .any(|a| *a == Some(att))
            })
            .map(|(k, _)| *k)
            .collect();
        for id in ids {
            if let Some(f) = self.framebuffers.get_mut(&id) {
                f.sent = None;
            }
            self.send_framebuffer(id);
        }
    }

    fn service_att(a: Att) -> Attachment {
        match a {
            Att::Texture {
                id, level, layer, ..
            } => Attachment::Texture {
                texture: id,
                level,
                layer,
            },
            Att::Renderbuffer(r) => Attachment::Renderbuffer(r),
        }
    }

    fn send_framebuffer(&mut self, fb: u32) {
        let f = &self.framebuffers[&fb];
        let color: Vec<Option<Attachment>> =
            f.color.iter().map(|a| a.map(Self::service_att)).collect();
        let ds = f.depth.or(f.stencil).map(Self::service_att);
        let desc = (color, ds);
        if f.sent.as_ref() == Some(&desc) {
            return;
        }
        self.framebuffers.get_mut(&fb).expect("exists").sent = Some(desc.clone());
        self.push(Command::Framebuffer {
            id: fb,
            color: desc.0,
            depth_stencil: desc.1,
        });
    }

    /// The service framebuffer of a GL binding (sent if needed).
    fn service_fb(&mut self, fb: Option<u32>) -> Option<u32> {
        let fb = fb?;
        self.send_framebuffer(fb);
        Some(fb)
    }

    fn att_format(&self, a: Att) -> Option<TexFormat> {
        match a {
            Att::Texture {
                id, level, layer, ..
            } => {
                let t = self.textures.get(&id)?;
                let face = if t.target == TEXTURE_CUBE_MAP {
                    layer as usize
                } else {
                    0
                };
                t.faces
                    .get(face)?
                    .get(level as usize)
                    .copied()
                    .flatten()
                    .map(|l| l.storage)
            }
            Att::Renderbuffer(r) => self.renderbuffers.get(&r)?.storage,
        }
    }

    fn att_size(&self, a: Att) -> Option<(u32, u32, u32)> {
        match a {
            Att::Texture {
                id, level, layer, ..
            } => {
                let t = self.textures.get(&id)?;
                let face = if t.target == TEXTURE_CUBE_MAP {
                    layer as usize
                } else {
                    0
                };
                let l = t.faces.get(face)?.get(level as usize).copied().flatten()?;
                if t.target != TEXTURE_CUBE_MAP && layer >= l.d {
                    return None;
                }
                Some((l.w, l.h, 1))
            }
            Att::Renderbuffer(r) => {
                let r = self.renderbuffers.get(&r)?;
                Some((r.w, r.h, r.samples.max(1)))
            }
        }
    }

    fn check_framebuffer(&self, fb: Option<u32>) -> u32 {
        let Some(fb) = fb else {
            return FRAMEBUFFER_COMPLETE;
        };
        let Some(f) = self.framebuffers.get(&fb) else {
            return FRAMEBUFFER_UNSUPPORTED;
        };
        let mut size = None;
        let mut samples = None;
        let mut any = false;
        for (i, a) in f.color.iter().enumerate() {
            let Some(a) = a else { continue };
            any = true;
            let Some(fmt) = self.att_format(*a) else {
                return FRAMEBUFFER_INCOMPLETE_ATTACHMENT;
            };
            if !color_renderable(fmt, self) {
                return FRAMEBUFFER_INCOMPLETE_ATTACHMENT;
            }
            let Some((w, h, s)) = self.att_size(*a) else {
                return FRAMEBUFFER_INCOMPLETE_ATTACHMENT;
            };
            if w == 0 || h == 0 {
                return FRAMEBUFFER_INCOMPLETE_ATTACHMENT;
            }
            if *size.get_or_insert((w, h)) != (w, h) && !self.webgl2 {
                return FRAMEBUFFER_INCOMPLETE_DIMENSIONS;
            }
            if *samples.get_or_insert(s) != s {
                return FRAMEBUFFER_INCOMPLETE_MULTISAMPLE;
            }
            let _ = i;
        }
        for (a, need_depth) in [(f.depth, true), (f.stencil, false)] {
            let Some(a) = a else { continue };
            any = true;
            let Some(fmt) = self.att_format(a) else {
                return FRAMEBUFFER_INCOMPLETE_ATTACHMENT;
            };
            if (need_depth && !fmt.has_depth()) || (!need_depth && !fmt.has_stencil()) {
                return FRAMEBUFFER_INCOMPLETE_ATTACHMENT;
            }
            let Some((w, h, s)) = self.att_size(a) else {
                return FRAMEBUFFER_INCOMPLETE_ATTACHMENT;
            };
            if w == 0 || h == 0 {
                return FRAMEBUFFER_INCOMPLETE_ATTACHMENT;
            }
            if *size.get_or_insert((w, h)) != (w, h) && !self.webgl2 {
                return FRAMEBUFFER_INCOMPLETE_DIMENSIONS;
            }
            if *samples.get_or_insert(s) != s {
                return FRAMEBUFFER_INCOMPLETE_MULTISAMPLE;
            }
        }
        if let (Some(d), Some(s)) = (f.depth, f.stencil)
            && d != s
        {
            return FRAMEBUFFER_UNSUPPORTED;
        }
        if !any {
            return FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT;
        }
        FRAMEBUFFER_COMPLETE
    }

    pub fn check_framebuffer_status(&mut self, target: u32) -> u32 {
        if self.lost {
            return FRAMEBUFFER_UNSUPPORTED;
        }
        let fb = match target {
            FRAMEBUFFER => self.draw_fb,
            DRAW_FRAMEBUFFER if self.webgl2 => self.draw_fb,
            READ_FRAMEBUFFER if self.webgl2 => self.read_fb,
            _ => {
                self.err(INVALID_ENUM);
                return 0;
            }
        };
        self.check_framebuffer(fb)
    }

    pub fn get_framebuffer_attachment_parameter(
        &mut self,
        target: u32,
        attachment: u32,
        pname: u32,
    ) -> Param {
        let fb = match target {
            FRAMEBUFFER | DRAW_FRAMEBUFFER => self.draw_fb,
            READ_FRAMEBUFFER => self.read_fb,
            _ => {
                self.err(INVALID_ENUM);
                return Param::Null;
            }
        };
        let Some(fb) = fb else {
            // Default framebuffer (WebGL 2).
            if !self.webgl2 {
                self.err(INVALID_OPERATION);
                return Param::Null;
            }
            return match pname {
                FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE => Param::Int(FRAMEBUFFER_DEFAULT as i64),
                FRAMEBUFFER_ATTACHMENT_RED_SIZE
                | FRAMEBUFFER_ATTACHMENT_GREEN_SIZE
                | FRAMEBUFFER_ATTACHMENT_BLUE_SIZE => Param::Int(8),
                FRAMEBUFFER_ATTACHMENT_ALPHA_SIZE => {
                    Param::Int(if self.attrs.alpha { 8 } else { 0 })
                }
                FRAMEBUFFER_ATTACHMENT_DEPTH_SIZE => {
                    Param::Int(if self.attrs.depth { 24 } else { 0 })
                }
                FRAMEBUFFER_ATTACHMENT_STENCIL_SIZE => {
                    Param::Int(if self.attrs.stencil { 8 } else { 0 })
                }
                FRAMEBUFFER_ATTACHMENT_COMPONENT_TYPE => Param::Int(UNSIGNED_NORMALIZED as i64),
                FRAMEBUFFER_ATTACHMENT_COLOR_ENCODING => Param::Int(LINEAR as i64),
                _ => {
                    self.err(INVALID_ENUM);
                    Param::Null
                }
            };
        };
        let f = &self.framebuffers[&fb];
        let a = match attachment {
            DEPTH_ATTACHMENT => f.depth,
            STENCIL_ATTACHMENT => f.stencil,
            DEPTH_STENCIL_ATTACHMENT => f.depth,
            c if (COLOR_ATTACHMENT0..COLOR_ATTACHMENT0 + 4).contains(&c) => {
                f.color[(c - COLOR_ATTACHMENT0) as usize]
            }
            _ => {
                self.err(INVALID_ENUM);
                return Param::Null;
            }
        };
        let Some(a) = a else {
            return match pname {
                FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE => Param::Int(NONE as i64),
                _ => {
                    self.err(INVALID_ENUM);
                    Param::Null
                }
            };
        };
        let bits = self.att_format(a).map(format_bits).unwrap_or_default();
        match pname {
            FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE => Param::Int(match a {
                Att::Texture { .. } => TEXTURE,
                Att::Renderbuffer(_) => RENDERBUFFER,
            } as i64),
            FRAMEBUFFER_ATTACHMENT_OBJECT_NAME => match a {
                Att::Texture { id, .. } => Param::Object("texture", id),
                Att::Renderbuffer(r) => Param::Object("renderbuffer", r),
            },
            FRAMEBUFFER_ATTACHMENT_TEXTURE_LEVEL => match a {
                Att::Texture { level, .. } => Param::Int(level as i64),
                _ => Param::Null,
            },
            FRAMEBUFFER_ATTACHMENT_TEXTURE_CUBE_MAP_FACE => match a {
                Att::Texture { target, .. }
                    if (TEXTURE_CUBE_MAP_POSITIVE_X..=TEXTURE_CUBE_MAP_NEGATIVE_Z)
                        .contains(&target) =>
                {
                    Param::Int(target as i64)
                }
                _ => Param::Int(0),
            },
            FRAMEBUFFER_ATTACHMENT_TEXTURE_LAYER if self.webgl2 => match a {
                Att::Texture { layer, .. } => Param::Int(layer as i64),
                _ => Param::Null,
            },
            FRAMEBUFFER_ATTACHMENT_RED_SIZE => Param::Int(bits[0] as i64),
            FRAMEBUFFER_ATTACHMENT_GREEN_SIZE => Param::Int(bits[1] as i64),
            FRAMEBUFFER_ATTACHMENT_BLUE_SIZE => Param::Int(bits[2] as i64),
            FRAMEBUFFER_ATTACHMENT_ALPHA_SIZE => Param::Int(bits[3] as i64),
            FRAMEBUFFER_ATTACHMENT_DEPTH_SIZE => Param::Int(bits[4] as i64),
            FRAMEBUFFER_ATTACHMENT_STENCIL_SIZE => Param::Int(bits[5] as i64),
            FRAMEBUFFER_ATTACHMENT_COMPONENT_TYPE => {
                Param::Int(match self.att_format(a).and_then(|f| f.integer()) {
                    Some(true) => INT,
                    Some(false) => UNSIGNED_INT,
                    None if self.att_format(a).is_some_and(|f| {
                        matches!(
                            f,
                            TexFormat::R16F
                                | TexFormat::Rg16F
                                | TexFormat::Rgba16F
                                | TexFormat::R32F
                                | TexFormat::Rg32F
                                | TexFormat::Rgba32F
                        )
                    }) =>
                    {
                        FLOAT
                    }
                    None => UNSIGNED_NORMALIZED,
                } as i64)
            }
            FRAMEBUFFER_ATTACHMENT_COLOR_ENCODING => {
                Param::Int(if self.att_format(a) == Some(TexFormat::Rgba8Srgb) {
                    SRGB
                } else {
                    LINEAR
                } as i64)
            }
            _ => {
                self.err(INVALID_ENUM);
                Param::Null
            }
        }
    }

    pub fn draw_buffers(&mut self, bufs: &[u32]) {
        if self.lost {
            return;
        }
        match self.draw_fb {
            None => {
                if bufs.len() != 1 || !matches!(bufs[0], BACK | NONE) {
                    self.err(INVALID_OPERATION);
                    return;
                }
                self.default_draw_buffer = bufs[0];
            }
            Some(fb) => {
                if bufs.len() > 4 {
                    self.err(INVALID_VALUE);
                    return;
                }
                for (i, b) in bufs.iter().enumerate() {
                    if *b != NONE && *b != COLOR_ATTACHMENT0 + i as u32 {
                        self.err(INVALID_OPERATION);
                        return;
                    }
                }
                let f = self.framebuffers.get_mut(&fb).expect("bound");
                f.draw_buffers = [NONE; 4];
                for (i, b) in bufs.iter().enumerate() {
                    f.draw_buffers[i] = *b;
                }
            }
        }
    }

    pub fn read_buffer(&mut self, src: u32) {
        match self.read_fb {
            None => {
                if !matches!(src, BACK | NONE) {
                    self.err(INVALID_OPERATION);
                    return;
                }
                self.default_read_buffer = src;
            }
            Some(fb) => {
                if src != NONE && !(COLOR_ATTACHMENT0..COLOR_ATTACHMENT0 + 4).contains(&src) {
                    self.err(INVALID_OPERATION);
                    return;
                }
                self.framebuffers.get_mut(&fb).expect("bound").read_buffer = src;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn blit_framebuffer(&mut self, src: [i32; 4], dst: [i32; 4], mask: u32, filter: u32) {
        if self.lost {
            return;
        }
        if mask & !(COLOR_BUFFER_BIT | DEPTH_BUFFER_BIT | STENCIL_BUFFER_BIT) != 0
            || !matches!(filter, NEAREST | LINEAR)
        {
            self.err(INVALID_VALUE);
            return;
        }
        if self.check_framebuffer(self.read_fb) != FRAMEBUFFER_COMPLETE
            || self.check_framebuffer(self.draw_fb) != FRAMEBUFFER_COMPLETE
        {
            self.err(INVALID_FRAMEBUFFER_OPERATION);
            return;
        }
        let read = self.service_fb(self.read_fb);
        let draw = self.service_fb(self.draw_fb);
        self.push(Command::BlitFramebuffer {
            read,
            draw,
            src,
            dst,
            color: mask & COLOR_BUFFER_BIT != 0,
            depth: mask & DEPTH_BUFFER_BIT != 0,
            stencil: mask & STENCIL_BUFFER_BIT != 0,
            linear: filter == LINEAR,
        });
        if draw.is_none() {
            self.drawn = true;
        }
    }

    // ---- shaders and programs ----

    pub fn shader_source(&mut self, id: u32, src: String) {
        match self.shaders.get_mut(&id) {
            Some(s) => s.source = src,
            None => self.err(INVALID_VALUE),
        }
    }

    pub fn compile_shader(&mut self, id: u32) {
        let opts = glsl::CompileOptions {
            webgl2: self.webgl2,
            macros: self.shader_macros(),
        };
        let Some(s) = self.shaders.get_mut(&id) else {
            self.err(INVALID_VALUE);
            return;
        };
        let stage = if s.kind == VERTEX_SHADER {
            Stage::Vertex
        } else {
            Stage::Fragment
        };
        match glsl::compile(&s.source, stage, &opts) {
            Ok(c) => {
                s.compiled = Some(c);
                s.log.clear();
                s.compile_status = true;
            }
            Err(log) => {
                if std::env::var_os("RUSTOMIUM_WEBGL_DEBUG").is_some() {
                    eprintln!("rustomium: WebGL shader compile failed:\n{log}");
                }
                s.compiled = None;
                s.log = log;
                s.compile_status = false;
            }
        }
    }

    fn shader_macros(&self) -> Vec<String> {
        let mut m = Vec::new();
        let pairs = [
            ("OES_standard_derivatives", "GL_OES_standard_derivatives"),
            ("EXT_frag_depth", "GL_EXT_frag_depth"),
            ("EXT_shader_texture_lod", "GL_EXT_shader_texture_lod"),
        ];
        for (e, mac) in pairs {
            if self.ext(e) && !self.webgl2 {
                m.push(mac.to_string());
            }
        }
        m
    }

    pub fn get_shader_parameter(&mut self, id: u32, pname: u32) -> Param {
        let Some(s) = self.shaders.get(&id) else {
            self.err(INVALID_VALUE);
            return Param::Null;
        };
        match pname {
            SHADER_TYPE => Param::Int(s.kind as i64),
            DELETE_STATUS => Param::Bool(s.deleted),
            COMPILE_STATUS => Param::Bool(s.compile_status),
            COMPLETION_STATUS_KHR => Param::Bool(true),
            _ => {
                self.err(INVALID_ENUM);
                Param::Null
            }
        }
    }

    pub fn get_shader_info_log(&mut self, id: u32) -> Option<String> {
        match self.shaders.get(&id) {
            Some(s) => Some(s.log.clone()),
            None => {
                self.err(INVALID_VALUE);
                None
            }
        }
    }

    pub fn get_shader_source(&mut self, id: u32) -> Option<String> {
        self.shaders.get(&id).map(|s| s.source.clone())
    }

    pub fn attach_shader(&mut self, program: u32, shader: u32) {
        let Some(kind) = self.shaders.get(&shader).map(|s| s.kind) else {
            self.err(INVALID_VALUE);
            return;
        };
        let shaders = &self.shaders;
        let Some(p) = self.programs.get_mut(&program) else {
            self.err(INVALID_VALUE);
            return;
        };
        if p.shaders.contains(&shader)
            || p.shaders
                .iter()
                .any(|s| shaders.get(s).is_some_and(|x| x.kind == kind))
        {
            self.error = if self.error == NO_ERROR {
                INVALID_OPERATION
            } else {
                self.error
            };
            return;
        }
        p.shaders.push(shader);
    }

    pub fn detach_shader(&mut self, program: u32, shader: u32) {
        let Some(p) = self.programs.get_mut(&program) else {
            self.err(INVALID_VALUE);
            return;
        };
        let Some(i) = p.shaders.iter().position(|s| *s == shader) else {
            self.err(INVALID_OPERATION);
            return;
        };
        p.shaders.remove(i);
        if self.shaders.get(&shader).is_some_and(|s| s.deleted)
            && !self.programs.values().any(|p| p.shaders.contains(&shader))
        {
            self.shaders.remove(&shader);
        }
    }

    pub fn get_attached_shaders(&mut self, program: u32) -> Option<Vec<u32>> {
        self.programs.get(&program).map(|p| p.shaders.clone())
    }

    pub fn bind_attrib_location(&mut self, program: u32, index: u32, name: String) {
        if index >= self.limits.max_vertex_attribs {
            self.err(INVALID_VALUE);
            return;
        }
        if name.starts_with("gl_") || name.starts_with("webgl_") || name.starts_with("_webgl_") {
            self.err(INVALID_OPERATION);
            return;
        }
        match self.programs.get_mut(&program) {
            Some(p) => {
                p.bound.insert(name, index);
            }
            None => self.err(INVALID_VALUE),
        }
    }

    pub fn link_program(&mut self, id: u32) {
        if self.lost {
            return;
        }
        let Some(p) = self.programs.get(&id) else {
            self.err(INVALID_VALUE);
            return;
        };
        let mut vs = None;
        let mut fs = None;
        for s in &p.shaders {
            if let Some(sh) = self.shaders.get(s) {
                match sh.kind {
                    VERTEX_SHADER => vs = sh.compiled.clone(),
                    _ => fs = sh.compiled.clone(),
                }
            }
        }
        let bound = p.bound.clone();
        let result = match (vs, fs) {
            (Some(v), Some(f)) => glsl::link(&v, &f, &bound, self.limits.max_vertex_attribs),
            _ => Err("ERROR: a compiled vertex and fragment shader must be attached\n".to_string()),
        };
        let p = self.programs.get_mut(&id).expect("exists");
        p.generation += 1;
        let generation = p.generation;
        let old = p.linked.take();
        match result {
            Ok(prog) => {
                p.link_status = true;
                p.log.clear();
                let service = self.next_id;
                self.next_id += 1;
                let vs_data = vec![0; prog.vertex_uniform_size as usize];
                let fs_data = vec![0; prog.fragment_uniform_size as usize];
                let units = vec![0; prog.samplers.len()];
                let nblocks = prog.blocks.len();
                self.push(Command::Program {
                    id: service,
                    samplers: prog.samplers.clone(),
                    vertex_uniform_size: prog.vertex_uniform_size,
                    fragment_uniform_size: prog.fragment_uniform_size,
                });
                let p = self.programs.get_mut(&id).expect("exists");
                p.linked = Some(Linked {
                    program: prog,
                    service,
                    generation,
                    vs_data,
                    fs_data,
                    vs_dirty: true,
                    fs_dirty: true,
                    units,
                    vertex_modules: HashMap::new(),
                    fragment_modules: HashMap::new(),
                    block_bindings: vec![0; nblocks],
                });
            }
            Err(log) => {
                if std::env::var_os("RUSTOMIUM_WEBGL_DEBUG").is_some() {
                    eprintln!("rustomium: WebGL link failed:\n{log}");
                }
                p.link_status = false;
                p.log = log;
            }
        }
        self.drop_linked(old);
    }

    pub fn use_program(&mut self, id: Option<u32>) {
        if let Some(id) = id {
            match self.programs.get(&id) {
                Some(p) if p.link_status => {}
                Some(_) => {
                    self.err(INVALID_OPERATION);
                    return;
                }
                None => {
                    self.err(INVALID_OPERATION);
                    return;
                }
            }
        }
        if let Some(old) = self.program
            && Some(old) != id
            && self.programs.get(&old).is_some_and(|p| p.deleted)
        {
            self.program = None;
            self.delete_program(old);
        }
        self.program = id;
    }

    pub fn validate_program(&mut self, id: u32) {
        if !self.programs.contains_key(&id) {
            self.err(INVALID_VALUE);
        }
    }

    pub fn get_program_parameter(&mut self, id: u32, pname: u32) -> Param {
        let Some(p) = self.programs.get(&id) else {
            self.err(INVALID_VALUE);
            return Param::Null;
        };
        let l = p.linked.as_ref().map(|l| &l.program);
        match pname {
            DELETE_STATUS => Param::Bool(p.deleted),
            LINK_STATUS => Param::Bool(p.link_status),
            VALIDATE_STATUS => Param::Bool(p.link_status),
            ATTACHED_SHADERS => Param::Int(p.shaders.len() as i64),
            ACTIVE_ATTRIBUTES => Param::Int(l.map_or(0, |l| l.attributes.len()) as i64),
            ACTIVE_UNIFORMS => Param::Int(l.map_or(0, |l| l.uniforms.len()) as i64),
            ACTIVE_UNIFORM_BLOCKS if self.webgl2 => {
                Param::Int(l.map_or(0, |l| l.blocks.len()) as i64)
            }
            TRANSFORM_FEEDBACK_BUFFER_MODE if self.webgl2 => Param::Int(SEPARATE_ATTRIBS as i64),
            TRANSFORM_FEEDBACK_VARYINGS if self.webgl2 => Param::Int(0),
            COMPLETION_STATUS_KHR => Param::Bool(true),
            _ => {
                self.err(INVALID_ENUM);
                Param::Null
            }
        }
    }

    pub fn get_program_info_log(&mut self, id: u32) -> Option<String> {
        match self.programs.get(&id) {
            Some(p) => Some(p.log.clone()),
            None => {
                self.err(INVALID_VALUE);
                None
            }
        }
    }

    pub fn get_attrib_location(&mut self, id: u32, name: &str) -> i64 {
        let Some(p) = self.programs.get(&id) else {
            self.err(INVALID_VALUE);
            return -1;
        };
        if !p.link_status {
            self.err(INVALID_OPERATION);
            return -1;
        }
        p.linked
            .as_ref()
            .and_then(|l| l.program.attributes.iter().find(|a| a.name == name))
            .map_or(-1, |a| a.location as i64)
    }

    pub fn get_frag_data_location(&mut self, id: u32, _name: &str) -> i64 {
        if !self.programs.contains_key(&id) {
            self.err(INVALID_VALUE);
        }
        -1
    }

    /// (name, size, GL type) of active attribute `index`.
    pub fn get_active_attrib(&mut self, id: u32, index: u32) -> Option<(String, u32, u32)> {
        let Some(p) = self.programs.get(&id) else {
            self.err(INVALID_VALUE);
            return None;
        };
        match p
            .linked
            .as_ref()
            .and_then(|l| l.program.attributes.get(index as usize))
        {
            Some(a) => Some((a.name.clone(), 1, a.gl_type)),
            None => {
                self.err(INVALID_VALUE);
                None
            }
        }
    }

    pub fn get_active_uniform(&mut self, id: u32, index: u32) -> Option<(String, u32, u32)> {
        let Some(p) = self.programs.get(&id) else {
            self.err(INVALID_VALUE);
            return None;
        };
        match p
            .linked
            .as_ref()
            .and_then(|l| l.program.uniforms.get(index as usize))
        {
            Some(u) => Some((u.name.clone(), u.size, u.gl_type)),
            None => {
                self.err(INVALID_VALUE);
                None
            }
        }
    }

    pub fn get_uniform_location(&mut self, id: u32, name: &str) -> Option<Location> {
        let Some(p) = self.programs.get(&id) else {
            self.err(INVALID_VALUE);
            return None;
        };
        if !p.link_status {
            self.err(INVALID_OPERATION);
            return None;
        }
        let l = p.linked.as_ref()?;
        let (u, e) = l.program.uniform_location(name)?;
        if l.program.uniforms[u].block.is_some() {
            return None;
        }
        Some(Location {
            program: id,
            link: l.generation,
            uniform: u as u32,
            element: e,
        })
    }

    /// Writes uniform values. `values` are the raw 32-bit words (floats as
    /// bits, ints, uints) of `count` elements of `comps` components each,
    /// `kind` says how they were given; matrices pass `transpose: false`.
    pub fn uniform(
        &mut self,
        loc: Option<Location>,
        kind: Scalar,
        comps: u8,
        matrix: Option<(u8, u8)>,
        values: &[u32],
    ) {
        if self.lost {
            return;
        }
        let Some(loc) = loc else { return };
        let Some(pid) = self.program else {
            self.err(INVALID_OPERATION);
            return;
        };
        if pid != loc.program {
            self.err(INVALID_OPERATION);
            return;
        }
        let Some(l) = self.programs.get_mut(&pid).and_then(|p| p.linked.as_mut()) else {
            self.err(INVALID_OPERATION);
            return;
        };
        if l.generation != loc.link {
            self.error = if self.error == NO_ERROR {
                INVALID_OPERATION
            } else {
                self.error
            };
            return;
        }
        let Some(u) = l.program.uniforms.get(loc.uniform as usize) else {
            return;
        };
        // Type check.
        let (ok, elem_words) = match (&u.ty, matrix) {
            (Ty::Mat(c, r), Some((mc, mr))) => (*c == mc && *r == mr, (*c * *r) as usize),
            (_, Some(_)) => (false, 0),
            (Ty::Sampler(_), None) => (kind == Scalar::Int && comps == 1, 1),
            (t @ (Ty::Scalar(_) | Ty::Vec(..)), None) => {
                let tk = t.scalar().expect("scalar");
                let kind_ok = tk == kind
                    || (tk == Scalar::Bool
                        && matches!(kind, Scalar::Float | Scalar::Int | Scalar::Uint));
                (kind_ok && t.comps() == comps, comps as usize)
            }
            _ => (false, 0),
        };
        let mut err = None;
        if !ok || elem_words == 0 || values.is_empty() || !values.len().is_multiple_of(elem_words) {
            err = Some(INVALID_OPERATION);
        }
        let count = if elem_words == 0 {
            0
        } else {
            values.len() / elem_words
        };
        if count > 1 && !u.is_array {
            err = Some(INVALID_OPERATION);
        }
        if let Some(e) = err {
            self.err(e);
            return;
        }
        let n = count.min((u.size - loc.element) as usize);
        if let Some(first) = u.sampler {
            // Sampler units.
            for i in 0..n {
                let v = values[i] as i32;
                if !(0..32).contains(&v) {
                    self.err(INVALID_VALUE);
                    return;
                }
            }
            let l = self
                .programs
                .get_mut(&pid)
                .and_then(|p| p.linked.as_mut())
                .expect("checked");
            for i in 0..n {
                let k = first + loc.element as usize + i;
                if k < l.units.len() {
                    l.units[k] = values[i];
                }
            }
            return;
        }
        let ty = u.ty.clone();
        let targets = u.targets.clone();
        for t in targets {
            let block = if t.stage == Stage::Vertex {
                &mut l.vs_data
            } else {
                &mut l.fs_data
            };
            if t.stage == Stage::Vertex {
                l.vs_dirty = true;
            } else {
                l.fs_dirty = true;
            }
            for i in 0..n {
                let base = t.offset as usize + (loc.element as usize + i) * t.stride as usize;
                let src = &values[i * elem_words..(i + 1) * elem_words];
                match &ty {
                    Ty::Mat(c, r) => {
                        let col_stride = if *r == 2 { 8 } else { 16 };
                        for col in 0..*c as usize {
                            for row in 0..*r as usize {
                                let o = base + col * col_stride + row * 4;
                                if o + 4 <= block.len() {
                                    block[o..o + 4].copy_from_slice(
                                        &src[col * *r as usize + row].to_le_bytes(),
                                    );
                                }
                            }
                        }
                    }
                    t => {
                        let bool_ty = t.scalar() == Some(Scalar::Bool);
                        for (k, w) in src.iter().enumerate() {
                            let w = if bool_ty {
                                let nonzero = match kind {
                                    Scalar::Float => f32::from_bits(*w) != 0.0,
                                    _ => *w != 0,
                                };
                                nonzero as u32
                            } else {
                                *w
                            };
                            let o = base + k * 4;
                            if o + 4 <= block.len() {
                                block[o..o + 4].copy_from_slice(&w.to_le_bytes());
                            }
                        }
                    }
                }
            }
        }
    }

    /// `getUniform`: the value as words with its type.
    pub fn get_uniform(&mut self, id: u32, loc: Location) -> Option<(Ty, Vec<u32>)> {
        let Some(l) = self.programs.get(&id).and_then(|p| p.linked.as_ref()) else {
            self.err(INVALID_OPERATION);
            return None;
        };
        if loc.program != id || loc.link != l.generation {
            self.err(INVALID_OPERATION);
            return None;
        }
        let u = l.program.uniforms.get(loc.uniform as usize)?;
        if let Some(first) = u.sampler {
            return Some((
                Ty::INT,
                vec![
                    l.units
                        .get(first + loc.element as usize)
                        .copied()
                        .unwrap_or(0),
                ],
            ));
        }
        let t = u.targets.first()?;
        let block = if t.stage == Stage::Vertex {
            &l.vs_data
        } else {
            &l.fs_data
        };
        let base = t.offset as usize + loc.element as usize * t.stride as usize;
        let word = |o: usize| {
            block
                .get(o..o + 4)
                .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        };
        let words = match &u.ty {
            Ty::Mat(c, r) => {
                let cs = if *r == 2 { 8 } else { 16 };
                (0..*c as usize)
                    .flat_map(|col| (0..*r as usize).map(move |row| (col, row)))
                    .map(|(col, row)| word(base + col * cs + row * 4))
                    .collect()
            }
            t => (0..t.comps() as usize)
                .map(|k| word(base + k * 4))
                .collect(),
        };
        Some((u.ty.clone(), words))
    }

    // ---- vertex attributes ----

    pub fn enable_vertex_attrib_array(&mut self, index: u32, on: bool) {
        if index as usize >= self.cur_vao().attribs.len() {
            self.err(INVALID_VALUE);
            return;
        }
        self.cur_vao_mut().attribs[index as usize].enabled = on;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn vertex_attrib_pointer(
        &mut self,
        index: u32,
        size: i64,
        ty: u32,
        normalized: bool,
        stride: i64,
        offset: i64,
        integer: bool,
    ) {
        if self.lost {
            return;
        }
        if index as usize >= self.cur_vao().attribs.len()
            || !(1..=4).contains(&size)
            || !(0..=255).contains(&stride)
            || offset < 0
        {
            self.err(INVALID_VALUE);
            return;
        }
        let ok_ty = if integer {
            matches!(
                ty,
                BYTE | UNSIGNED_BYTE | SHORT | UNSIGNED_SHORT | INT | UNSIGNED_INT
            )
        } else {
            matches!(ty, BYTE | UNSIGNED_BYTE | SHORT | UNSIGNED_SHORT | FLOAT)
                || (self.webgl2
                    && matches!(
                        ty,
                        INT | UNSIGNED_INT
                            | HALF_FLOAT
                            | INT_2_10_10_10_REV
                            | UNSIGNED_INT_2_10_10_10_REV
                    ))
        };
        if !ok_ty {
            self.err(INVALID_ENUM);
            return;
        }
        let ts = type_size(ty) as i64;
        if offset % ts != 0 || stride % ts != 0 {
            self.err(INVALID_OPERATION);
            return;
        }
        let buffer = self.array_buffer;
        if buffer.is_none() && offset != 0 {
            self.err(INVALID_OPERATION);
            return;
        }
        let a = &mut self.cur_vao_mut().attribs[index as usize];
        let divisor = a.divisor;
        *a = Attrib {
            enabled: a.enabled,
            buffer,
            size: size as u32,
            ty,
            normalized,
            integer,
            stride: stride as u32,
            offset: offset as u64,
            divisor,
        };
    }

    pub fn vertex_attrib_divisor(&mut self, index: u32, divisor: u32) {
        if index as usize >= self.cur_vao().attribs.len() {
            self.err(INVALID_VALUE);
            return;
        }
        self.cur_vao_mut().attribs[index as usize].divisor = divisor;
    }

    /// `vertexAttrib{1,2,3,4}f[v]`, `vertexAttribI4[u]i[v]`.
    pub fn vertex_attrib(&mut self, index: u32, words: [u32; 4], kind: Scalar) {
        if index as usize >= self.generic.len() {
            self.err(INVALID_VALUE);
            return;
        }
        self.generic[index as usize] = (words, kind);
    }

    pub fn get_vertex_attrib(&mut self, index: u32, pname: u32) -> Param {
        if index as usize >= self.cur_vao().attribs.len() {
            self.err(INVALID_VALUE);
            return Param::Null;
        }
        let a = self.cur_vao().attribs[index as usize];
        match pname {
            VERTEX_ATTRIB_ARRAY_BUFFER_BINDING => {
                a.buffer.map_or(Param::Null, |b| Param::Object("buffer", b))
            }
            VERTEX_ATTRIB_ARRAY_ENABLED => Param::Bool(a.enabled),
            VERTEX_ATTRIB_ARRAY_SIZE => Param::Int(a.size as i64),
            VERTEX_ATTRIB_ARRAY_STRIDE => Param::Int(a.stride as i64),
            VERTEX_ATTRIB_ARRAY_TYPE => Param::Int(a.ty as i64),
            VERTEX_ATTRIB_ARRAY_NORMALIZED => Param::Bool(a.normalized),
            VERTEX_ATTRIB_ARRAY_INTEGER if self.webgl2 => Param::Bool(a.integer),
            VERTEX_ATTRIB_ARRAY_DIVISOR => Param::Int(a.divisor as i64),
            CURRENT_VERTEX_ATTRIB => {
                let (w, k) = self.generic[index as usize];
                match k {
                    Scalar::Int => Param::Ints(w.iter().map(|x| *x as i32).collect()),
                    Scalar::Uint => Param::Uints(w.to_vec()),
                    _ => Param::Floats(w.iter().map(|x| f32::from_bits(*x)).collect()),
                }
            }
            _ => {
                self.err(INVALID_ENUM);
                Param::Null
            }
        }
    }

    pub fn get_vertex_attrib_offset(&mut self, index: u32, pname: u32) -> i64 {
        if pname != VERTEX_ATTRIB_ARRAY_POINTER {
            self.err(INVALID_ENUM);
            return 0;
        }
        self.cur_vao()
            .attribs
            .get(index as usize)
            .map_or(0, |a| a.offset as i64)
    }

    pub fn bind_vertex_array(&mut self, id: Option<u32>) {
        if let Some(v) = id {
            match self.vaos.get_mut(&v) {
                Some(vao) => vao.ever_bound = true,
                None => {
                    self.err(INVALID_OPERATION);
                    return;
                }
            }
        }
        self.vao = id;
    }

    // ---- fixed-function state ----

    fn cap(&mut self, cap: u32) -> Option<&mut bool> {
        let w2 = self.webgl2;
        Some(match cap {
            BLEND => &mut self.st.blend,
            CULL_FACE => &mut self.st.cull,
            DEPTH_TEST => &mut self.st.depth_test,
            STENCIL_TEST => &mut self.st.stencil_test,
            SCISSOR_TEST => &mut self.st.scissor_test,
            POLYGON_OFFSET_FILL => &mut self.st.polygon_offset_fill,
            SAMPLE_ALPHA_TO_COVERAGE => &mut self.st.alpha_to_coverage,
            SAMPLE_COVERAGE => &mut self.st.sample_coverage,
            DITHER => &mut self.st.dither,
            RASTERIZER_DISCARD if w2 => &mut self.st.rasterizer_discard,
            _ => return None,
        })
    }

    pub fn enable(&mut self, cap: u32, on: bool) {
        match self.cap(cap) {
            Some(c) => *c = on,
            None => self.err(INVALID_ENUM),
        }
    }

    pub fn is_enabled(&mut self, cap: u32) -> bool {
        match self.cap(cap) {
            Some(c) => *c,
            None => {
                self.err(INVALID_ENUM);
                false
            }
        }
    }

    fn valid_equation(&self, e: u32) -> bool {
        matches!(e, FUNC_ADD | FUNC_SUBTRACT | FUNC_REVERSE_SUBTRACT)
            || ((self.webgl2 || self.ext("EXT_blend_minmax")) && matches!(e, MIN | MAX))
    }

    pub fn blend_equation(&mut self, rgb: u32, alpha: u32) {
        if !self.valid_equation(rgb) || !self.valid_equation(alpha) {
            self.err(INVALID_ENUM);
            return;
        }
        self.st.blend_eq = [rgb, alpha];
    }

    pub fn blend_func(&mut self, src_rgb: u32, dst_rgb: u32, src_a: u32, dst_a: u32) {
        if ![src_rgb, dst_rgb, src_a, dst_a]
            .iter()
            .all(|f| valid_blend_factor(*f))
        {
            self.err(INVALID_ENUM);
            return;
        }
        let constant_color = |f: u32| matches!(f, CONSTANT_COLOR | ONE_MINUS_CONSTANT_COLOR);
        let constant_alpha = |f: u32| matches!(f, CONSTANT_ALPHA | ONE_MINUS_CONSTANT_ALPHA);
        if (constant_color(src_rgb) && constant_alpha(dst_rgb))
            || (constant_alpha(src_rgb) && constant_color(dst_rgb))
        {
            self.err(INVALID_OPERATION);
            return;
        }
        self.st.blend_src = [src_rgb, src_a];
        self.st.blend_dst = [dst_rgb, dst_a];
    }

    pub fn blend_color(&mut self, c: [f32; 4]) {
        self.st.blend_color = c.map(|x| x.clamp(0.0, 1.0));
    }

    pub fn color_mask(&mut self, m: [bool; 4]) {
        self.st.color_mask = m;
    }

    pub fn depth_func(&mut self, f: u32) {
        if compare_of(f).is_none() {
            self.err(INVALID_ENUM);
            return;
        }
        self.st.depth_func = f;
    }

    pub fn depth_mask(&mut self, m: bool) {
        self.st.depth_mask = m;
    }

    pub fn depth_range(&mut self, n: f32, f: f32) {
        if n > f {
            self.err(INVALID_OPERATION);
            return;
        }
        self.st.depth_range = [n.clamp(0.0, 1.0), f.clamp(0.0, 1.0)];
    }

    fn faces(&mut self, face: u32) -> Option<&'static [usize]> {
        match face {
            FRONT => Some(&[0]),
            BACK => Some(&[1]),
            FRONT_AND_BACK => Some(&[0, 1]),
            _ => {
                self.err(INVALID_ENUM);
                None
            }
        }
    }

    pub fn stencil_func(&mut self, face: u32, func: u32, reference: i32, mask: u32) {
        if compare_of(func).is_none() {
            self.err(INVALID_ENUM);
            return;
        }
        let Some(fs) = self.faces(face) else { return };
        for &f in fs {
            let s = &mut self.st.stencil[f];
            s.func = func;
            s.reference = reference;
            s.value_mask = mask;
        }
    }

    pub fn stencil_op(&mut self, face: u32, fail: u32, zfail: u32, zpass: u32) {
        let ok = |o: u32| {
            matches!(
                o,
                KEEP | ZERO | REPLACE | INCR | DECR | INVERT | INCR_WRAP | DECR_WRAP
            )
        };
        if !ok(fail) || !ok(zfail) || !ok(zpass) {
            self.err(INVALID_ENUM);
            return;
        }
        let Some(fs) = self.faces(face) else { return };
        for &f in fs {
            let s = &mut self.st.stencil[f];
            s.fail = fail;
            s.zfail = zfail;
            s.zpass = zpass;
        }
    }

    pub fn stencil_mask(&mut self, face: u32, mask: u32) {
        let Some(fs) = self.faces(face) else { return };
        for &f in fs {
            self.st.stencil[f].writemask = mask;
        }
    }

    pub fn clear_color(&mut self, c: [f32; 4]) {
        self.st.clear_color = c;
    }
    pub fn clear_depth(&mut self, d: f32) {
        self.st.clear_depth = d.clamp(0.0, 1.0);
    }
    pub fn clear_stencil(&mut self, s: i32) {
        self.st.clear_stencil = s;
    }

    pub fn cull_face(&mut self, mode: u32) {
        if !matches!(mode, FRONT | BACK | FRONT_AND_BACK) {
            self.err(INVALID_ENUM);
            return;
        }
        self.st.cull_face = mode;
    }

    pub fn front_face(&mut self, mode: u32) {
        if !matches!(mode, CW | CCW) {
            self.err(INVALID_ENUM);
            return;
        }
        self.st.front_face = mode;
    }

    pub fn line_width(&mut self, w: f32) {
        if !(w > 0.0) {
            self.err(INVALID_VALUE);
            return;
        }
        self.st.line_width = w;
    }

    pub fn polygon_offset(&mut self, factor: f32, units: f32) {
        self.st.polygon_offset = [factor, units];
    }

    pub fn scissor(&mut self, r: [i32; 4]) {
        if r[2] < 0 || r[3] < 0 {
            self.err(INVALID_VALUE);
            return;
        }
        self.st.scissor = r;
    }

    pub fn viewport(&mut self, r: [i32; 4]) {
        if r[2] < 0 || r[3] < 0 {
            self.err(INVALID_VALUE);
            return;
        }
        let max = self.limits.max_viewport_dims;
        self.st.viewport = [r[0], r[1], r[2].min(max[0] as i32), r[3].min(max[1] as i32)];
    }

    pub fn sample_coverage(&mut self, v: f32, invert: bool) {
        self.st.sample_coverage_value = v.clamp(0.0, 1.0);
        self.st.sample_coverage_invert = invert;
    }

    pub fn hint(&mut self, target: u32, mode: u32) {
        if !matches!(mode, DONT_CARE | FASTEST | NICEST) {
            self.err(INVALID_ENUM);
            return;
        }
        match target {
            GENERATE_MIPMAP_HINT => self.st.generate_mipmap_hint = mode,
            FRAGMENT_SHADER_DERIVATIVE_HINT
                if self.webgl2 || self.ext("OES_standard_derivatives") =>
            {
                self.st.derivative_hint = mode
            }
            _ => self.err(INVALID_ENUM),
        }
    }

    pub fn pixel_store(&mut self, pname: u32, v: i64) {
        let w2 = self.webgl2;
        match pname {
            UNPACK_ALIGNMENT | PACK_ALIGNMENT => {
                if !matches!(v, 1 | 2 | 4 | 8) {
                    self.err(INVALID_VALUE);
                    return;
                }
                if pname == PACK_ALIGNMENT {
                    self.pack_alignment = v as u32;
                } else {
                    self.unpack.alignment = v as u32;
                }
            }
            UNPACK_FLIP_Y_WEBGL => self.unpack.flip_y = v != 0,
            UNPACK_PREMULTIPLY_ALPHA_WEBGL => self.unpack.premultiply = v != 0,
            UNPACK_COLORSPACE_CONVERSION_WEBGL => {
                if !matches!(v as u32, NONE | BROWSER_DEFAULT_WEBGL) {
                    self.err(INVALID_ENUM);
                    return;
                }
                self.colorspace_conversion = v as u32;
            }
            UNPACK_ROW_LENGTH | UNPACK_SKIP_ROWS | UNPACK_SKIP_PIXELS | UNPACK_IMAGE_HEIGHT
            | UNPACK_SKIP_IMAGES | PACK_ROW_LENGTH | PACK_SKIP_ROWS | PACK_SKIP_PIXELS
                if w2 =>
            {
                if v < 0 {
                    self.err(INVALID_VALUE);
                    return;
                }
                match pname {
                    UNPACK_ROW_LENGTH => self.unpack.row_length = v as u32,
                    UNPACK_SKIP_ROWS => self.unpack.skip_rows = v as u32,
                    UNPACK_SKIP_PIXELS => self.unpack.skip_pixels = v as u32,
                    _ => {}
                }
            }
            _ => self.err(INVALID_ENUM),
        }
    }

    pub fn unpack_flags(&self) -> (bool, bool) {
        (self.unpack.flip_y, self.unpack.premultiply)
    }

    // ---- WebGL 2 samplers ----

    pub fn bind_sampler(&mut self, unit: u32, s: Option<u32>) {
        if unit >= 32 {
            self.err(INVALID_VALUE);
            return;
        }
        if let Some(s) = s
            && !self.samplers.contains_key(&s)
        {
            self.err(INVALID_OPERATION);
            return;
        }
        self.units[unit as usize].sampler = s;
    }

    pub fn sampler_parameter(&mut self, s: u32, pname: u32, iv: i64, fv: f64) {
        let Some(mut st) = self.samplers.get(&s).copied() else {
            self.err(INVALID_OPERATION);
            return;
        };
        if self.sampler_param(&mut st, pname, iv, fv, false) {
            self.samplers.insert(s, st);
        }
    }

    pub fn get_sampler_parameter(&mut self, s: u32, pname: u32) -> Param {
        let Some(st) = self.samplers.get(&s).copied() else {
            self.err(INVALID_OPERATION);
            return Param::Null;
        };
        match pname {
            TEXTURE_MAG_FILTER => Param::Int(st.mag as i64),
            TEXTURE_MIN_FILTER => Param::Int(st.min as i64),
            TEXTURE_WRAP_S => Param::Int(st.wrap[0] as i64),
            TEXTURE_WRAP_T => Param::Int(st.wrap[1] as i64),
            TEXTURE_WRAP_R => Param::Int(st.wrap[2] as i64),
            TEXTURE_MIN_LOD => Param::Float(st.min_lod as f64),
            TEXTURE_MAX_LOD => Param::Float(st.max_lod as f64),
            TEXTURE_COMPARE_MODE => Param::Int(st.compare_mode as i64),
            TEXTURE_COMPARE_FUNC => Param::Int(st.compare_func as i64),
            _ => {
                self.err(INVALID_ENUM);
                Param::Null
            }
        }
    }

    // ---- drawing ----

    fn draw_target_kinds(&self) -> (Vec<Option<TargetKind>>, u8) {
        match self.draw_fb {
            None => (
                vec![Some(TargetKind::Float)],
                if self.default_draw_buffer == NONE {
                    0
                } else {
                    1
                },
            ),
            Some(fb) => {
                let f = &self.framebuffers[&fb];
                let mut kinds: Vec<Option<TargetKind>> = f
                    .color
                    .iter()
                    .map(|a| a.and_then(|a| self.att_format(a)).map(target_kind))
                    .collect();
                while kinds.last().is_some_and(Option::is_none) {
                    kinds.pop();
                }
                let mut mask = 0u8;
                for (i, b) in f.draw_buffers.iter().enumerate() {
                    if *b != NONE {
                        mask |= 1 << i;
                    }
                }
                if !self.webgl2 {
                    mask = 1;
                }
                (kinds, mask)
            }
        }
    }

    pub fn clear(&mut self, mask: u32) {
        if self.lost {
            return;
        }
        if mask & !(COLOR_BUFFER_BIT | DEPTH_BUFFER_BIT | STENCIL_BUFFER_BIT) != 0 {
            self.err(INVALID_VALUE);
            return;
        }
        if self.check_framebuffer(self.draw_fb) != FRAMEBUFFER_COMPLETE {
            self.err(INVALID_FRAMEBUFFER_OPERATION);
            return;
        }
        if self.st.rasterizer_discard {
            return;
        }
        let framebuffer = self.service_fb(self.draw_fb);
        let (_, draw_buffers) = self.draw_target_kinds();
        let st = &self.st;
        let c = Clear {
            framebuffer,
            color: (mask & COLOR_BUFFER_BIT != 0).then_some(st.clear_color),
            color_mask: st.color_mask,
            depth: (mask & DEPTH_BUFFER_BIT != 0 && st.depth_mask).then_some(st.clear_depth),
            stencil: (mask & STENCIL_BUFFER_BIT != 0).then_some((
                st.clear_stencil as u32 & 0xff,
                (st.stencil[0].writemask & 0xff) as u8,
            )),
            scissor: st.scissor_test.then_some(st.scissor),
            draw_buffers,
        };
        self.push(Command::Clear(c));
        if self.draw_fb.is_none() {
            self.drawn = true;
        }
    }

    pub fn draw_arrays(&mut self, mode: u32, first: i64, count: i64, instances: i64) {
        self.draw(mode, first, count, None, instances);
    }

    pub fn draw_elements(&mut self, mode: u32, count: i64, ty: u32, offset: i64, instances: i64) {
        self.draw(mode, 0, count, Some((ty, offset)), instances);
    }

    fn texture_binding(&self, unit: u32, sb: &glsl::SamplerBinding) -> TextureBinding {
        let u = self.units.get(unit as usize).copied().unwrap_or_default();
        let (dim, id) = match sb.ty.dim {
            SamplerDim::D2 => (TexDim::D2, u.d2),
            SamplerDim::Cube => (TexDim::Cube, u.cube),
            SamplerDim::D3 => (TexDim::D3, u.d3),
            SamplerDim::D2Array => (TexDim::D2Array, u.d2array),
        };
        let sampler_state = u.sampler.and_then(|s| self.samplers.get(&s).copied());
        let mut out = TextureBinding {
            binding: sb.binding,
            texture: None,
            dim,
            sampler: SamplerDesc {
                wrap: [Wrap::Clamp; 3],
                mag_linear: false,
                min_linear: false,
                mip: None,
                min_lod: 0,
                max_lod: 0,
                anisotropy: 1,
                compare: None,
            },
        };
        let Some(id) = id else { return out };
        let Some(t) = self.textures.get(&id) else {
            return out;
        };
        let s = sampler_state.unwrap_or(t.sampler);
        let Some(base) = t
            .faces
            .first()
            .and_then(|f| f.get(t.base_level as usize))
            .copied()
            .flatten()
        else {
            return out;
        };
        if base.w == 0 || base.h == 0 || t.alloc.is_none() {
            return out;
        }
        let mips = !matches!(s.min, NEAREST | LINEAR);
        // Completeness.
        let alloc = t.alloc.expect("checked");
        let consistent = |l: u32| {
            t.faces.iter().all(|f| {
                f.get(l as usize).copied().flatten().is_some_and(|x| {
                    x.storage == base.storage
                        && x.w == (base.w >> (l - t.base_level)).max(1)
                        && x.h == (base.h >> (l - t.base_level)).max(1)
                })
            })
        };
        let last = if mips {
            (t.base_level + mip_count(base.w, base.h, 1) - 1).min(t.max_level)
        } else {
            t.base_level
        };
        if !(t.base_level..=last).all(consistent) {
            return out;
        }
        if t.target == TEXTURE_CUBE_MAP
            && t.faces.iter().any(|f| {
                f.get(t.base_level as usize)
                    .copied()
                    .flatten()
                    .is_none_or(|x| x.w != base.w || x.h != base.h)
            })
        {
            return out;
        }
        if !self.webgl2
            && (!is_pot(base.w) || !is_pot(base.h))
            && (mips || s.wrap[0] != CLAMP_TO_EDGE || s.wrap[1] != CLAMP_TO_EDGE)
        {
            return out;
        }
        let linear_needed = s.mag == LINEAR
            || matches!(
                s.min,
                LINEAR | LINEAR_MIPMAP_NEAREST | LINEAR_MIPMAP_LINEAR | NEAREST_MIPMAP_LINEAR
            );
        let float32 = base.storage.is_float32();
        let half = matches!(
            base.storage,
            TexFormat::Rgba16F | TexFormat::R16F | TexFormat::Rg16F
        );
        if linear_needed
            && float32
            && !(self.ext("OES_texture_float_linear") && self.limits.float_filterable)
        {
            return out;
        }
        if linear_needed && half && !self.webgl2 && !self.ext("OES_texture_half_float_linear") {
            return out;
        }
        if base.storage.integer().is_some() && linear_needed {
            return out;
        }
        let wrap = |w: u32| match w {
            CLAMP_TO_EDGE => Wrap::Clamp,
            MIRRORED_REPEAT => Wrap::Mirror,
            _ => Wrap::Repeat,
        };
        let lod = |v: f32| (v.clamp(0.0, 1000.0)) as u16;
        let rel_last = last - t.base_level;
        let _ = alloc;
        out.texture = Some(id);
        out.sampler = SamplerDesc {
            wrap: [wrap(s.wrap[0]), wrap(s.wrap[1]), wrap(s.wrap[2])],
            mag_linear: s.mag == LINEAR,
            min_linear: matches!(s.min, LINEAR | LINEAR_MIPMAP_NEAREST | LINEAR_MIPMAP_LINEAR),
            mip: mips.then_some(matches!(
                s.min,
                NEAREST_MIPMAP_LINEAR | LINEAR_MIPMAP_LINEAR
            )),
            min_lod: lod(s.min_lod.max(0.0) + t.base_level as f32),
            max_lod: lod(s.max_lod.min(rel_last as f32) + t.base_level as f32),
            anisotropy: s.anisotropy.round().clamp(1.0, 16.0) as u8,
            compare: (s.compare_mode == COMPARE_REF_TO_TEXTURE)
                .then(|| compare_of(s.compare_func))
                .flatten(),
        };
        out
    }

    fn pipeline_state(&self, mode: u32) -> Option<PipelineState> {
        let st = &self.st;
        let topology = match mode {
            POINTS => Topology::Points,
            LINES => Topology::Lines,
            LINE_LOOP => Topology::LineLoop,
            LINE_STRIP => Topology::LineStrip,
            TRIANGLES => Topology::Triangles,
            TRIANGLE_STRIP => Topology::TriangleStrip,
            TRIANGLE_FAN => Topology::TriangleFan,
            _ => return None,
        };
        let face = |s: &StencilSide| StencilFace {
            compare: compare_of(s.func).unwrap_or(Compare::Always),
            fail: stencil_op_of(s.fail),
            depth_fail: stencil_op_of(s.zfail),
            pass: stencil_op_of(s.zpass),
        };
        let has_stencil = match self.draw_fb {
            None => self.attrs.stencil,
            Some(fb) => self.framebuffers[&fb].stencil.is_some(),
        };
        let has_depth = match self.draw_fb {
            None => self.attrs.depth,
            Some(fb) => self.framebuffers[&fb].depth.is_some(),
        };
        Some(PipelineState {
            topology,
            cull_front: if st.cull {
                match st.cull_face {
                    FRONT => Some(true),
                    BACK => Some(false),
                    _ => None,
                }
            } else {
                None
            },
            front_ccw: st.front_face == CCW,
            depth: (st.depth_test && has_depth).then(|| {
                (
                    compare_of(st.depth_func).unwrap_or(Compare::Less),
                    st.depth_mask,
                )
            }),
            stencil: (st.stencil_test && has_stencil).then(|| {
                (
                    face(&st.stencil[0]),
                    face(&st.stencil[1]),
                    (st.stencil[0].value_mask & 0xff) as u8,
                    (st.stencil[0].writemask & 0xff) as u8,
                )
            }),
            blend: st.blend.then(|| {
                (
                    BlendComponent {
                        src: blend_factor_of(st.blend_src[0]),
                        dst: blend_factor_of(st.blend_dst[0]),
                        op: blend_op_of(st.blend_eq[0]),
                    },
                    BlendComponent {
                        src: blend_factor_of(st.blend_src[1]),
                        dst: blend_factor_of(st.blend_dst[1]),
                        op: blend_op_of(st.blend_eq[1]),
                    },
                )
            }),
            color_mask: st.color_mask,
            polygon_offset: st.polygon_offset_fill.then(|| {
                (
                    st.polygon_offset[0].to_bits(),
                    st.polygon_offset[1].round() as i32,
                )
            }),
            alpha_to_coverage: st.alpha_to_coverage,
        })
    }

    /// Resolves vertex attribute `a` (GLSL kind `want`) into a format and
    /// entry-point input.
    fn attr_format(a: &Attrib, want: Scalar) -> Option<(VertexFormat, AttrInput, u32)> {
        use VertexFormat::*;
        let n = a.size;
        let (f, input) = match (a.ty, a.normalized, a.integer) {
            (FLOAT, _, false) => (
                [Float32, Float32x2, Float32x3, Float32x4][n as usize - 1],
                AttrInput::Float,
            ),
            (HALF_FLOAT, _, false) => match n {
                1 => (Float16, AttrInput::Float),
                2 => (Float16x2, AttrInput::Float),
                3 => (Float16x4, AttrInput::FloatPadW),
                _ => (Float16x4, AttrInput::Float),
            },
            (UNSIGNED_BYTE, true, false) => match n {
                1 => (Unorm8, AttrInput::Float),
                2 => (Unorm8x2, AttrInput::Float),
                3 => (Unorm8x4, AttrInput::FloatPadW),
                _ => (Unorm8x4, AttrInput::Float),
            },
            (BYTE, true, false) => match n {
                1 => (Snorm8, AttrInput::Float),
                2 => (Snorm8x2, AttrInput::Float),
                3 => (Snorm8x4, AttrInput::FloatPadW),
                _ => (Snorm8x4, AttrInput::Float),
            },
            (UNSIGNED_SHORT, true, false) => match n {
                1 => (Unorm16, AttrInput::Float),
                2 => (Unorm16x2, AttrInput::Float),
                3 => (Unorm16x4, AttrInput::FloatPadW),
                _ => (Unorm16x4, AttrInput::Float),
            },
            (SHORT, true, false) => match n {
                1 => (Snorm16, AttrInput::Float),
                2 => (Snorm16x2, AttrInput::Float),
                3 => (Snorm16x4, AttrInput::FloatPadW),
                _ => (Snorm16x4, AttrInput::Float),
            },
            // Integer data feeding float (or integer) attributes.
            (UNSIGNED_BYTE, false, _) => (
                [Uint8, Uint8x2, Uint8x4, Uint8x4][n as usize - 1],
                AttrInput::Uint,
            ),
            (BYTE, false, _) => (
                [Sint8, Sint8x2, Sint8x4, Sint8x4][n as usize - 1],
                AttrInput::Sint,
            ),
            (UNSIGNED_SHORT, false, _) => (
                [Uint16, Uint16x2, Uint16x4, Uint16x4][n as usize - 1],
                AttrInput::Uint,
            ),
            (SHORT, false, _) => (
                [Sint16, Sint16x2, Sint16x4, Sint16x4][n as usize - 1],
                AttrInput::Sint,
            ),
            (UNSIGNED_INT, _, _) => (
                [Uint32, Uint32x2, Uint32x3, Uint32x4][n as usize - 1],
                AttrInput::Uint,
            ),
            (INT, _, _) => (
                [Sint32, Sint32x2, Sint32x3, Sint32x4][n as usize - 1],
                AttrInput::Sint,
            ),
            _ => return None,
        };
        let _ = want;
        // The bytes read per vertex (3-component small formats read 4).
        Some((f, input, f.size()))
    }

    fn draw(
        &mut self,
        mode: u32,
        first: i64,
        count: i64,
        index: Option<(u32, i64)>,
        instances: i64,
    ) {
        if self.lost {
            return;
        }
        if first < 0 || count < 0 || instances < 0 {
            self.err(INVALID_VALUE);
            return;
        }
        let Some(state) = self.pipeline_state(mode) else {
            self.err(INVALID_ENUM);
            return;
        };
        if let Some((ty, offset)) = index {
            let ok = matches!(ty, UNSIGNED_BYTE | UNSIGNED_SHORT)
                || (ty == UNSIGNED_INT && (self.webgl2 || self.ext("OES_element_index_uint")));
            if !ok {
                self.err(INVALID_ENUM);
                return;
            }
            if offset < 0 {
                self.err(INVALID_VALUE);
                return;
            }
            if offset % type_size(ty) as i64 != 0 {
                self.err(INVALID_OPERATION);
                return;
            }
        }
        let Some(pid) = self.program else {
            self.err(INVALID_OPERATION);
            return;
        };
        if self.check_framebuffer(self.draw_fb) != FRAMEBUFFER_COMPLETE {
            self.err(INVALID_FRAMEBUFFER_OPERATION);
            return;
        }
        if count == 0 || instances == 0 || self.st.rasterizer_discard {
            return;
        }
        if self.st.cull
            && self.st.cull_face == FRONT_AND_BACK
            && matches!(mode, TRIANGLES | TRIANGLE_STRIP | TRIANGLE_FAN)
        {
            return;
        }
        // Index range.
        let vao = self.cur_vao().clone();
        let max_vertex: Option<u64>;
        let mut index_cmd = None;
        if let Some((ty, offset)) = index {
            let Some(eb) = vao.element else {
                self.err(INVALID_OPERATION);
                return;
            };
            let Some(data) = self.buffers.get(&eb).map(|b| &b.data) else {
                self.err(INVALID_OPERATION);
                return;
            };
            let size = type_size(ty) as usize;
            let end = offset as usize + count as usize * size;
            if end > data.len() {
                self.err(INVALID_OPERATION);
                return;
            }
            let slice = &data[offset as usize..end];
            let max = match ty {
                UNSIGNED_BYTE => slice.iter().copied().max().unwrap_or(0) as u64,
                UNSIGNED_SHORT => slice
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes([c[0], c[1]]) as u64)
                    .max()
                    .unwrap_or(0),
                _ => slice
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]) as u64)
                    .max()
                    .unwrap_or(0),
            };
            max_vertex = Some(max);
            let fmt = match ty {
                UNSIGNED_BYTE => IndexFormat::U8,
                UNSIGNED_SHORT => IndexFormat::U16,
                _ => IndexFormat::U32,
            };
            index_cmd = Some((eb, fmt, offset as u64));
        } else {
            max_vertex = Some(first as u64 + count as u64 - 1);
        }
        // Every enabled array needs a buffer (WebGL), used by the program
        // or not.
        if vao
            .attribs
            .iter()
            .any(|a| a.enabled && a.buffer.is_none_or(|b| !self.buffers.contains_key(&b)))
        {
            self.err(INVALID_OPERATION);
            return;
        }
        // Program data.
        let (kinds, draw_buffers) = self.draw_target_kinds();
        let Some(linked) = self.programs.get(&pid).and_then(|p| p.linked.as_ref()) else {
            self.err(INVALID_OPERATION);
            return;
        };
        let attributes = linked.program.attributes.clone();
        let samplers = linked.program.samplers.clone();
        let units = linked.units.clone();
        // Sampler type conflicts on one unit are an error.
        let mut unit_dims: HashMap<u32, SamplerDim> = HashMap::new();
        for (sb, u) in samplers.iter().zip(&units) {
            if let Some(d) = unit_dims.insert(*u, sb.ty.dim)
                && d != sb.ty.dim
            {
                self.err(INVALID_OPERATION);
                return;
            }
        }
        // Vertex buffers.
        let mut inputs = vec![AttrInput::Float; self.default_vao.attribs.len()];
        let mut slots: Vec<VertexBuffer> = Vec::new();
        let mut repacked: Vec<Command> = Vec::new();
        let mut temp_buffers: Vec<u32> = Vec::new();
        for a in &attributes {
            for k in 0..a.locations() {
                let loc = (a.location + k) as usize;
                let at = vao.attribs.get(loc).copied().unwrap_or_default();
                if at.enabled {
                    let Some(buf) = at.buffer else {
                        self.err(INVALID_OPERATION);
                        return;
                    };
                    let Some((format, input, read)) = Self::attr_format(&at, a.kind()) else {
                        self.err(INVALID_OPERATION);
                        return;
                    };
                    inputs[loc] = input;
                    let elem = at.size * type_size(at.ty);
                    let stride = if at.stride == 0 { elem } else { at.stride };
                    // Range check (WebGL requires INVALID_OPERATION).
                    let blen = self.buffers.get(&buf).map_or(0, |b| b.data.len()) as u64;
                    let n = if at.divisor > 0 {
                        (instances as u64 - 1) / at.divisor as u64
                    } else {
                        max_vertex.unwrap_or(0)
                    };
                    if at.offset + n * stride as u64 + elem as u64 > blen {
                        self.err(INVALID_OPERATION);
                        return;
                    }
                    if at.divisor > 1 {
                        // Divisors > 1 are not supported by wgpu.
                        return;
                    }
                    let _ = read;
                    if stride % 4 != 0 || at.offset % 4 != 0 {
                        // A layout wgpu cannot express (odd stride or
                        // offset): this draw reads a repacked copy.
                        let n = if at.divisor > 0 {
                            (instances as u64 - 1) / at.divisor as u64 + 1
                        } else {
                            max_vertex.unwrap_or(0) + 1
                        };
                        let new_stride = (elem as u64).div_ceil(4).max(1) * 4;
                        let src = self.buffers.get(&buf).map(|b| &b.data[..]).unwrap_or(&[]);
                        let mut packed = vec![0u8; (n * new_stride) as usize];
                        for i in 0..n {
                            let from = (at.offset + i * stride as u64) as usize;
                            let to = (i * new_stride) as usize;
                            if let Some(bytes) = src.get(from..from + elem as usize) {
                                packed[to..to + elem as usize].copy_from_slice(bytes);
                            }
                        }
                        let tmp = self.next_id;
                        self.next_id += 1;
                        temp_buffers.push(tmp);
                        repacked.push(Command::BufferData {
                            id: tmp,
                            size: packed.len() as u64,
                            index: false,
                            data: Some(packed),
                        });
                        slots.push(VertexBuffer {
                            source: VertexSource::Buffer(tmp),
                            offset: 0,
                            stride: new_stride as u32,
                            per_instance: at.divisor > 0,
                            attributes: vec![VertexAttribute {
                                location: loc as u32,
                                format,
                                offset: 0,
                            }],
                        });
                        continue;
                    }
                    // Group with an existing slot when possible.
                    let per_instance = at.divisor > 0;
                    let slot = slots.iter_mut().find(|s| {
                        s.source == VertexSource::Buffer(buf)
                            && s.stride == stride
                            && s.per_instance == per_instance
                            && at.offset >= s.offset
                            && at.offset - s.offset + format.size() as u64 <= stride as u64
                            && (at.offset - s.offset) % format.size().min(4) as u64 == 0
                    });
                    match slot {
                        Some(s) => s.attributes.push(VertexAttribute {
                            location: loc as u32,
                            format,
                            offset: (at.offset - s.offset) as u32,
                        }),
                        None => slots.push(VertexBuffer {
                            source: VertexSource::Buffer(buf),
                            offset: at.offset,
                            stride,
                            per_instance,
                            attributes: vec![VertexAttribute {
                                location: loc as u32,
                                format,
                                offset: 0,
                            }],
                        }),
                    }
                } else {
                    let (words, kind) = self
                        .generic
                        .get(loc)
                        .copied()
                        .unwrap_or(([0; 4], Scalar::Float));
                    let (format, input) = match kind {
                        Scalar::Int => (VertexFormat::Sint32x4, AttrInput::Sint),
                        Scalar::Uint => (VertexFormat::Uint32x4, AttrInput::Uint),
                        _ => (VertexFormat::Float32x4, AttrInput::Float),
                    };
                    inputs[loc] = input;
                    slots.push(VertexBuffer {
                        source: VertexSource::Constant(words),
                        offset: 0,
                        stride: 0,
                        per_instance: true,
                        attributes: vec![VertexAttribute {
                            location: loc as u32,
                            format,
                            offset: 0,
                        }],
                    });
                }
            }
        }
        if slots.len() > 8 {
            if std::env::var_os("RUSTOMIUM_WEBGL_DEBUG").is_some() {
                eprintln!(
                    "rustomium: WebGL draw skipped: {} vertex buffers (at most 8)",
                    slots.len()
                );
            }
            return;
        }
        // Textures (feedback loops: a texture attached to the target).
        let attached: Vec<u32> = match self.draw_fb {
            Some(fb) => self.framebuffers[&fb]
                .color
                .iter()
                .chain([&self.framebuffers[&fb].depth])
                .filter_map(|a| match a {
                    Some(Att::Texture { id, .. }) => Some(*id),
                    _ => None,
                })
                .collect(),
            None => Vec::new(),
        };
        let mut textures = Vec::with_capacity(samplers.len());
        for (sb, u) in samplers.iter().zip(&units) {
            let tb = self.texture_binding(*u, sb);
            if tb.texture.is_some_and(|t| attached.contains(&t)) {
                self.err(INVALID_OPERATION);
                return;
            }
            textures.push(tb);
        }
        let framebuffer = self.service_fb(self.draw_fb);
        // Modules and uniforms.
        let inputs_key = inputs[..attributes
            .iter()
            .map(|a| (a.location + a.locations()) as usize)
            .max()
            .unwrap_or(0)]
            .to_vec();
        // Point sprites: each point becomes an instance of 6 vertices
        // (wgpu has no point size). Indexed or instanced points draw 1 px.
        let points = mode == POINTS
            && index.is_none()
            && instances == 1
            && slots.iter().all(|s| !s.per_instance || s.stride == 0);
        let mut state = state;
        if points {
            for s in &mut slots {
                s.per_instance = true;
            }
            state.topology = Topology::Triangles;
            state.cull_front = None;
            state.polygon_offset = None;
        }
        let mut new_modules = Vec::new();
        let ps = [
            (1.0 / self.st.viewport[2].max(1) as f32).to_bits(),
            (1.0 / self.st.viewport[3].max(1) as f32).to_bits(),
        ];
        let l = self
            .programs
            .get_mut(&pid)
            .and_then(|p| p.linked.as_mut())
            .expect("linked");
        // The point-sprite scale in the vertex uniform header.
        for (k, w) in ps.iter().enumerate() {
            let o = 16 + k * 4;
            if let Some(slot) = l.vs_data.get_mut(o..o + 4)
                && slot != w.to_le_bytes()
            {
                slot.copy_from_slice(&w.to_le_bytes());
                l.vs_dirty = true;
            }
        }
        let mut next = self.next_id;
        let vm = *l
            .vertex_modules
            .entry((inputs_key.clone(), points))
            .or_insert_with(|| {
                let id = next;
                next += 1;
                new_modules.push(Command::Module {
                    id,
                    stage: Stage::Vertex,
                    wgsl: l.program.vertex_module(&inputs_key, points),
                });
                id
            });
        let fm = *l
            .fragment_modules
            .entry((kinds.clone(), points))
            .or_insert_with(|| {
                let id = next;
                next += 1;
                new_modules.push(Command::Module {
                    id,
                    stage: Stage::Fragment,
                    wgsl: l.program.fragment_module(&kinds, points),
                });
                id
            });
        let service = l.service;
        self.next_id = next;
        self.apply_blocks(pid);
        let l = self
            .programs
            .get_mut(&pid)
            .and_then(|p| p.linked.as_mut())
            .expect("linked");
        let mut uniform_cmds = Vec::new();
        if l.vs_dirty {
            l.vs_dirty = false;
            uniform_cmds.push(Command::Uniforms {
                program: service,
                stage: Stage::Vertex,
                data: l.vs_data.clone(),
            });
        }
        if l.fs_dirty && !l.fs_data.is_empty() {
            l.fs_dirty = false;
            uniform_cmds.push(Command::Uniforms {
                program: service,
                stage: Stage::Fragment,
                data: l.fs_data.clone(),
            });
        }
        for c in new_modules.into_iter().chain(uniform_cmds) {
            self.push(c);
        }
        let st = &self.st;
        let d = Draw {
            framebuffer,
            program: service,
            vertex_module: vm,
            fragment_module: fm,
            state,
            buffers: slots,
            index: index_cmd,
            first: if index.is_some() || points {
                0
            } else {
                first as u32
            },
            count: if points { 6 } else { count as u32 },
            instances: if points {
                count as u32
            } else {
                instances as u32
            },
            first_instance: if points { first as u32 } else { 0 },
            viewport: st.viewport,
            depth_range: st.depth_range,
            scissor: st.scissor_test.then_some(st.scissor),
            stencil_ref: (st.stencil[0].reference.clamp(0, 255)) as u32,
            blend_color: st.blend_color,
            textures,
            draw_buffers,
        };
        for c in repacked {
            self.push(c);
        }
        self.push(Command::Draw(Box::new(d)));
        for t in temp_buffers {
            self.push(Command::Delete(t));
        }
        if self.draw_fb.is_none() {
            self.drawn = true;
        }
    }

    // ---- uniform blocks (WebGL 2) ----

    /// `bindBufferBase` / `bindBufferRange` (size 0 = whole buffer).
    pub fn bind_buffer_range(
        &mut self,
        target: u32,
        index: u32,
        buffer: Option<u32>,
        offset: i64,
        size: i64,
        ranged: bool,
    ) {
        if self.lost {
            return;
        }
        if target != UNIFORM_BUFFER {
            if target == TRANSFORM_FEEDBACK_BUFFER {
                self.err(INVALID_OPERATION);
            } else {
                self.err(INVALID_ENUM);
            }
            return;
        }
        if index as usize >= MAX_UBO_BINDINGS
            || offset < 0
            || size < 0
            || (ranged && buffer.is_some() && size == 0)
        {
            self.err(INVALID_VALUE);
            return;
        }
        if ranged && offset % 256 != 0 {
            self.err(INVALID_VALUE);
            return;
        }
        self.bind_buffer(target, buffer);
        if self.error != NO_ERROR && self.uniform_buffer != buffer {
            return;
        }
        self.ubo_bindings[index as usize] =
            (buffer, offset as u64, if ranged { size as u64 } else { 0 });
    }

    /// Copies the members of the program's uniform blocks from their bound
    /// buffers (std140) into the uniform storage.
    fn apply_blocks(&mut self, pid: u32) {
        let Some(l) = self.programs.get(&pid).and_then(|p| p.linked.as_ref()) else {
            return;
        };
        if l.program.blocks.is_empty() {
            return;
        }
        let mut writes: Vec<(Stage, usize, Vec<u8>)> = Vec::new();
        for u in &l.program.uniforms {
            let Some(m) = u.block else { continue };
            let binding = l.block_bindings.get(m.block).copied().unwrap_or(0) as usize;
            let Some((Some(buf), base, _)) = self.ubo_bindings.get(binding).copied() else {
                continue;
            };
            let Some(data) = self.buffers.get(&buf).map(|b| &b.data) else {
                continue;
            };
            let (cols, rows) = match u.ty {
                Ty::Mat(c, r) => (c as usize, r as usize),
                ref t => (1, t.comps() as usize),
            };
            let bool_ty = u.ty.scalar() == Some(Scalar::Bool);
            for t in &u.targets {
                let our_col = if rows == 2 { 8 } else { 16 };
                for e in 0..u.size as usize {
                    for c in 0..cols {
                        let src = base as usize
                            + m.offset as usize
                            + e * m.array_stride as usize
                            + c * m.matrix_stride as usize;
                        let dst = t.offset as usize + e * t.stride as usize + c * our_col;
                        let Some(bytes) = data.get(src..src + rows * 4) else {
                            continue;
                        };
                        let mut v = bytes.to_vec();
                        if bool_ty {
                            for w in v.as_chunks_mut::<4>().0 {
                                let nz = w.iter().any(|b| *b != 0) as u32;
                                w.copy_from_slice(&nz.to_le_bytes());
                            }
                        }
                        writes.push((t.stage, dst, v));
                    }
                }
            }
        }
        let l = self
            .programs
            .get_mut(&pid)
            .and_then(|p| p.linked.as_mut())
            .expect("linked");
        for (stage, dst, v) in writes {
            let (blob, dirty) = if stage == Stage::Vertex {
                (&mut l.vs_data, &mut l.vs_dirty)
            } else {
                (&mut l.fs_data, &mut l.fs_dirty)
            };
            if let Some(slot) = blob.get_mut(dst..dst + v.len())
                && slot != v.as_slice()
            {
                slot.copy_from_slice(&v);
                *dirty = true;
            }
        }
    }

    fn linked_program(&mut self, program: u32) -> Option<&glsl::Program> {
        let state = self.programs.get(&program).map(|p| p.linked.is_some());
        match state {
            None => {
                self.err(INVALID_VALUE);
                None
            }
            Some(false) => {
                self.err(INVALID_OPERATION);
                None
            }
            Some(true) => self
                .programs
                .get(&program)
                .and_then(|p| p.linked.as_ref())
                .map(|l| &l.program),
        }
    }

    pub fn get_uniform_block_index(&mut self, program: u32, name: &str) -> u32 {
        self.linked_program(program)
            .and_then(|p| p.blocks.iter().position(|b| b.name == name))
            .map_or(INVALID_INDEX, |i| i as u32)
    }

    pub fn get_active_uniform_block_name(&mut self, program: u32, index: u32) -> Option<String> {
        let name = self
            .linked_program(program)?
            .blocks
            .get(index as usize)
            .map(|b| b.name.clone());
        if name.is_none() {
            self.err(INVALID_VALUE);
        }
        name
    }

    pub fn uniform_block_binding(&mut self, program: u32, index: u32, binding: u32) {
        if binding as usize >= MAX_UBO_BINDINGS {
            self.err(INVALID_VALUE);
            return;
        }
        let Some(l) = self
            .programs
            .get_mut(&program)
            .and_then(|p| p.linked.as_mut())
        else {
            self.err(INVALID_VALUE);
            return;
        };
        match l.block_bindings.get_mut(index as usize) {
            Some(b) => *b = binding,
            None => self.err(INVALID_VALUE),
        }
    }

    pub fn get_active_uniform_block_parameter(
        &mut self,
        program: u32,
        index: u32,
        pname: u32,
    ) -> Param {
        let binding = self
            .programs
            .get(&program)
            .and_then(|p| p.linked.as_ref())
            .and_then(|l| l.block_bindings.get(index as usize).copied());
        let Some(p) = self.linked_program(program) else {
            return Param::Null;
        };
        let Some(b) = p.blocks.get(index as usize).cloned() else {
            self.err(INVALID_VALUE);
            return Param::Null;
        };
        let members: Vec<u32> = p
            .uniforms
            .iter()
            .enumerate()
            .filter(|(_, u)| u.block.is_some_and(|m| m.block == index as usize))
            .map(|(i, _)| i as u32)
            .collect();
        match pname {
            UNIFORM_BLOCK_BINDING => Param::Int(binding.unwrap_or(0) as i64),
            UNIFORM_BLOCK_DATA_SIZE => Param::Int(b.data_size as i64),
            UNIFORM_BLOCK_ACTIVE_UNIFORMS => Param::Int(members.len() as i64),
            UNIFORM_BLOCK_ACTIVE_UNIFORM_INDICES => Param::Uints(members),
            UNIFORM_BLOCK_REFERENCED_BY_VERTEX_SHADER => Param::Bool(b.vertex),
            UNIFORM_BLOCK_REFERENCED_BY_FRAGMENT_SHADER => Param::Bool(b.fragment),
            _ => {
                self.err(INVALID_ENUM);
                Param::Null
            }
        }
    }

    pub fn get_uniform_indices(&mut self, program: u32, names: &[String]) -> Option<Vec<u32>> {
        let p = self.linked_program(program)?;
        Some(
            names
                .iter()
                .map(|n| {
                    p.uniforms
                        .iter()
                        .position(|u| {
                            u.name == *n
                                || (u.is_array && u.name.strip_suffix("[0]") == Some(n.as_str()))
                        })
                        .map_or(INVALID_INDEX, |i| i as u32)
                })
                .collect(),
        )
    }

    pub fn get_active_uniforms(&mut self, program: u32, indices: &[u32], pname: u32) -> Param {
        let Some(p) = self.linked_program(program) else {
            return Param::Null;
        };
        let mut out = Vec::new();
        for &i in indices {
            let Some(u) = p.uniforms.get(i as usize) else {
                self.err(INVALID_VALUE);
                return Param::Null;
            };
            out.push(u.clone());
        }
        match pname {
            UNIFORM_TYPE => Param::Uints(out.iter().map(|u| u.gl_type).collect()),
            UNIFORM_SIZE => Param::Uints(out.iter().map(|u| u.size).collect()),
            UNIFORM_BLOCK_INDEX => Param::Ints(
                out.iter()
                    .map(|u| u.block.map_or(-1, |m| m.block as i32))
                    .collect(),
            ),
            UNIFORM_OFFSET => Param::Ints(
                out.iter()
                    .map(|u| u.block.map_or(-1, |m| m.offset as i32))
                    .collect(),
            ),
            UNIFORM_ARRAY_STRIDE => Param::Ints(
                out.iter()
                    .map(|u| {
                        u.block
                            .map_or(-1, |m| if u.is_array { m.array_stride as i32 } else { 0 })
                    })
                    .collect(),
            ),
            UNIFORM_MATRIX_STRIDE => Param::Ints(
                out.iter()
                    .map(|u| u.block.map_or(-1, |m| m.matrix_stride as i32))
                    .collect(),
            ),
            UNIFORM_IS_ROW_MAJOR => Param::Bools(out.iter().map(|_| false).collect()),
            _ => {
                self.err(INVALID_ENUM);
                Param::Null
            }
        }
    }

    /// `getIndexedParameter(UNIFORM_BUFFER_BINDING|START|SIZE, i)`.
    pub fn get_indexed_parameter(&mut self, pname: u32, index: u32) -> Param {
        let Some(&(buf, off, size)) = self.ubo_bindings.get(index as usize) else {
            self.err(INVALID_VALUE);
            return Param::Null;
        };
        match pname {
            UNIFORM_BUFFER_BINDING => buf.map_or(Param::Null, |b| Param::Object("buffer", b)),
            UNIFORM_BUFFER_START => Param::Int(off as i64),
            UNIFORM_BUFFER_SIZE => Param::Int(size as i64),
            _ => {
                self.err(INVALID_ENUM);
                Param::Null
            }
        }
    }

    // ---- readback ----

    /// `readPixels`: returns the packed bytes (the caller copies them into
    /// the view) or None after recording an error.
    #[allow(clippy::too_many_arguments)]
    pub fn read_pixels(
        &mut self,
        x: i64,
        y: i64,
        w: i64,
        h: i64,
        format: u32,
        ty: u32,
    ) -> Option<Vec<u8>> {
        if self.lost {
            return None;
        }
        if w < 0 || h < 0 {
            self.err(INVALID_VALUE);
            return None;
        }
        if self.check_framebuffer(self.read_fb) != FRAMEBUFFER_COMPLETE {
            self.err(INVALID_FRAMEBUFFER_OPERATION);
            return None;
        }
        let storage = self.read_format()?;
        let allowed = match storage.integer() {
            Some(true) => format == RGBA_INTEGER && ty == INT,
            Some(false) => format == RGBA_INTEGER && ty == UNSIGNED_INT,
            None if matches!(
                storage,
                TexFormat::Rgba32F
                    | TexFormat::Rgba16F
                    | TexFormat::R32F
                    | TexFormat::R16F
                    | TexFormat::Rg16F
                    | TexFormat::Rg32F
            ) =>
            {
                format == RGBA && ty == FLOAT
            }
            None => {
                (format == RGBA && ty == UNSIGNED_BYTE)
                    || (self.webgl2 && format == RGBA && ty == UNSIGNED_BYTE)
            }
        };
        if !allowed {
            let (f, t) = self.implementation_read_format();
            if (format, ty) != (f, t) {
                self.err(if formats::client_bpp(format, ty).is_some() {
                    INVALID_OPERATION
                } else {
                    INVALID_ENUM
                });
                return None;
            }
        }
        let bpp = formats::client_bpp(format, ty)? as usize;
        let a = self.pack_alignment as usize;
        let row = (w as usize * bpp).div_ceil(a) * a;
        let mut out = vec![0u8; row * h as usize];
        if w == 0 || h == 0 {
            return Some(out);
        }
        let (fbw, fbh) = self.read_size();
        // Intersect with the framebuffer; outside pixels stay zero.
        let x0 = x.max(0).min(fbw as i64);
        let y0 = y.max(0).min(fbh as i64);
        let x1 = (x + w).max(0).min(fbw as i64);
        let y1 = (y + h).max(0).min(fbh as i64);
        if x1 <= x0 || y1 <= y0 {
            return Some(out);
        }
        let framebuffer = self.service_fb(self.read_fb);
        self.flush();
        let id = self.next_read;
        self.next_read += 1;
        let reply = self.transport.call(
            ToGl::Readback {
                context: self.id,
                id,
                read: Read::Pixels {
                    framebuffer,
                    attachment: 0,
                    x: x0 as u32,
                    y: y0 as u32,
                    width: (x1 - x0) as u32,
                    height: (y1 - y0) as u32,
                },
            },
            &|m| matches!(m, FromGl::Pixels { id: i, .. } if *i == id),
        );
        let Some(FromGl::Pixels {
            format: sf,
            width,
            height,
            data,
            ..
        }) = reply
        else {
            self.lose_now_because("readPixels got no answer");
            return None;
        };
        if data.is_empty() {
            return Some(out);
        }
        let packed = formats::pack(&data, width, height, sf, format, ty, 1)?;
        let prow = width as usize * bpp;
        for r in 0..height as usize {
            let dst = (r + (y0 - y) as usize) * row + (x0 - x) as usize * bpp;
            out[dst..dst + prow].copy_from_slice(&packed[r * prow..(r + 1) * prow]);
        }
        Some(out)
    }

    fn read_size(&self) -> (u32, u32) {
        match self.read_fb {
            None => (self.width, self.height),
            Some(fb) => {
                let f = &self.framebuffers[&fb];
                f.color
                    .iter()
                    .chain([&f.depth])
                    .flatten()
                    .filter_map(|a| self.att_size(*a))
                    .fold((u32::MAX, u32::MAX), |acc, (w, h, _)| {
                        (acc.0.min(w), acc.1.min(h))
                    })
            }
        }
    }

    fn implementation_read_format(&self) -> (u32, u32) {
        match self.read_format() {
            Some(f) if f.integer() == Some(true) => (RGBA_INTEGER, INT),
            Some(f) if f.integer() == Some(false) => (RGBA_INTEGER, UNSIGNED_INT),
            Some(TexFormat::Rgba32F | TexFormat::Rgba16F) => (RGBA, FLOAT),
            _ => (RGBA, UNSIGNED_BYTE),
        }
    }

    /// The drawing buffer (or last presented image) as straight-alpha
    /// RGBA8, top row first (`toDataURL`, `drawImage`, `texImage2D`).
    pub fn snapshot(&mut self) -> Option<(u32, u32, Vec<u8>)> {
        if self.lost {
            return None;
        }
        let read = if self.drawn || !self.presented || self.attrs.preserve_drawing_buffer {
            Read::Pixels {
                framebuffer: None,
                attachment: 0,
                x: 0,
                y: 0,
                width: self.width,
                height: self.height,
            }
        } else {
            Read::Presented
        };
        let premultiplied_surface = matches!(read, Read::Presented);
        self.flush();
        let id = self.next_read;
        self.next_read += 1;
        let reply = self.transport.call(
            ToGl::Readback {
                context: self.id,
                id,
                read,
            },
            &|m| matches!(m, FromGl::Pixels { id: i, .. } if *i == id),
        );
        let Some(FromGl::Pixels {
            width,
            height,
            data,
            ..
        }) = reply
        else {
            return None;
        };
        if data.len() < (width * height * 4) as usize {
            return None;
        }
        let row = width as usize * 4;
        let mut out = Vec::with_capacity(data.len());
        for r in (0..height as usize).rev() {
            out.extend_from_slice(&data[r * row..(r + 1) * row]);
        }
        let premultiplied = premultiplied_surface || self.attrs.premultiplied_alpha;
        for px in out.as_chunks_mut::<4>().0 {
            if !self.attrs.alpha {
                px[3] = 255;
            } else if premultiplied && px[3] != 0 && px[3] != 255 {
                let a = px[3] as u32;
                for c in &mut px[..3] {
                    *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
                }
            }
        }
        Some((width, height, out))
    }

    // ---- getParameter ----

    pub fn get_parameter(&mut self, pname: u32) -> Param {
        let st = &self.st;
        let l = &self.limits;
        let w2 = self.webgl2;
        let int = |v: u32| Param::Int(v as i64);
        let unit = self.units[self.active_unit as usize];
        let fbits = |c: &Context| -> [i32; 6] {
            match c.draw_fb {
                None => [
                    8,
                    8,
                    8,
                    if c.attrs.alpha { 8 } else { 0 },
                    if c.attrs.depth { 24 } else { 0 },
                    if c.attrs.stencil { 8 } else { 0 },
                ],
                Some(fb) => {
                    let f = &c.framebuffers[&fb];
                    let col = f.color[0]
                        .and_then(|a| c.att_format(a))
                        .map(format_bits)
                        .unwrap_or_default();
                    let dep = f
                        .depth
                        .and_then(|a| c.att_format(a))
                        .map(format_bits)
                        .unwrap_or_default();
                    let ste = f
                        .stencil
                        .and_then(|a| c.att_format(a))
                        .map(format_bits)
                        .unwrap_or_default();
                    [col[0], col[1], col[2], col[3], dep[4], ste[5]]
                }
            }
        };
        match pname {
            ACTIVE_TEXTURE => int(TEXTURE0 + self.active_unit),
            ALIASED_LINE_WIDTH_RANGE => Param::Floats(vec![1.0, 1.0]),
            ALIASED_POINT_SIZE_RANGE => Param::Floats(vec![1.0, 1024.0]),
            ALPHA_BITS => Param::Int(fbits(self)[3] as i64),
            RED_BITS | GREEN_BITS | BLUE_BITS => {
                Param::Int(fbits(self)[(pname - RED_BITS) as usize] as i64)
            }
            DEPTH_BITS => Param::Int(fbits(self)[4] as i64),
            STENCIL_BITS => Param::Int(fbits(self)[5] as i64),
            ARRAY_BUFFER_BINDING => self
                .array_buffer
                .map_or(Param::Null, |b| Param::Object("buffer", b)),
            ELEMENT_ARRAY_BUFFER_BINDING => self
                .cur_vao()
                .element
                .map_or(Param::Null, |b| Param::Object("buffer", b)),
            BLEND => Param::Bool(st.blend),
            BLEND_COLOR => Param::Floats(st.blend_color.to_vec()),
            BLEND_DST_ALPHA => int(st.blend_dst[1]),
            BLEND_DST_RGB => int(st.blend_dst[0]),
            BLEND_EQUATION_ALPHA => int(st.blend_eq[1]),
            BLEND_EQUATION_RGB => int(st.blend_eq[0]),
            BLEND_SRC_ALPHA => int(st.blend_src[1]),
            BLEND_SRC_RGB => int(st.blend_src[0]),
            COLOR_CLEAR_VALUE => Param::Floats(st.clear_color.to_vec()),
            COLOR_WRITEMASK => Param::Bools(st.color_mask.to_vec()),
            COMPRESSED_TEXTURE_FORMATS => Param::Uints(Vec::new()),
            CULL_FACE => Param::Bool(st.cull),
            CULL_FACE_MODE => int(st.cull_face),
            CURRENT_PROGRAM => self
                .program
                .map_or(Param::Null, |p| Param::Object("program", p)),
            DEPTH_CLEAR_VALUE => Param::Float(st.clear_depth as f64),
            DEPTH_FUNC => int(st.depth_func),
            DEPTH_RANGE => Param::Floats(st.depth_range.to_vec()),
            DEPTH_TEST => Param::Bool(st.depth_test),
            DEPTH_WRITEMASK => Param::Bool(st.depth_mask),
            DITHER => Param::Bool(st.dither),
            FRAMEBUFFER_BINDING => self
                .draw_fb
                .map_or(Param::Null, |f| Param::Object("framebuffer", f)),
            FRONT_FACE => int(st.front_face),
            GENERATE_MIPMAP_HINT => int(st.generate_mipmap_hint),
            LINE_WIDTH => Param::Float(st.line_width as f64),
            MAX_COMBINED_TEXTURE_IMAGE_UNITS => Param::Int(32),
            MAX_CUBE_MAP_TEXTURE_SIZE => int(l.max_cube_map_texture_size),
            MAX_FRAGMENT_UNIFORM_VECTORS => Param::Int(1024),
            MAX_RENDERBUFFER_SIZE => int(l.max_renderbuffer_size),
            MAX_TEXTURE_IMAGE_UNITS => Param::Int(16),
            MAX_TEXTURE_SIZE => int(l.max_texture_size),
            MAX_VARYING_VECTORS => Param::Int(15),
            MAX_VERTEX_ATTRIBS => int(l.max_vertex_attribs),
            MAX_VERTEX_TEXTURE_IMAGE_UNITS => Param::Int(16),
            MAX_VERTEX_UNIFORM_VECTORS => Param::Int(1024),
            MAX_VIEWPORT_DIMS => {
                Param::Ints(l.max_viewport_dims.iter().map(|v| *v as i32).collect())
            }
            PACK_ALIGNMENT => int(self.pack_alignment),
            POLYGON_OFFSET_FACTOR => Param::Float(st.polygon_offset[0] as f64),
            POLYGON_OFFSET_FILL => Param::Bool(st.polygon_offset_fill),
            POLYGON_OFFSET_UNITS => Param::Float(st.polygon_offset[1] as f64),
            RENDERBUFFER_BINDING => self
                .renderbuffer
                .map_or(Param::Null, |r| Param::Object("renderbuffer", r)),
            RENDERER => Param::String("WebKit WebGL".into()),
            SAMPLE_ALPHA_TO_COVERAGE => Param::Bool(st.alpha_to_coverage),
            SAMPLE_BUFFERS => Param::Int(if self.draw_fb.is_none() && self.attrs.antialias {
                1
            } else {
                0
            }),
            SAMPLE_COVERAGE => Param::Bool(st.sample_coverage),
            SAMPLE_COVERAGE_INVERT => Param::Bool(st.sample_coverage_invert),
            SAMPLE_COVERAGE_VALUE => Param::Float(st.sample_coverage_value as f64),
            SAMPLES => Param::Int(if self.draw_fb.is_none() && self.attrs.antialias {
                4
            } else {
                0
            }),
            SCISSOR_BOX => Param::Ints(st.scissor.to_vec()),
            SCISSOR_TEST => Param::Bool(st.scissor_test),
            SHADING_LANGUAGE_VERSION => Param::String(if w2 {
                "WebGL GLSL ES 3.00 (rustOmium)".into()
            } else {
                "WebGL GLSL ES 1.0 (rustOmium)".into()
            }),
            STENCIL_BACK_FAIL => int(st.stencil[1].fail),
            STENCIL_BACK_FUNC => int(st.stencil[1].func),
            STENCIL_BACK_PASS_DEPTH_FAIL => int(st.stencil[1].zfail),
            STENCIL_BACK_PASS_DEPTH_PASS => int(st.stencil[1].zpass),
            STENCIL_BACK_REF => Param::Int(st.stencil[1].reference as i64),
            STENCIL_BACK_VALUE_MASK => int(st.stencil[1].value_mask),
            STENCIL_BACK_WRITEMASK => int(st.stencil[1].writemask),
            STENCIL_CLEAR_VALUE => Param::Int(st.clear_stencil as i64),
            STENCIL_FAIL => int(st.stencil[0].fail),
            STENCIL_FUNC => int(st.stencil[0].func),
            STENCIL_PASS_DEPTH_FAIL => int(st.stencil[0].zfail),
            STENCIL_PASS_DEPTH_PASS => int(st.stencil[0].zpass),
            STENCIL_REF => Param::Int(st.stencil[0].reference as i64),
            STENCIL_TEST => Param::Bool(st.stencil_test),
            STENCIL_VALUE_MASK => int(st.stencil[0].value_mask),
            STENCIL_WRITEMASK => int(st.stencil[0].writemask),
            SUBPIXEL_BITS => Param::Int(4),
            TEXTURE_BINDING_2D => unit.d2.map_or(Param::Null, |t| Param::Object("texture", t)),
            TEXTURE_BINDING_CUBE_MAP => unit
                .cube
                .map_or(Param::Null, |t| Param::Object("texture", t)),
            UNPACK_ALIGNMENT => int(self.unpack.alignment),
            UNPACK_COLORSPACE_CONVERSION_WEBGL => int(self.colorspace_conversion),
            UNPACK_FLIP_Y_WEBGL => Param::Bool(self.unpack.flip_y),
            UNPACK_PREMULTIPLY_ALPHA_WEBGL => Param::Bool(self.unpack.premultiply),
            VENDOR => Param::String("WebKit".into()),
            VERSION => Param::String(if w2 {
                "WebGL 2.0 (rustOmium)".into()
            } else {
                "WebGL 1.0 (rustOmium)".into()
            }),
            VIEWPORT => Param::Ints(st.viewport.to_vec()),
            IMPLEMENTATION_COLOR_READ_FORMAT => int(self.implementation_read_format().0),
            IMPLEMENTATION_COLOR_READ_TYPE => int(self.implementation_read_format().1),
            UNMASKED_VENDOR_WEBGL if self.ext("WEBGL_debug_renderer_info") => {
                Param::String("rustOmium".into())
            }
            UNMASKED_RENDERER_WEBGL if self.ext("WEBGL_debug_renderer_info") => {
                Param::String("rustOmium WebGL (wgpu)".into())
            }
            MAX_TEXTURE_MAX_ANISOTROPY_EXT if self.ext("EXT_texture_filter_anisotropic") => {
                Param::Float(16.0)
            }
            VERTEX_ARRAY_BINDING if w2 || self.ext("OES_vertex_array_object") => self
                .vao
                .map_or(Param::Null, |v| Param::Object("vertexArray", v)),
            FRAGMENT_SHADER_DERIVATIVE_HINT if w2 || self.ext("OES_standard_derivatives") => {
                int(st.derivative_hint)
            }
            MAX_DRAW_BUFFERS if w2 => Param::Int(4),
            MAX_COLOR_ATTACHMENTS if w2 => Param::Int(4),
            DRAW_BUFFER0..=DRAW_BUFFER15 if w2 => {
                let i = (pname - DRAW_BUFFER0) as usize;
                Param::Int(match self.draw_fb {
                    None => {
                        if i == 0 {
                            self.default_draw_buffer
                        } else {
                            NONE
                        }
                    }
                    Some(fb) => self.framebuffers[&fb]
                        .draw_buffers
                        .get(i)
                        .copied()
                        .unwrap_or(NONE),
                } as i64)
            }
            READ_BUFFER if w2 => Param::Int(match self.read_fb {
                None => self.default_read_buffer,
                Some(fb) => self.framebuffers[&fb].read_buffer,
            } as i64),
            MAX_3D_TEXTURE_SIZE if w2 => int(l.max_3d_texture_size),
            MAX_ARRAY_TEXTURE_LAYERS if w2 => int(l.max_array_texture_layers),
            MAX_SAMPLES if w2 => int(l.max_samples),
            MAX_ELEMENT_INDEX if w2 => Param::Int(u32::MAX as i64),
            MAX_ELEMENTS_INDICES | MAX_ELEMENTS_VERTICES if w2 => Param::Int(1 << 20),
            MAX_FRAGMENT_INPUT_COMPONENTS | MAX_VERTEX_OUTPUT_COMPONENTS if w2 => Param::Int(60),
            MAX_FRAGMENT_UNIFORM_COMPONENTS | MAX_VERTEX_UNIFORM_COMPONENTS if w2 => {
                Param::Int(4096)
            }
            MAX_COMBINED_FRAGMENT_UNIFORM_COMPONENTS | MAX_COMBINED_VERTEX_UNIFORM_COMPONENTS
                if w2 =>
            {
                Param::Int(4096 + 12 * 4096)
            }
            MAX_FRAGMENT_UNIFORM_BLOCKS | MAX_VERTEX_UNIFORM_BLOCKS if w2 => Param::Int(12),
            MAX_COMBINED_UNIFORM_BLOCKS | MAX_UNIFORM_BUFFER_BINDINGS if w2 => Param::Int(24),
            MAX_UNIFORM_BLOCK_SIZE if w2 => Param::Int(65536),
            UNIFORM_BUFFER_OFFSET_ALIGNMENT if w2 => Param::Int(256),
            MAX_PROGRAM_TEXEL_OFFSET if w2 => Param::Int(7),
            MIN_PROGRAM_TEXEL_OFFSET if w2 => Param::Int(-8),
            MAX_TEXTURE_LOD_BIAS if w2 => Param::Float(15.0),
            MAX_VARYING_COMPONENTS if w2 => Param::Int(60),
            MAX_SERVER_WAIT_TIMEOUT if w2 => Param::Int(0),
            MAX_CLIENT_WAIT_TIMEOUT_WEBGL if w2 => Param::Int(0),
            MAX_TRANSFORM_FEEDBACK_INTERLEAVED_COMPONENTS
            | MAX_TRANSFORM_FEEDBACK_SEPARATE_ATTRIBS
            | MAX_TRANSFORM_FEEDBACK_SEPARATE_COMPONENTS
                if w2 =>
            {
                Param::Int(4)
            }
            TEXTURE_BINDING_3D if w2 => {
                unit.d3.map_or(Param::Null, |t| Param::Object("texture", t))
            }
            TEXTURE_BINDING_2D_ARRAY if w2 => unit
                .d2array
                .map_or(Param::Null, |t| Param::Object("texture", t)),
            SAMPLER_BINDING if w2 => unit
                .sampler
                .map_or(Param::Null, |s| Param::Object("sampler", s)),
            READ_FRAMEBUFFER_BINDING if w2 => self
                .read_fb
                .map_or(Param::Null, |f| Param::Object("framebuffer", f)),
            COPY_READ_BUFFER_BINDING if w2 => self
                .copy_read
                .map_or(Param::Null, |b| Param::Object("buffer", b)),
            COPY_WRITE_BUFFER_BINDING if w2 => self
                .copy_write
                .map_or(Param::Null, |b| Param::Object("buffer", b)),
            UNIFORM_BUFFER_BINDING if w2 => self
                .uniform_buffer
                .map_or(Param::Null, |b| Param::Object("buffer", b)),
            PIXEL_PACK_BUFFER_BINDING if w2 => self
                .pixel_pack
                .map_or(Param::Null, |b| Param::Object("buffer", b)),
            PIXEL_UNPACK_BUFFER_BINDING if w2 => self
                .pixel_unpack
                .map_or(Param::Null, |b| Param::Object("buffer", b)),
            TRANSFORM_FEEDBACK_BINDING | TRANSFORM_FEEDBACK_BUFFER_BINDING if w2 => Param::Null,
            RASTERIZER_DISCARD if w2 => Param::Bool(st.rasterizer_discard),
            UNPACK_ROW_LENGTH if w2 => int(self.unpack.row_length),
            UNPACK_SKIP_ROWS if w2 => int(self.unpack.skip_rows),
            UNPACK_SKIP_PIXELS if w2 => int(self.unpack.skip_pixels),
            UNPACK_IMAGE_HEIGHT | UNPACK_SKIP_IMAGES | PACK_ROW_LENGTH | PACK_SKIP_ROWS
            | PACK_SKIP_PIXELS
                if w2 =>
            {
                Param::Int(0)
            }
            TRANSFORM_FEEDBACK_ACTIVE | TRANSFORM_FEEDBACK_PAUSED if w2 => Param::Bool(false),
            _ => {
                self.err(INVALID_ENUM);
                Param::Null
            }
        }
    }

    /// `getShaderPrecisionFormat`: (rangeMin, rangeMax, precision).
    pub fn shader_precision_format(
        &mut self,
        shader: u32,
        precision: u32,
    ) -> Option<(i32, i32, i32)> {
        if !matches!(shader, VERTEX_SHADER | FRAGMENT_SHADER) {
            self.err(INVALID_ENUM);
            return None;
        }
        match precision {
            LOW_FLOAT | MEDIUM_FLOAT | HIGH_FLOAT => Some((127, 127, 23)),
            LOW_INT | MEDIUM_INT | HIGH_INT => Some((31, 30, 0)),
            _ => {
                self.err(INVALID_ENUM);
                None
            }
        }
    }

    /// Ids of every object (for reinitialising after a restore).
    pub fn object_count(&self) -> usize {
        self.buffers.len() + self.textures.len() + self.programs.len() + self.shaders.len()
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        if !self.lost {
            self.transport.send(ToGl::Destroy { context: self.id });
        }
    }
}

use formats::Resolved;
