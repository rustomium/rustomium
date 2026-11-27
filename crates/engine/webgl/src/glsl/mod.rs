//! GLSL ES 1.00 / 3.00 → WGSL translator.
//!
//! [`compile`] runs the preprocessor, parser and checker for one shader
//! (`compileShader`: status and info log are known immediately); [`link`]
//! matches two compiled shaders, assigns locations and bindings, emits the
//! WGSL of both stages and produces the reflection data WebGL's getters
//! need. Entry points depend on draw-time state (attribute formats, render
//! target kinds), so they are generated per variant by
//! [`Program::vertex_module`] and [`Program::fragment_module`].
//!
//! Bindings (group 0): 0 = vertex uniforms (`var<storage, read>`),
//! 1 = fragment uniforms, then texture `2 + 2k` and sampler `3 + 2k` for
//! sampler leaf `k` of [`Program::samplers`].

#![allow(clippy::type_complexity, clippy::while_let_loop)]

mod check;
mod emit;
mod ir;
mod parse;
mod pp;
mod types;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;
use std::sync::Arc;

pub use ir::Stage;
pub use types::{SamplerDim, SamplerTy, Scalar, Ty};

use emit::{Emitter, StageLayout};
use ir::{BuiltinVar, GKind, Module};
use types::StructDef;

/// Bytes at the start of the vertex uniform block that are not user
/// uniforms: the service's viewport correction (`_vp`, 16 bytes) and the
/// renderer's point-sprite scale (`_ps`, 16 bytes).
pub const VERTEX_HEADER: u32 = 32;

/// Maximum source length accepted by `shaderSource` (bytes).
pub const MAX_SOURCE_LEN: usize = 1 << 20;

/// Info-log collector.
#[derive(Debug, Default)]
pub struct Diag {
    log: String,
    errors: usize,
}

impl Diag {
    pub(crate) fn error(&mut self, line: u32, msg: &str) {
        self.errors += 1;
        if self.errors <= 64 {
            let _ = writeln!(self.log, "ERROR: 0:{line}: {msg}");
        }
    }
    /// No errors so far.
    pub fn ok(&self) -> bool {
        self.errors == 0
    }
    /// The info log.
    pub fn log(&self) -> &str {
        &self.log
    }
}

/// Options for [`compile`].
#[derive(Clone, Debug, Default)]
pub struct CompileOptions {
    /// The context is WebGL 2 (`#version 300 es` allowed).
    pub webgl2: bool,
    /// Enabled WebGL extensions whose shader macros are predefined
    /// (e.g. `GL_OES_standard_derivatives`).
    pub macros: Vec<String>,
}

/// A compiled shader.
#[derive(Clone, Debug)]
pub struct Compiled {
    pub(crate) module: Arc<Module>,
}

impl Compiled {
    pub fn stage(&self) -> Stage {
        self.module.stage
    }
    pub fn version(&self) -> u32 {
        self.module.version
    }
}

/// Compiles one shader. Returns the module or the info log.
pub fn compile(src: &str, stage: Stage, opts: &CompileOptions) -> Result<Compiled, String> {
    let mut diag = Diag::default();
    if src.len() > MAX_SOURCE_LEN {
        return Err("ERROR: 0:0: shader source too long\n".into());
    }
    let macros: Vec<(&str, &str)> = opts.macros.iter().map(|m| (m.as_str(), "1")).collect();
    let pre = pp::preprocess(src, &macros, &mut diag);
    if pre.version == 300 && !opts.webgl2 {
        diag.error(1, "'300' : #version 300 es requires WebGL 2");
    }
    if !diag.ok() {
        return Err(diag.log);
    }
    let unit = {
        let mut p = parse::Parser::new(&pre.tokens, pre.version, &mut diag);
        p.translation_unit()
    };
    if !diag.ok() {
        return Err(diag.log);
    }
    let ext: HashSet<String> = pre
        .extensions
        .iter()
        .cloned()
        .chain(opts.macros.iter().cloned())
        .collect();
    let module = check::Checker::new(stage, pre.version, &ext, &mut diag).run(&unit);
    match module {
        Some(m) if diag.ok() => Ok(Compiled {
            module: Arc::new(m),
        }),
        _ => Err(if diag.log.is_empty() {
            "ERROR: 0:0: compilation failed\n".into()
        } else {
            diag.log
        }),
    }
}

/// GL type enum of a GLSL type (for `getActiveUniform`/`getActiveAttrib`).
pub fn gl_type(t: &Ty) -> u32 {
    use Scalar::*;
    match t {
        Ty::Scalar(Float) => 0x1406,
        Ty::Scalar(Int) => 0x1404,
        Ty::Scalar(Uint) => 0x1405,
        Ty::Scalar(Bool) => 0x8B56,
        Ty::Vec(Float, n) => 0x8B50 + (*n as u32 - 2),
        Ty::Vec(Int, n) => 0x8B53 + (*n as u32 - 2),
        Ty::Vec(Bool, n) => 0x8B57 + (*n as u32 - 2),
        Ty::Vec(Uint, n) => 0x8DC6 + (*n as u32 - 2),
        Ty::Mat(2, 2) => 0x8B5A,
        Ty::Mat(3, 3) => 0x8B5B,
        Ty::Mat(4, 4) => 0x8B5C,
        Ty::Mat(2, 3) => 0x8B65,
        Ty::Mat(2, 4) => 0x8B66,
        Ty::Mat(3, 2) => 0x8B67,
        Ty::Mat(3, 4) => 0x8B68,
        Ty::Mat(4, 2) => 0x8B69,
        Ty::Mat(4, 3) => 0x8B6A,
        Ty::Sampler(s) => match (s.dim, s.kind, s.shadow) {
            (SamplerDim::D2, Float, false) => 0x8B5E,
            (SamplerDim::Cube, Float, false) => 0x8B60,
            (SamplerDim::D3, Float, false) => 0x8B5F,
            (SamplerDim::D2Array, Float, false) => 0x8DC1,
            (SamplerDim::D2, Float, true) => 0x8B62,
            (SamplerDim::Cube, Float, true) => 0x8DC5,
            (SamplerDim::D2Array, Float, true) => 0x8DC4,
            (SamplerDim::D2, Int, _) => 0x8DCA,
            (SamplerDim::D3, Int, _) => 0x8DCB,
            (SamplerDim::Cube, Int, _) => 0x8DCC,
            (SamplerDim::D2Array, Int, _) => 0x8DCF,
            (SamplerDim::D2, _, _) => 0x8DD2,
            (SamplerDim::D3, _, _) => 0x8DD3,
            (SamplerDim::Cube, _, _) => 0x8DD4,
            (SamplerDim::D2Array, _, _) => 0x8DD7,
        },
        _ => 0,
    }
}

/// Where one stage stores a uniform leaf.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UniformTarget {
    pub stage: Stage,
    /// Byte offset of element 0 in the stage's uniform block.
    pub offset: u32,
    /// Byte distance between array elements.
    pub stride: u32,
}

/// An active uniform as `getActiveUniform` reports it (arrays of basic
/// types are one entry named `name[0]` with `size` elements).
#[derive(Clone, Debug)]
pub struct ActiveUniform {
    pub name: String,
    pub ty: Ty,
    pub gl_type: u32,
    pub size: u32,
    pub is_array: bool,
    /// Storage locations (empty for samplers).
    pub targets: Vec<UniformTarget>,
    /// For samplers: index into [`Program::samplers`] of element 0.
    pub sampler: Option<usize>,
    /// For members of uniform blocks: where the data is in the buffer.
    pub block: Option<BlockMember>,
}

/// A uniform-block member's std140 placement in the bound buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockMember {
    /// Index into [`Program::blocks`].
    pub block: usize,
    pub offset: u32,
    pub array_stride: u32,
    pub matrix_stride: u32,
}

/// An active uniform block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UniformBlock {
    pub name: String,
    /// std140 size of the block's data.
    pub data_size: u32,
    pub vertex: bool,
    pub fragment: bool,
}

/// std140 alignment and size.
fn std140(ty: &Ty, structs: &[StructDef]) -> (u32, u32) {
    match ty {
        Ty::Scalar(_) => (4, 4),
        Ty::Vec(_, 2) => (8, 8),
        Ty::Vec(_, 3) => (16, 12),
        Ty::Vec(_, _) => (16, 16),
        Ty::Mat(c, _) => (16, *c as u32 * 16),
        Ty::Array(e, n) => {
            let (a, sz) = std140(e, structs);
            let stride = types::round_up(types::round_up(sz, a), 16);
            (a.max(16), n * stride)
        }
        Ty::Struct(id) => {
            let mut off = 0;
            let mut align = 16;
            for f in &structs[*id].fields {
                let (a, sz) = std140(&f.ty, structs);
                off = types::round_up(off, a) + sz;
                align = align.max(a);
            }
            (align, types::round_up(off, align))
        }
        _ => (4, 0),
    }
}

/// std140 (offset, array stride, matrix stride) of each uniform leaf, in
/// the order of [`uniform_leaves`].
fn std140_leaves(ty: &Ty, structs: &[StructDef], offset: u32, out: &mut Vec<(u32, u32, u32)>) {
    let mstride = |t: &Ty| if matches!(t, Ty::Mat(..)) { 16 } else { 0 };
    match ty {
        Ty::Struct(id) => {
            let mut off = offset;
            for f in &structs[*id].fields {
                let (a, sz) = std140(&f.ty, structs);
                off = types::round_up(off, a);
                std140_leaves(&f.ty, structs, off, out);
                off += sz;
            }
        }
        Ty::Array(e, n) => {
            let (a, sz) = std140(e, structs);
            let stride = types::round_up(types::round_up(sz, a), 16);
            if matches!(**e, Ty::Struct(_)) {
                for i in 0..*n {
                    std140_leaves(e, structs, offset + i * stride, out);
                }
            } else {
                out.push((offset, stride, mstride(e)));
            }
        }
        t => out.push((offset, 0, mstride(t))),
    }
}

/// A texture/sampler binding pair.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SamplerBinding {
    pub ty: SamplerTy,
    /// Binding of the texture; the sampler is `binding + 1`.
    pub binding: u32,
    pub vertex: bool,
    pub fragment: bool,
}

/// An active vertex attribute.
#[derive(Clone, Debug)]
pub struct ActiveAttrib {
    pub name: String,
    pub ty: Ty,
    pub gl_type: u32,
    /// First location; matrices use `columns` consecutive locations.
    pub location: u32,
}

impl ActiveAttrib {
    /// Number of locations used.
    pub fn locations(&self) -> u32 {
        match self.ty {
            Ty::Mat(c, _) => c as u32,
            _ => 1,
        }
    }
    /// Scalar kind of the attribute.
    pub fn kind(&self) -> Scalar {
        self.ty.scalar().unwrap_or(Scalar::Float)
    }
}

/// How vertex data reaches one attribute location at draw time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum AttrInput {
    /// Float data (float, normalized, half formats): `vec4<f32>`.
    Float,
    /// Float data in a 4-component format whose 4th component is padding:
    /// `w` is forced to 1.
    FloatPadW,
    /// Integer data as `vec4<i32>` / `vec4<u32>`.
    Sint,
    Uint,
}

/// A fragment output location's render target kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum TargetKind {
    Float,
    Sint,
    Uint,
}

#[derive(Clone, Debug)]
struct VaryingSlot {
    /// Access path suffix (`""`, `"[1]"`, `"[0]"` on a matrix…).
    path: String,
    ty: Ty,
    flat: bool,
    location: u32,
}

/// A linked program.
#[derive(Clone, Debug)]
pub struct Program {
    pub attributes: Vec<ActiveAttrib>,
    pub uniforms: Vec<ActiveUniform>,
    pub blocks: Vec<UniformBlock>,
    pub samplers: Vec<SamplerBinding>,
    pub vertex_uniform_size: u32,
    pub fragment_uniform_size: u32,
    /// Fragment output locations that are written (location → kind).
    pub outputs: BTreeMap<u32, Scalar>,
    vs: Arc<Module>,
    fs: Arc<Module>,
    vs_body: String,
    fs_body: String,
    /// (VS global, FS global, slots) per linked varying.
    varyings: Vec<(usize, usize, Vec<VaryingSlot>)>,
    /// Attribute global → location.
    attr_globals: Vec<(usize, u32)>,
    /// Fragment outputs: (global or builtin, location, element count).
    frag_outputs: Vec<(FragOut, u32)>,
    uses_frag_depth: bool,
}

#[derive(Clone, Debug)]
enum FragOut {
    /// `out` variable (global index), possibly an array.
    Var(usize),
    FragColor,
    FragData,
}

fn flatten(ty: &Ty, path: String, flat: bool, out: &mut Vec<(String, Ty, bool)>) {
    match ty {
        Ty::Mat(c, r) => {
            for i in 0..*c {
                out.push((format!("{path}[{i}]"), Ty::Vec(Scalar::Float, *r), flat));
            }
        }
        Ty::Array(e, n) => {
            for i in 0..*n {
                flatten(e, format!("{path}[{i}]"), flat, out);
            }
        }
        _ => out.push((path, ty.clone(), flat)),
    }
}

/// Uniform leaves: (API name, type, is_array, size, offset in the global,
/// stride, sampler element base).
fn uniform_leaves(
    ty: &Ty,
    name: String,
    structs: &[StructDef],
    offset: u32,
    out: &mut Vec<(String, Ty, bool, u32, u32, u32)>,
) {
    match ty {
        Ty::Struct(id) => {
            let mut off = offset;
            for f in &structs[*id].fields {
                let (a, s) = f.ty.layout(structs);
                off = types::round_up(off, a);
                uniform_leaves(&f.ty, format!("{name}.{}", f.name), structs, off, out);
                off += s;
            }
        }
        Ty::Array(e, n) => match &**e {
            Ty::Struct(_) => {
                let stride = e.stride(structs);
                for i in 0..*n {
                    uniform_leaves(e, format!("{name}[{i}]"), structs, offset + i * stride, out);
                }
            }
            el => out.push((
                format!("{name}[0]"),
                el.clone(),
                true,
                *n,
                offset,
                e.stride(structs),
            )),
        },
        t => out.push((name, t.clone(), false, 1, offset, 0)),
    }
}

/// Links a vertex and a fragment shader. `bound` holds `bindAttribLocation`
/// requests. Returns the program or the info log.
pub fn link(
    vs: &Compiled,
    fs: &Compiled,
    bound: &HashMap<String, u32>,
    max_attribs: u32,
) -> Result<Program, String> {
    let (v, f) = (&vs.module, &fs.module);
    let mut log = String::new();
    if v.stage != Stage::Vertex || f.stage != Stage::Fragment {
        return Err("ERROR: wrong shader types attached\n".into());
    }
    if v.version != f.version {
        return Err(
            "ERROR: vertex and fragment shaders must use the same shading language version\n"
                .into(),
        );
    }
    // Varyings.
    let mut varyings = Vec::new();
    let mut loc = 0u32;
    for (fg, fgl) in f.globals.iter().enumerate() {
        if fgl.kind != GKind::Varying || !f.used_globals.contains(&fg) {
            continue;
        }
        let Some((vg, vgl)) = v
            .globals
            .iter()
            .enumerate()
            .find(|(_, g)| g.kind == GKind::Varying && g.name == fgl.name)
        else {
            let _ = writeln!(
                log,
                "ERROR: varying '{}' is not declared in the vertex shader",
                fgl.name
            );
            continue;
        };
        if vgl.ty.glsl(&v.structs) != fgl.ty.glsl(&f.structs) {
            let _ = writeln!(
                log,
                "ERROR: varying '{}' has different types in the two shaders",
                fgl.name
            );
            continue;
        }
        if vgl.flat != fgl.flat && v.version >= 300 {
            let _ = writeln!(
                log,
                "ERROR: interpolation qualifiers of '{}' differ",
                fgl.name
            );
        }
        let mut flat_slots = Vec::new();
        flatten(
            &fgl.ty,
            String::new(),
            fgl.flat || vgl.flat,
            &mut flat_slots,
        );
        let slots = flat_slots
            .into_iter()
            .map(|(path, ty, flat)| {
                let s = VaryingSlot {
                    path,
                    flat: flat || ty.is_int_like(),
                    ty,
                    location: loc,
                };
                loc += 1;
                s
            })
            .collect();
        varyings.push((vg, fg, slots));
    }
    if loc > 15 {
        let _ = writeln!(log, "ERROR: too many varyings ({loc} vectors, at most 15)");
    }
    // Uniforms: same name in both stages must have the same type.
    for (g, gl) in v.globals.iter().enumerate() {
        if gl.kind != GKind::Uniform {
            continue;
        }
        if let Some(fgl) = f
            .globals
            .iter()
            .find(|x| x.kind == GKind::Uniform && x.name == gl.name)
            && (gl.ty.glsl(&v.structs) != fgl.ty.glsl(&f.structs)
                || gl.ty.layout(&v.structs) != fgl.ty.layout(&f.structs))
        {
            let _ = writeln!(log, "ERROR: uniform '{}' differs between shaders", gl.name);
        }
        let _ = g;
    }
    // Attributes.
    let mut attrs: Vec<(usize, &ir::Global)> = v
        .globals
        .iter()
        .enumerate()
        .filter(|(g, x)| x.kind == GKind::Attribute && v.used_globals.contains(g))
        .collect();
    attrs.sort_by_key(|(g, _)| *g);
    let mut used_locs = vec![false; max_attribs as usize];
    let mut attributes = Vec::new();
    let mut attr_globals = Vec::new();
    let count = |t: &Ty| match t {
        Ty::Mat(c, _) => *c as u32,
        _ => 1,
    };
    let mut pending = Vec::new();
    for (g, gl) in &attrs {
        let fixed = gl.location.or_else(|| bound.get(&gl.name).copied());
        match fixed {
            Some(l) => {
                let n = count(&gl.ty);
                if l + n > max_attribs {
                    let _ = writeln!(log, "ERROR: attribute '{}' location out of range", gl.name);
                    continue;
                }
                for k in l..l + n {
                    if used_locs[k as usize] {
                        let _ =
                            writeln!(log, "ERROR: attribute locations of '{}' overlap", gl.name);
                    }
                    used_locs[k as usize] = true;
                }
                attr_globals.push((*g, l));
            }
            None => pending.push((*g, *gl)),
        }
    }
    for (g, gl) in pending {
        let n = count(&gl.ty);
        let Some(l) = (0..=max_attribs.saturating_sub(n))
            .find(|&l| (l..l + n).all(|k| !used_locs[k as usize]))
        else {
            let _ = writeln!(log, "ERROR: too many vertex attributes");
            continue;
        };
        for k in l..l + n {
            used_locs[k as usize] = true;
        }
        attr_globals.push((g, l));
    }
    attr_globals.sort_by_key(|(g, _)| *g);
    for (g, l) in &attr_globals {
        let gl = &v.globals[*g];
        attributes.push(ActiveAttrib {
            name: gl.name.clone(),
            ty: gl.ty.clone(),
            gl_type: gl_type(&gl.ty),
            location: *l,
        });
    }
    // Fragment outputs.
    let mut frag_outputs = Vec::new();
    let mut outputs = BTreeMap::new();
    let mut uses_frag_depth = false;
    for (g, gl) in f.globals.iter().enumerate() {
        if !f.used_globals.contains(&g) {
            continue;
        }
        match gl.kind {
            GKind::FragOut => {
                let n = match &gl.ty {
                    Ty::Array(_, n) => *n,
                    _ => 1,
                };
                let l = gl.location.unwrap_or(0);
                let kind = gl.ty.scalar().or_else(|| match &gl.ty {
                    Ty::Array(e, _) => e.scalar(),
                    _ => None,
                });
                for k in l..l + n {
                    if outputs.insert(k, kind.unwrap_or(Scalar::Float)).is_some() {
                        let _ = writeln!(log, "ERROR: fragment output locations overlap");
                    }
                }
                frag_outputs.push((FragOut::Var(g), l));
            }
            GKind::Builtin(BuiltinVar::FragColor) => {
                frag_outputs.push((FragOut::FragColor, 0));
                outputs.insert(0, Scalar::Float);
            }
            GKind::Builtin(BuiltinVar::FragData) => {
                frag_outputs.push((FragOut::FragData, 0));
                for k in 0..check::MAX_DRAW_BUFFERS as u32 {
                    outputs.insert(k, Scalar::Float);
                }
            }
            GKind::Builtin(BuiltinVar::FragDepth) => uses_frag_depth = true,
            _ => {}
        }
    }
    let unnamed_outs = f
        .globals
        .iter()
        .enumerate()
        .filter(|(g, x)| {
            x.kind == GKind::FragOut && f.used_globals.contains(g) && x.location.is_none()
        })
        .count();
    if unnamed_outs > 1 {
        let _ = writeln!(
            log,
            "ERROR: with several fragment outputs, each needs layout(location)"
        );
    }
    if outputs.keys().any(|&k| k >= check::MAX_DRAW_BUFFERS as u32) {
        let _ = writeln!(log, "ERROR: fragment output location out of range");
    }
    // Uniform storage per stage, samplers program-wide.
    let mut samplers: Vec<SamplerBinding> = Vec::new();
    let mut sampler_index: HashMap<(String, Option<u32>), usize> = HashMap::new();
    let mut uniforms: Vec<ActiveUniform> = Vec::new();
    let mut blocks: Vec<UniformBlock> = Vec::new();
    let mut uniform_index: HashMap<String, usize> = HashMap::new();
    let mut layouts = [StageLayout::default(), StageLayout::default()];
    let mut sizes = [0u32; 2];
    for (si, m) in [v, f].iter().enumerate() {
        let stage = m.stage;
        // Uniform blocks of this stage: global -> (program block, std140
        // base offset, instance block).
        let mut block_of: HashMap<usize, (usize, u32, bool)> = HashMap::new();
        for bi in &m.blocks {
            if !bi.globals.iter().any(|g| m.used_globals.contains(g)) {
                continue;
            }
            let b = match blocks.iter().position(|x| x.name == bi.name) {
                Some(b) => b,
                None => {
                    blocks.push(UniformBlock {
                        name: bi.name.clone(),
                        data_size: 0,
                        vertex: false,
                        fragment: false,
                    });
                    blocks.len() - 1
                }
            };
            if stage == Stage::Vertex {
                blocks[b].vertex = true;
            } else {
                blocks[b].fragment = true;
            }
            let mut off = 0;
            for &g in &bi.globals {
                let (a, sz) = std140(&m.globals[g].ty, &m.structs);
                off = types::round_up(off, a);
                block_of.insert(g, (b, if bi.instance { 0 } else { off }, bi.instance));
                off += sz;
            }
            blocks[b].data_size = blocks[b].data_size.max(types::round_up(off, 16));
        }
        // The vertex block starts with the service's viewport header.
        let mut offset = if stage == Stage::Vertex {
            VERTEX_HEADER
        } else {
            0
        };
        for (g, gl) in m.globals.iter().enumerate() {
            if gl.kind != GKind::Uniform || !m.used_globals.contains(&g) {
                continue;
            }
            if gl.ty.has_sampler(&m.structs) {
                let (st, n) = match &gl.ty {
                    Ty::Sampler(s) => (*s, None),
                    Ty::Array(e, n) => match **e {
                        Ty::Sampler(s) => (s, Some(*n)),
                        _ => {
                            let _ = writeln!(
                                log,
                                "ERROR: samplers inside uniform structs are not supported"
                            );
                            continue;
                        }
                    },
                    _ => {
                        let _ = writeln!(
                            log,
                            "ERROR: samplers inside uniform structs are not supported"
                        );
                        continue;
                    }
                };
                let elems: Vec<Option<u32>> = match n {
                    None => vec![None],
                    Some(n) => (0..n).map(Some).collect(),
                };
                let mut first = None;
                for e in &elems {
                    let key = (gl.name.clone(), *e);
                    let idx = *sampler_index.entry(key).or_insert_with(|| {
                        samplers.push(SamplerBinding {
                            ty: st,
                            binding: 2 + 2 * samplers.len() as u32,
                            vertex: false,
                            fragment: false,
                        });
                        samplers.len() - 1
                    });
                    if samplers[idx].ty != st {
                        let _ =
                            writeln!(log, "ERROR: sampler '{}' differs between shaders", gl.name);
                    }
                    if stage == Stage::Vertex {
                        samplers[idx].vertex = true;
                    } else {
                        samplers[idx].fragment = true;
                    }
                    layouts[si].samplers.insert((g, *e), samplers[idx].binding);
                    first.get_or_insert(idx);
                }
                let api_name = if n.is_some() {
                    format!("{}[0]", gl.name)
                } else {
                    gl.name.clone()
                };
                if !uniform_index.contains_key(&api_name) {
                    uniform_index.insert(api_name.clone(), uniforms.len());
                    uniforms.push(ActiveUniform {
                        name: api_name,
                        ty: Ty::Sampler(st),
                        gl_type: gl_type(&Ty::Sampler(st)),
                        size: n.unwrap_or(1),
                        is_array: n.is_some(),
                        targets: Vec::new(),
                        sampler: first,
                        block: None,
                    });
                }
                continue;
            }
            let (a, s) = gl.ty.layout(&m.structs);
            offset = types::round_up(offset, a);
            layouts[si].uniforms.push(g);
            let mut leaves = Vec::new();
            // Members of uniform blocks: GL names instance-block members
            // `Block.member`, and their data comes from a buffer (std140).
            let in_block = block_of.get(&g).cloned();
            let api_name = match &in_block {
                Some((b, _, true)) => blocks[*b].name.clone(),
                _ => gl.name.clone(),
            };
            uniform_leaves(&gl.ty, api_name, &m.structs, offset, &mut leaves);
            let mut std_leaves = Vec::new();
            if let Some((_, base, _)) = &in_block {
                std140_leaves(&gl.ty, &m.structs, *base, &mut std_leaves);
            }
            for (k, (name, ty, is_array, size, off, stride)) in leaves.into_iter().enumerate() {
                let member = in_block.as_ref().and_then(|(b, _, _)| {
                    std_leaves.get(k).map(|&(o, a, ms)| BlockMember {
                        block: *b,
                        offset: o,
                        array_stride: a,
                        matrix_stride: ms,
                    })
                });
                let idx = *uniform_index.entry(name.clone()).or_insert_with(|| {
                    uniforms.push(ActiveUniform {
                        name,
                        gl_type: gl_type(&ty),
                        ty,
                        size,
                        is_array,
                        targets: Vec::new(),
                        sampler: None,
                        block: member,
                    });
                    uniforms.len() - 1
                });
                uniforms[idx].targets.push(UniformTarget {
                    stage,
                    offset: off,
                    stride,
                });
            }
            offset += s;
        }
        if !layouts[si].uniforms.is_empty() || stage == Stage::Vertex {
            layouts[si].uniform_binding = Some(si as u32);
            sizes[si] = types::round_up(offset.max(16), 16);
        }
    }
    let sampler_count_vs = samplers.iter().filter(|s| s.vertex).count();
    let sampler_count_fs = samplers.iter().filter(|s| s.fragment).count();
    if sampler_count_vs > 16 || sampler_count_fs > 16 {
        let _ = writeln!(log, "ERROR: too many samplers (at most 16 per shader)");
    }
    if !log.is_empty() {
        return Err(log);
    }
    let (vs_body, ve) = Emitter::new(v, &layouts[0]).module();
    let (fs_body, fe) = Emitter::new(f, &layouts[1]).module();
    if !ve.is_empty() || !fe.is_empty() {
        let mut log = String::new();
        for e in ve.iter().chain(&fe) {
            let _ = writeln!(log, "ERROR: unsupported: {e}");
        }
        return Err(log);
    }
    Ok(Program {
        attributes,
        uniforms,
        blocks,
        samplers,
        vertex_uniform_size: sizes[0],
        fragment_uniform_size: sizes[1],
        outputs,
        vs: v.clone(),
        fs: f.clone(),
        vs_body,
        fs_body,
        varyings,
        attr_globals,
        frag_outputs,
        uses_frag_depth,
    })
}

impl Program {
    /// Looks up a uniform location: returns (uniform index, array element).
    pub fn uniform_location(&self, name: &str) -> Option<(usize, u32)> {
        if let Some(i) = self.uniforms.iter().position(|u| u.name == name) {
            return Some((i, 0));
        }
        // `a` for `a[0]`, `a[3]` for element 3.
        let (base, elem) = match name.strip_suffix(']').and_then(|n| n.rsplit_once('[')) {
            Some((b, e)) => (b, e.parse::<u32>().ok()?),
            None => (name, 0),
        };
        let key = format!("{base}[0]");
        let i = self
            .uniforms
            .iter()
            .position(|u| u.name == key && u.is_array)?;
        (elem < self.uniforms[i].size).then_some((i, elem))
    }

    /// Inter-stage location of the point coordinate of point sprites.
    fn point_coord_location(&self) -> u32 {
        self.varyings.iter().map(|(_, _, s)| s.len() as u32).sum()
    }

    /// WGSL of the vertex stage with an entry point for `inputs` (one per
    /// attribute location `0..inputs.len()`). With `points`, each point is
    /// an instance drawn as 6 vertices of a `gl_PointSize` square.
    pub fn vertex_module(&self, inputs: &[AttrInput], points: bool) -> String {
        let m = &self.vs;
        let mut s = self.vs_body.clone();
        s.push_str("struct VOut {\n    @builtin(position) pos: vec4<f32>,\n");
        if points {
            let _ = writeln!(
                s,
                "    @location({}) pc: vec2<f32>,",
                self.point_coord_location()
            );
        }
        for (_, _, slots) in &self.varyings {
            for sl in slots {
                let interp = if sl.flat { " @interpolate(flat)" } else { "" };
                let _ = writeln!(
                    s,
                    "    @location({}){interp} l{}: {},",
                    sl.location,
                    sl.location,
                    sl.ty.wgsl(&m.structs)
                );
            }
        }
        s.push_str("}\n@vertex\nfn vs_main(");
        let mut params = Vec::new();
        for (g, loc) in &self.attr_globals {
            let ty = &m.globals[*g].ty;
            let n = match ty {
                Ty::Mat(c, _) => *c as u32,
                _ => 1,
            };
            for k in *loc..*loc + n {
                let inp = inputs.get(k as usize).copied().unwrap_or(AttrInput::Float);
                let t = match inp {
                    AttrInput::Float | AttrInput::FloatPadW => "vec4<f32>",
                    AttrInput::Sint => "vec4<i32>",
                    AttrInput::Uint => "vec4<u32>",
                };
                params.push(format!("@location({k}) in{k}: {t}"));
            }
        }
        params.push("@builtin(vertex_index) vid: u32".into());
        params.push("@builtin(instance_index) iid: u32".into());
        let _ = writeln!(s, "{}) -> VOut {{", params.join(", "));
        for (g, loc) in &self.attr_globals {
            let ty = &m.globals[*g].ty;
            let read = |k: u32| -> String {
                let inp = inputs.get(k as usize).copied().unwrap_or(AttrInput::Float);
                match inp {
                    AttrInput::FloatPadW => format!("vec4<f32>(in{k}.xyz, 1.0f)"),
                    _ => format!("in{k}"),
                }
            };
            let conv = |v: String, k: u32, want: Scalar, n: u8| -> String {
                let inp = inputs.get(k as usize).copied().unwrap_or(AttrInput::Float);
                let have = match inp {
                    AttrInput::Float | AttrInput::FloatPadW => Scalar::Float,
                    AttrInput::Sint => Scalar::Int,
                    AttrInput::Uint => Scalar::Uint,
                };
                let v = if have == want {
                    v
                } else {
                    format!("vec4<{}>({v})", want.wgsl())
                };
                match n {
                    1 => format!("{v}.x"),
                    2 => format!("{v}.xy"),
                    3 => format!("{v}.xyz"),
                    _ => v,
                }
            };
            let value = match ty {
                Ty::Mat(c, r) => {
                    let cols: Vec<String> = (0..*c as u32)
                        .map(|i| conv(read(loc + i), loc + i, Scalar::Float, *r))
                        .collect();
                    format!("mat{c}x{r}<f32>({})", cols.join(", "))
                }
                t => conv(
                    read(*loc),
                    *loc,
                    t.scalar().unwrap_or(Scalar::Float),
                    t.comps(),
                ),
            };
            let _ = writeln!(s, "    a{g} = {value};");
        }
        for (g, gl) in m.globals.iter().enumerate() {
            if !m.used_globals.contains(&g) {
                continue;
            }
            match gl.kind {
                GKind::Builtin(BuiltinVar::VertexId) => s.push_str(if points {
                    "    bi_VertexID = i32(iid);\n"
                } else {
                    "    bi_VertexID = i32(vid);\n"
                }),
                GKind::Builtin(BuiltinVar::InstanceId) => {
                    s.push_str("    bi_InstanceID = i32(iid);\n")
                }
                _ => {}
            }
        }
        let main = &m.funcs[m.main].mangled;
        let pos_used = m.globals.iter().enumerate().any(|(g, x)| {
            x.kind == GKind::Builtin(BuiltinVar::Position) && m.used_globals.contains(&g)
        });
        let _ = writeln!(s, "    init_globals();\n    {main}();\n    var o: VOut;");
        if pos_used {
            // GL clip space → WebGPU: viewport correction written by the
            // service (`_vp`, which also flips Y: framebuffer rows are
            // stored bottom-up like GL's), depth [-1, 1] → [0, 1].
            s.push_str("    var p = bi_Position;\n");
        } else {
            s.push_str("    var p = vec4<f32>(0.0f, 0.0f, 0.0f, 1.0f);\n");
        }
        if points {
            // The corner of the point's square for this vertex.
            let size_used = m.globals.iter().enumerate().any(|(g, x)| {
                x.kind == GKind::Builtin(BuiltinVar::PointSize) && m.used_globals.contains(&g)
            });
            let size = if size_used {
                "clamp(bi_PointSize, 1.0f, 1024.0f)"
            } else {
                "1.0f"
            };
            s.push_str("    let corners = array<vec2<f32>, 6>(vec2<f32>(-1.0f, -1.0f), vec2<f32>(1.0f, -1.0f), vec2<f32>(-1.0f, 1.0f), vec2<f32>(-1.0f, 1.0f), vec2<f32>(1.0f, -1.0f), vec2<f32>(1.0f, 1.0f));\n");
            s.push_str("    let corner = corners[vid % 6u];\n");
            let _ = writeln!(s, "    let half = {size} * U._ps.xy;");
            s.push_str("    p = vec4<f32>(p.xy + corner * half * p.w, p.zw);\n");
            s.push_str("    o.pc = vec2<f32>(corner.x * 0.5f + 0.5f, 0.5f - corner.y * 0.5f);\n");
        }
        // GL clip space -> WebGPU: viewport correction written by the
        // service (`_vp`, which also flips Y: framebuffer rows are stored
        // bottom-up like GL's), depth [-1, 1] -> [0, 1].
        s.push_str("    o.pos = vec4<f32>(p.x * U._vp.x + p.w * U._vp.z, p.y * U._vp.y + p.w * U._vp.w, (p.z + p.w) * 0.5f, p.w);\n");
        for (vg, _, slots) in &self.varyings {
            for sl in slots {
                let _ = writeln!(s, "    o.l{} = v{vg}{};", sl.location, sl.path);
            }
        }
        s.push_str("    return o;\n}\n");
        s
    }

    /// WGSL of the fragment stage with an entry point writing `targets`
    /// (one per color attachment, `None` for unused draw buffers); `points`
    /// reads the point coordinate of point sprites.
    pub fn fragment_module(&self, targets: &[Option<TargetKind>], points: bool) -> String {
        let m = &self.fs;
        let mut s = self.fs_body.clone();
        let mut fields = Vec::new();
        for (i, t) in targets.iter().enumerate() {
            if let Some(t) = t {
                let ty = match t {
                    TargetKind::Float => "vec4<f32>",
                    TargetKind::Sint => "vec4<i32>",
                    TargetKind::Uint => "vec4<u32>",
                };
                fields.push(format!("    @location({i}) c{i}: {ty},"));
            }
        }
        if self.uses_frag_depth {
            fields.push("    @builtin(frag_depth) depth: f32,".into());
        }
        let has_out = !fields.is_empty();
        if has_out {
            let _ = writeln!(s, "struct FOut {{\n{}\n}}", fields.join("\n"));
        }
        s.push_str("@fragment\nfn fs_main(@builtin(position) fc: vec4<f32>, @builtin(front_facing) ff: bool");
        for (_, _, slots) in &self.varyings {
            for sl in slots {
                let interp = if sl.flat { " @interpolate(flat)" } else { "" };
                let _ = write!(
                    s,
                    ", @location({}){interp} l{}: {}",
                    sl.location,
                    sl.location,
                    sl.ty.wgsl(&m.structs)
                );
            }
        }
        if points {
            let _ = write!(
                s,
                ", @location({}) pc: vec2<f32>",
                self.point_coord_location()
            );
        }
        let _ = writeln!(s, "){} {{", if has_out { " -> FOut" } else { "" });
        for (g, gl) in m.globals.iter().enumerate() {
            if !m.used_globals.contains(&g) {
                continue;
            }
            match gl.kind {
                GKind::Builtin(BuiltinVar::FragCoord) => s.push_str("    bi_FragCoord = fc;\n"),
                GKind::Builtin(BuiltinVar::FrontFacing) => s.push_str("    bi_FrontFacing = ff;\n"),
                GKind::Builtin(BuiltinVar::PointCoord) => s.push_str(if points {
                    "    bi_PointCoord = pc;\n"
                } else {
                    "    bi_PointCoord = vec2<f32>(0.5f, 0.5f);\n"
                }),
                GKind::Builtin(BuiltinVar::FragDepth) => s.push_str("    bi_FragDepth = fc.z;\n"),
                _ => {}
            }
        }
        for (_, fg, slots) in &self.varyings {
            for sl in slots {
                let _ = writeln!(s, "    v{fg}{} = l{};", sl.path, sl.location);
            }
        }
        let main = &m.funcs[m.main].mangled;
        let _ = writeln!(s, "    init_globals();\n    {main}();");
        if has_out {
            s.push_str("    var o: FOut;\n");
            for (i, t) in targets.iter().enumerate() {
                let Some(t) = t else { continue };
                let i = i as u32;
                // Source expression for location i.
                let mut src: Option<(String, Ty)> = None;
                for (o, l) in &self.frag_outputs {
                    match o {
                        FragOut::FragColor => {
                            src = Some(("bi_FragColor".into(), Ty::Vec(Scalar::Float, 4)))
                        }
                        FragOut::FragData if i < check::MAX_DRAW_BUFFERS as u32 => {
                            src = Some((format!("bi_FragData[{i}]"), Ty::Vec(Scalar::Float, 4)))
                        }
                        FragOut::Var(g) => {
                            let gl = &m.globals[*g];
                            match &gl.ty {
                                Ty::Array(e, n) if i >= *l && i < l + n => {
                                    src = Some((format!("o{g}[{}]", i - l), (**e).clone()))
                                }
                                t if *l == i && !matches!(t, Ty::Array(..)) => {
                                    src = Some((format!("o{g}"), t.clone()))
                                }
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
                let want = match t {
                    TargetKind::Float => Scalar::Float,
                    TargetKind::Sint => Scalar::Int,
                    TargetKind::Uint => Scalar::Uint,
                };
                let value = match src {
                    None => format!("vec4<{}>()", want.wgsl()),
                    Some((e, ty)) => {
                        let have = ty.scalar().unwrap_or(Scalar::Float);
                        let n = ty.comps();
                        let v4 = match n {
                            1 => format!("vec4<{h}>({e}, {h}(0), {h}(0), {h}(1))", h = have.wgsl()),
                            2 => format!("vec4<{h}>({e}, {h}(0), {h}(1))", h = have.wgsl()),
                            3 => format!("vec4<{h}>({e}, {h}(1))", h = have.wgsl()),
                            _ => e,
                        };
                        if have == want {
                            v4
                        } else {
                            format!("vec4<{}>({v4})", want.wgsl())
                        }
                    }
                };
                let _ = writeln!(s, "    o.c{i} = {value};");
            }
            if self.uses_frag_depth {
                s.push_str("    o.depth = clamp(bi_FragDepth, 0.0f, 1.0f);\n");
            }
            s.push_str("    return o;\n");
        }
        s.push_str("}\n");
        s
    }
}

#[cfg(test)]
mod tests;
