//! Semantic analysis: name resolution, typing, overload resolution,
//! constant folding. Produces [`Module`].

use std::collections::{BTreeSet, HashMap, HashSet};

use super::Diag;
use super::ir::*;
use super::parse::*;
use super::pp::parse_int;
use super::types::*;

/// Implementation limits reported through `gl_Max*`.
pub(crate) const MAX_DRAW_BUFFERS: i64 = 4;

#[derive(Clone, Copy, Debug)]
enum Sym {
    Var(VarRef),
    Struct(usize),
}

pub(crate) struct Checker<'a> {
    diag: &'a mut Diag,
    stage: Stage,
    version: u32,
    extensions: &'a HashSet<String>,
    structs: Vec<StructDef>,
    globals: Vec<Global>,
    funcs: Vec<Func>,
    func_names: HashMap<String, Vec<usize>>,
    scopes: Vec<HashMap<String, Sym>>,
    builtins: HashMap<&'static str, usize>,
    /// Function being checked.
    cur: Option<usize>,
    loops: u32,
    switches: u32,
    struct_names: HashSet<String>,
    blocks: Vec<BlockInfo>,
}

type R<T> = Result<T, ()>;

const BUILTIN_FNS: &[&str] = &[
    "radians",
    "degrees",
    "sin",
    "cos",
    "tan",
    "asin",
    "acos",
    "atan",
    "sinh",
    "cosh",
    "tanh",
    "asinh",
    "acosh",
    "atanh",
    "pow",
    "exp",
    "log",
    "exp2",
    "log2",
    "sqrt",
    "inversesqrt",
    "abs",
    "sign",
    "floor",
    "ceil",
    "fract",
    "trunc",
    "round",
    "roundEven",
    "mod",
    "modf",
    "min",
    "max",
    "clamp",
    "mix",
    "step",
    "smoothstep",
    "isnan",
    "isinf",
    "floatBitsToInt",
    "floatBitsToUint",
    "intBitsToFloat",
    "uintBitsToFloat",
    "packSnorm2x16",
    "unpackSnorm2x16",
    "packUnorm2x16",
    "unpackUnorm2x16",
    "packHalf2x16",
    "unpackHalf2x16",
    "length",
    "distance",
    "dot",
    "cross",
    "normalize",
    "faceforward",
    "reflect",
    "refract",
    "matrixCompMult",
    "outerProduct",
    "transpose",
    "determinant",
    "inverse",
    "lessThan",
    "lessThanEqual",
    "greaterThan",
    "greaterThanEqual",
    "equal",
    "notEqual",
    "any",
    "all",
    "not",
    "dFdx",
    "dFdy",
    "fwidth",
    "texture2D",
    "texture2DProj",
    "texture2DLod",
    "texture2DProjLod",
    "texture2DLodEXT",
    "texture2DProjLodEXT",
    "texture2DGradEXT",
    "texture2DProjGradEXT",
    "textureCube",
    "textureCubeLod",
    "textureCubeLodEXT",
    "textureCubeGradEXT",
    "texture",
    "textureProj",
    "textureLod",
    "textureOffset",
    "textureLodOffset",
    "textureProjLod",
    "texelFetch",
    "texelFetchOffset",
    "textureGrad",
    "textureGradOffset",
    "textureSize",
];

fn static_name(name: &str) -> Option<&'static str> {
    BUILTIN_FNS.iter().copied().find(|n| *n == name)
}

impl<'a> Checker<'a> {
    pub(crate) fn new(
        stage: Stage,
        version: u32,
        extensions: &'a HashSet<String>,
        diag: &'a mut Diag,
    ) -> Self {
        Checker {
            diag,
            stage,
            version,
            extensions,
            structs: Vec::new(),
            globals: Vec::new(),
            funcs: Vec::new(),
            func_names: HashMap::new(),
            scopes: vec![HashMap::new()],
            builtins: HashMap::new(),
            cur: None,
            loops: 0,
            switches: 0,
            struct_names: HashSet::new(),
            blocks: Vec::new(),
        }
    }

    fn error(&mut self, line: u32, msg: &str) {
        self.diag.error(line, msg);
    }

    fn es3(&self) -> bool {
        self.version >= 300
    }

    pub(crate) fn run(mut self, unit: &[External]) -> Option<Module> {
        for ext in unit {
            match ext {
                External::Var(d) => {
                    let _ = self.global_decl(d);
                }
                External::Func(f) => {
                    let _ = self.function(f);
                }
                External::Block(b) => {
                    let _ = self.block(b);
                }
            }
        }
        let main = self.func_names.get("main").and_then(|v| {
            v.iter()
                .copied()
                .find(|&f| self.funcs[f].params.is_empty() && self.funcs[f].body.is_some())
        });
        let Some(main) = main else {
            self.error(0, "Missing main()");
            return None;
        };
        if self.funcs[main].ret != Ty::Void {
            self.error(self.funcs[main].line, "main() must return void");
        }
        let mut reachable = BTreeSet::new();
        let mut stack = vec![main];
        while let Some(f) = stack.pop() {
            if reachable.insert(f) {
                stack.extend(self.funcs[f].calls.iter().copied());
            }
        }
        for &f in &reachable {
            if self.funcs[f].body.is_none() {
                let msg = format!(
                    "'{}' : function declared but never defined",
                    self.funcs[f].name
                );
                self.diag.error(self.funcs[f].line, &msg);
            }
        }
        if !self.diag.ok() {
            return None;
        }
        let mut used = BTreeSet::new();
        for &f in &reachable {
            used.extend(self.funcs[f].globals.iter().copied());
        }
        // Globals referenced from initializers of used globals.
        let mut work: Vec<usize> = used.iter().copied().collect();
        while let Some(g) = work.pop() {
            if let Some(init) = &self.globals[g].init {
                let mut refs = BTreeSet::new();
                collect_globals(init, &mut refs);
                for r in refs {
                    if used.insert(r) {
                        work.push(r);
                    }
                }
            }
        }
        Some(Module {
            stage: self.stage,
            version: self.version,
            structs: self.structs,
            globals: self.globals,
            funcs: self.funcs,
            main,
            reachable,
            used_globals: used,
            blocks: self.blocks,
        })
    }

    // ---- scopes ----

    fn declare(&mut self, name: &str, sym: Sym, line: u32) {
        if name.starts_with("gl_") {
            self.error(line, &format!("'{name}' : reserved built-in name"));
            return;
        }
        if name.starts_with("webgl_") || name.starts_with("_webgl_") {
            self.error(line, &format!("'{name}' : reserved name"));
            return;
        }
        if name.contains("__") {
            self.error(
                line,
                &format!(
                    "'{name}' : identifiers containing two consecutive underscores are reserved"
                ),
            );
            return;
        }
        if self.scopes.last().expect("scope").contains_key(name) {
            self.error(line, &format!("'{name}' : redefinition"));
            return;
        }
        if self.scopes.len() == 1 && self.func_names.contains_key(name) {
            self.error(
                line,
                &format!("'{name}' : redefinition (a function has this name)"),
            );
            return;
        }
        self.scopes
            .last_mut()
            .expect("scope")
            .insert(name.to_string(), sym);
    }

    fn lookup(&mut self, name: &str) -> Option<Sym> {
        for s in self.scopes.iter().rev() {
            if let Some(v) = s.get(name) {
                return Some(*v);
            }
        }
        self.builtin_var(name).map(|g| Sym::Var(VarRef::Global(g)))
    }

    fn builtin_var(&mut self, name: &str) -> Option<usize> {
        if !name.starts_with("gl_") {
            return None;
        }
        let key: &'static str;
        let (kind, ty, value) = match (self.stage, name) {
            (Stage::Vertex, "gl_Position") => {
                key = "gl_Position";
                (
                    GKind::Builtin(BuiltinVar::Position),
                    Ty::Vec(Scalar::Float, 4),
                    None,
                )
            }
            (Stage::Vertex, "gl_PointSize") => {
                key = "gl_PointSize";
                (GKind::Builtin(BuiltinVar::PointSize), Ty::FLOAT, None)
            }
            (Stage::Vertex, "gl_VertexID") if self.es3() => {
                key = "gl_VertexID";
                (GKind::Builtin(BuiltinVar::VertexId), Ty::INT, None)
            }
            (Stage::Vertex, "gl_InstanceID") if self.es3() => {
                key = "gl_InstanceID";
                (GKind::Builtin(BuiltinVar::InstanceId), Ty::INT, None)
            }
            (Stage::Fragment, "gl_FragCoord") => {
                key = "gl_FragCoord";
                (
                    GKind::Builtin(BuiltinVar::FragCoord),
                    Ty::Vec(Scalar::Float, 4),
                    None,
                )
            }
            (Stage::Fragment, "gl_FrontFacing") => {
                key = "gl_FrontFacing";
                (GKind::Builtin(BuiltinVar::FrontFacing), Ty::BOOL, None)
            }
            (Stage::Fragment, "gl_PointCoord") => {
                key = "gl_PointCoord";
                (
                    GKind::Builtin(BuiltinVar::PointCoord),
                    Ty::Vec(Scalar::Float, 2),
                    None,
                )
            }
            (Stage::Fragment, "gl_FragColor") if !self.es3() => {
                key = "gl_FragColor";
                (
                    GKind::Builtin(BuiltinVar::FragColor),
                    Ty::Vec(Scalar::Float, 4),
                    None,
                )
            }
            (Stage::Fragment, "gl_FragData") if !self.es3() => {
                key = "gl_FragData";
                (
                    GKind::Builtin(BuiltinVar::FragData),
                    Ty::Array(Box::new(Ty::Vec(Scalar::Float, 4)), MAX_DRAW_BUFFERS as u32),
                    None,
                )
            }
            (Stage::Fragment, "gl_FragDepthEXT") if !self.es3() => {
                key = "gl_FragDepth";
                (GKind::Builtin(BuiltinVar::FragDepth), Ty::FLOAT, None)
            }
            (Stage::Fragment, "gl_FragDepth") if self.es3() => {
                key = "gl_FragDepth";
                (GKind::Builtin(BuiltinVar::FragDepth), Ty::FLOAT, None)
            }
            (_, n) => {
                let v = match n {
                    "gl_MaxVertexAttribs" => 16,
                    "gl_MaxVertexUniformVectors" => 1024,
                    "gl_MaxVaryingVectors" => 15,
                    "gl_MaxVertexOutputVectors" => 16,
                    "gl_MaxFragmentInputVectors" => 15,
                    "gl_MaxVertexTextureImageUnits" => 16,
                    "gl_MaxCombinedTextureImageUnits" => 32,
                    "gl_MaxTextureImageUnits" => 16,
                    "gl_MaxFragmentUniformVectors" => 1024,
                    "gl_MaxDrawBuffers" => MAX_DRAW_BUFFERS,
                    "gl_MinProgramTexelOffset" => -8,
                    "gl_MaxProgramTexelOffset" => 7,
                    _ => return None,
                };
                let names: &[&'static str] = &[
                    "gl_MaxVertexAttribs",
                    "gl_MaxVertexUniformVectors",
                    "gl_MaxVaryingVectors",
                    "gl_MaxVertexOutputVectors",
                    "gl_MaxFragmentInputVectors",
                    "gl_MaxVertexTextureImageUnits",
                    "gl_MaxCombinedTextureImageUnits",
                    "gl_MaxTextureImageUnits",
                    "gl_MaxFragmentUniformVectors",
                    "gl_MaxDrawBuffers",
                    "gl_MinProgramTexelOffset",
                    "gl_MaxProgramTexelOffset",
                ];
                key = names.iter().copied().find(|k| *k == n).expect("listed");
                (GKind::Const, Ty::INT, Some(Const::Int(v)))
            }
        };
        if let Some(&g) = self.builtins.get(key) {
            return Some(g);
        }
        let g = self.globals.len();
        self.globals.push(Global {
            name: key.to_string(),
            kind,
            ty,
            init: None,
            value,
            flat: false,
            location: None,
        });
        self.builtins.insert(key, g);
        Some(g)
    }

    // ---- types ----

    fn resolve_type(&mut self, ts: &TypeSpec) -> R<Ty> {
        let base = match &ts.base {
            BaseType::Named(n) => match self.named_type(n) {
                Some(t) => t,
                None => match self.lookup(n) {
                    Some(Sym::Struct(id)) => Ty::Struct(id),
                    _ => {
                        self.error(ts.line, &format!("'{n}' : unknown type"));
                        return Err(());
                    }
                },
            },
            BaseType::Struct(sd) => Ty::Struct(self.struct_decl(sd)?),
        };
        match &ts.array {
            None => Ok(base),
            Some(size) => {
                let n = self.array_size(size.as_deref(), ts.line)?;
                Ok(Ty::Array(Box::new(base), n))
            }
        }
    }

    fn named_type(&self, n: &str) -> Option<Ty> {
        use Scalar::*;
        let es3 = self.es3();
        let s = |dim, kind, shadow| Some(Ty::Sampler(SamplerTy { dim, kind, shadow }));
        match n {
            "void" => Some(Ty::Void),
            "bool" => Some(Ty::BOOL),
            "int" => Some(Ty::INT),
            "uint" if es3 => Some(Ty::UINT),
            "float" => Some(Ty::FLOAT),
            "vec2" | "vec3" | "vec4" => Some(Ty::Vec(Float, n.as_bytes()[3] - b'0')),
            "bvec2" | "bvec3" | "bvec4" => Some(Ty::Vec(Bool, n.as_bytes()[4] - b'0')),
            "ivec2" | "ivec3" | "ivec4" => Some(Ty::Vec(Int, n.as_bytes()[4] - b'0')),
            "uvec2" | "uvec3" | "uvec4" if es3 => Some(Ty::Vec(Uint, n.as_bytes()[4] - b'0')),
            "mat2" => Some(Ty::Mat(2, 2)),
            "mat3" => Some(Ty::Mat(3, 3)),
            "mat4" => Some(Ty::Mat(4, 4)),
            _ if es3 && n.len() == 6 && n.starts_with("mat") && n.as_bytes()[4] == b'x' => {
                let c = n.as_bytes()[3] - b'0';
                let r = n.as_bytes()[5] - b'0';
                ((2..=4).contains(&c) && (2..=4).contains(&r)).then_some(Ty::Mat(c, r))
            }
            "sampler2D" => s(SamplerDim::D2, Float, false),
            "samplerCube" => s(SamplerDim::Cube, Float, false),
            "sampler3D" if es3 => s(SamplerDim::D3, Float, false),
            "sampler2DArray" if es3 => s(SamplerDim::D2Array, Float, false),
            "sampler2DShadow" if es3 => s(SamplerDim::D2, Float, true),
            "samplerCubeShadow" if es3 => s(SamplerDim::Cube, Float, true),
            "sampler2DArrayShadow" if es3 => s(SamplerDim::D2Array, Float, true),
            "isampler2D" if es3 => s(SamplerDim::D2, Int, false),
            "isampler3D" if es3 => s(SamplerDim::D3, Int, false),
            "isamplerCube" if es3 => s(SamplerDim::Cube, Int, false),
            "isampler2DArray" if es3 => s(SamplerDim::D2Array, Int, false),
            "usampler2D" if es3 => s(SamplerDim::D2, Uint, false),
            "usampler3D" if es3 => s(SamplerDim::D3, Uint, false),
            "usamplerCube" if es3 => s(SamplerDim::Cube, Uint, false),
            "usampler2DArray" if es3 => s(SamplerDim::D2Array, Uint, false),
            _ => None,
        }
    }

    fn array_size(&mut self, e: Option<&Expr>, line: u32) -> R<u32> {
        let Some(e) = e else {
            self.error(line, "unsized arrays are not supported here");
            return Err(());
        };
        let te = self.expr(e)?;
        match fold(&te, self).and_then(Const::as_i64) {
            Some(n) if (1..=65536).contains(&n) => Ok(n as u32),
            Some(_) => {
                self.error(e.line, "array size must be greater than zero");
                Err(())
            }
            None => {
                self.error(e.line, "array size must be a constant integer expression");
                Err(())
            }
        }
    }

    fn struct_decl(&mut self, sd: &StructDecl) -> R<usize> {
        let mut fields = Vec::new();
        let mut seen = HashSet::new();
        for (ts, names) in &sd.fields {
            let base = self.resolve_type(ts)?;
            if base == Ty::Void {
                self.error(ts.line, "struct fields cannot be void");
                return Err(());
            }
            for (n, arr) in names {
                let ty = self.with_array(base.clone(), arr.as_ref(), ts.line)?;
                if !seen.insert(n.clone()) {
                    self.error(sd.line, &format!("'{n}' : duplicate field name"));
                }
                fields.push(Field {
                    name: n.clone(),
                    ty,
                });
            }
        }
        let source = sd.name.clone().unwrap_or_else(|| "anon".to_string());
        let mut name = source.clone();
        let mut k = 1;
        while self.struct_names.contains(&name) {
            name = format!("{source}_{k}");
            k += 1;
        }
        self.struct_names.insert(name.clone());
        let id = self.structs.len();
        self.structs.push(StructDef {
            name,
            source_name: source,
            fields,
        });
        if let Some(n) = &sd.name {
            self.declare(n, Sym::Struct(id), sd.line);
        }
        Ok(id)
    }

    fn with_array(&mut self, base: Ty, arr: Option<&ArrSize>, line: u32) -> R<Ty> {
        match arr {
            None => Ok(base),
            Some(size) => {
                if matches!(base, Ty::Array(..)) {
                    self.error(line, "arrays of arrays are not supported");
                    return Err(());
                }
                let n = self.array_size(size.as_deref(), line)?;
                Ok(Ty::Array(Box::new(base), n))
            }
        }
    }

    // ---- declarations ----

    fn global_decl(&mut self, d: &VarDecl) -> R<()> {
        let base = self.resolve_type(&d.ty)?;
        let storage = d.quals.storage;
        let es3 = self.es3();
        let kind = match (storage, self.stage) {
            (None, _) => GKind::Private,
            (Some("const"), _) => GKind::Const,
            (Some("uniform"), _) => GKind::Uniform,
            (Some("attribute"), Stage::Vertex) if !es3 => GKind::Attribute,
            (Some("varying"), _) if !es3 => GKind::Varying,
            (Some("in"), Stage::Vertex) if es3 => GKind::Attribute,
            (Some("in"), Stage::Fragment) if es3 => GKind::Varying,
            (Some("out"), Stage::Vertex) if es3 => GKind::Varying,
            (Some("out"), Stage::Fragment) if es3 => GKind::FragOut,
            (Some(q), _) => {
                self.error(
                    d.ty.line,
                    &format!("'{q}' : storage qualifier not allowed here"),
                );
                return Err(());
            }
        };
        if base.has_sampler(&self.structs) && kind != GKind::Uniform {
            self.error(
                d.ty.line,
                "samplers must be uniforms or function parameters",
            );
            return Err(());
        }
        let location = d
            .quals
            .layout
            .iter()
            .find(|(n, _)| n == "location")
            .and_then(|(_, v)| *v)
            .map(|v| v as u32);
        for v in &d.vars {
            let ty = self.with_array(base.clone(), v.array.as_ref(), v.line)?;
            if ty == Ty::Void {
                self.error(v.line, "variables cannot be void");
                continue;
            }
            match kind {
                GKind::Attribute => {
                    let ok = ty.is_float_like()
                        || matches!(ty, Ty::Mat(..))
                        || (es3 && ty.is_int_like());
                    if !ok {
                        self.error(
                            v.line,
                            &format!("'{}' : invalid type for a vertex attribute", v.name),
                        );
                    }
                }
                GKind::Varying | GKind::FragOut => {
                    let elem = match &ty {
                        Ty::Array(e, _) => e.as_ref(),
                        t => t,
                    };
                    let ok = elem.is_float_like()
                        || matches!(elem, Ty::Mat(..))
                        || (es3 && elem.is_int_like());
                    if !ok {
                        self.error(
                            v.line,
                            &format!("'{}' : invalid type for a shader input/output", v.name),
                        );
                    }
                    if es3 && elem.is_int_like() && kind == GKind::Varying && !d.quals.flat {
                        self.error(
                            v.line,
                            &format!("'{}' : integer inputs and outputs must be flat", v.name),
                        );
                    }
                }
                _ => {}
            }
            let mut init = None;
            let mut value = None;
            if let Some(e) = &v.init {
                if matches!(
                    kind,
                    GKind::Uniform | GKind::Attribute | GKind::Varying | GKind::FragOut
                ) {
                    self.error(v.line, "cannot initialize this variable");
                    continue;
                }
                let te = self.expr(e)?;
                if te.ty != ty {
                    let msg = format!(
                        "'=' : cannot convert from '{}' to '{}'",
                        te.ty.glsl(&self.structs),
                        ty.glsl(&self.structs)
                    );
                    self.error(v.line, &msg);
                    continue;
                }
                value = fold(&te, self);
                if kind == GKind::Const && value.is_none() && !is_constant_expr(&te, self) {
                    self.error(
                        v.line,
                        &format!("'{}' : constant initializer required", v.name),
                    );
                }
                init = Some(te);
            } else if kind == GKind::Const {
                self.error(
                    v.line,
                    &format!("'{}' : const variables must be initialized", v.name),
                );
                continue;
            }
            let g = self.globals.len();
            self.globals.push(Global {
                name: v.name.clone(),
                kind,
                ty,
                init,
                value: if kind == GKind::Const { value } else { None },
                flat: d.quals.flat,
                location,
            });
            self.declare(&v.name, Sym::Var(VarRef::Global(g)), v.line);
        }
        Ok(())
    }

    fn block(&mut self, b: &BlockDecl) -> R<()> {
        // Uniform blocks are lowered to plain uniforms: the members (or
        // `instance.member`) become uniforms of the default block.
        if !self.es3() {
            self.error(b.line, "interface blocks need GLSL ES 3.00");
            return Err(());
        }
        let mut fields = Vec::new();
        for (ts, names) in &b.fields {
            let base = self.resolve_type(ts)?;
            for (n, arr) in names {
                let ty = self.with_array(base.clone(), arr.as_ref(), ts.line)?;
                fields.push(Field {
                    name: n.clone(),
                    ty,
                });
            }
        }
        if self.blocks.iter().any(|x| x.name == b.name) {
            self.error(b.line, &format!("'{}' : duplicate uniform block", b.name));
            return Err(());
        }
        let first = self.globals.len();
        match &b.instance {
            None => {
                for f in fields {
                    let g = self.globals.len();
                    self.globals.push(Global {
                        name: f.name.clone(),
                        kind: GKind::Uniform,
                        ty: f.ty,
                        init: None,
                        value: None,
                        flat: false,
                        location: None,
                    });
                    self.declare(&f.name, Sym::Var(VarRef::Global(g)), b.line);
                }
            }
            Some((inst, arr)) => {
                if arr.is_some() {
                    self.error(b.line, "arrays of uniform blocks are not supported");
                    return Err(());
                }
                let id = self.structs.len();
                let name = format!("B_{}", b.name);
                self.struct_names.insert(name.clone());
                self.structs.push(StructDef {
                    name,
                    source_name: b.name.clone(),
                    fields,
                });
                let g = self.globals.len();
                self.globals.push(Global {
                    name: inst.clone(),
                    kind: GKind::Uniform,
                    ty: Ty::Struct(id),
                    init: None,
                    value: None,
                    flat: false,
                    location: None,
                });
                self.declare(inst, Sym::Var(VarRef::Global(g)), b.line);
            }
        }
        self.blocks.push(BlockInfo {
            name: b.name.clone(),
            globals: (first..self.globals.len()).collect(),
            instance: b.instance.is_some(),
        });
        Ok(())
    }

    fn function(&mut self, f: &FuncDecl) -> R<()> {
        let ret = self.resolve_type(&f.ret)?;
        if ret.has_sampler(&self.structs) {
            self.error(f.line, "functions cannot return samplers");
            return Err(());
        }
        let mut ptys = Vec::new();
        for p in &f.params {
            let base = self.resolve_type(&p.ty)?;
            let ty = self.with_array(base, p.array.as_ref(), p.ty.line)?;
            if ty == Ty::Void {
                self.error(f.line, "parameters cannot be void");
                return Err(());
            }
            if ty.is_sampler() && p.qual != "in" {
                self.error(f.line, "samplers can only be 'in' parameters");
                return Err(());
            }
            if matches!(&ty, Ty::Array(e, _) if e.is_sampler())
                || (ty.has_sampler(&self.structs) && !ty.is_sampler())
            {
                self.error(
                    f.line,
                    "arrays of samplers and structs with samplers cannot be parameters",
                );
                return Err(());
            }
            ptys.push(ty);
        }
        if f.name.starts_with("gl_") || f.name.contains("__") || f.name.starts_with("webgl_") {
            self.error(f.line, &format!("'{}' : reserved name", f.name));
            return Err(());
        }
        if f.name == "main" && (!f.params.is_empty() || ret != Ty::Void) {
            self.error(f.line, "main() must be 'void main()'");
            return Err(());
        }
        if let Some(Sym::Var(_) | Sym::Struct(_)) = self.scopes[0].get(&f.name) {
            self.error(f.line, &format!("'{}' : redefinition", f.name));
            return Err(());
        }
        let existing = self
            .func_names
            .get(&f.name)
            .and_then(|v| v.iter().copied().find(|&i| self.funcs[i].param_tys == ptys));
        let id = match existing {
            Some(i) => {
                if self.funcs[i].ret != ret {
                    self.error(f.line, &format!("'{}' : overloaded functions must differ in parameters, not only in return type", f.name));
                    return Err(());
                }
                if self.funcs[i].body.is_some() && f.body.is_some() {
                    self.error(
                        f.line,
                        &format!("'{}' : function already has a body", f.name),
                    );
                    return Err(());
                }
                i
            }
            None => {
                let i = self.funcs.len();
                let n = self.func_names.entry(f.name.clone()).or_default();
                let mangled = format!("f_{}_{}", f.name, n.len());
                n.push(i);
                self.funcs.push(Func {
                    name: f.name.clone(),
                    mangled,
                    params: Vec::new(),
                    param_tys: ptys.clone(),
                    param_quals: f.params.iter().map(|p| p.qual).collect(),
                    ret: ret.clone(),
                    locals: Vec::new(),
                    body: None,
                    globals: BTreeSet::new(),
                    calls: BTreeSet::new(),
                    line: f.line,
                });
                i
            }
        };
        let Some(body) = &f.body else {
            return Ok(());
        };
        self.cur = Some(id);
        self.funcs[id].locals.clear();
        self.funcs[id].params.clear();
        self.scopes.push(HashMap::new());
        for (p, ty) in f.params.iter().zip(ptys) {
            let l = self.funcs[id].locals.len();
            let name = p.name.clone().unwrap_or_else(|| format!("unnamed{l}"));
            self.funcs[id].locals.push(Local {
                ty,
                param: Some(p.qual),
                value: None,
                is_const: p.is_const,
            });
            self.funcs[id].params.push(l);
            if p.name.is_some() {
                self.declare(&name, Sym::Var(VarRef::Local(l)), f.line);
            }
        }
        let mut stmts = Vec::new();
        for s in body {
            if let Ok(t) = self.stmt(s) {
                stmts.push(t);
            }
        }
        self.scopes.pop();
        self.funcs[id].body = Some(stmts);
        self.cur = None;
        Ok(())
    }

    fn cur_fn(&mut self) -> &mut Func {
        let c = self.cur.expect("inside a function");
        &mut self.funcs[c]
    }

    fn local_ty(&self, l: usize) -> &Ty {
        &self.funcs[self.cur.expect("function")].locals[l].ty
    }

    // ---- statements ----

    fn scoped(&mut self, s: &Stmt) -> R<TStmt> {
        self.scopes.push(HashMap::new());
        let r = self.stmt(s);
        self.scopes.pop();
        r
    }

    fn stmt(&mut self, s: &Stmt) -> R<TStmt> {
        let kind = match &s.kind {
            StmtKind::Empty => SK::Block(Vec::new()),
            StmtKind::Decl(d) => self.local_decl(d)?,
            StmtKind::Expr(e) => SK::Expr(self.expr(e)?),
            StmtKind::Block(b) => {
                self.scopes.push(HashMap::new());
                let mut out = Vec::new();
                let mut ok = true;
                for s in b {
                    match self.stmt(s) {
                        Ok(t) => out.push(t),
                        Err(()) => ok = false,
                    }
                }
                self.scopes.pop();
                if !ok {
                    return Err(());
                }
                SK::Block(out)
            }
            StmtKind::If(c, t, e) => {
                let c = self.cond(c)?;
                let t = self.scoped(t)?;
                let e = match e {
                    Some(e) => Some(Box::new(self.scoped(e)?)),
                    None => None,
                };
                SK::If(c, Box::new(t), e)
            }
            StmtKind::For {
                init,
                cond,
                update,
                body,
            } => {
                self.scopes.push(HashMap::new());
                let r = (|| {
                    let init = self.stmt(init)?;
                    let cond = match cond {
                        Some(c) => Some(self.cond(c)?),
                        None => None,
                    };
                    let update = match update {
                        Some(u) => Some(self.expr(u)?),
                        None => None,
                    };
                    self.loops += 1;
                    let body = self.scoped(body);
                    self.loops -= 1;
                    Ok(SK::For {
                        init: Box::new(init),
                        cond,
                        update,
                        body: Box::new(body?),
                    })
                })();
                self.scopes.pop();
                r?
            }
            StmtKind::While(c, b) => {
                let c = self.cond(c)?;
                self.loops += 1;
                let b = self.scoped(b);
                self.loops -= 1;
                SK::While(c, Box::new(b?))
            }
            StmtKind::DoWhile(b, c) => {
                self.loops += 1;
                let b = self.scoped(b);
                self.loops -= 1;
                let c = self.cond(c)?;
                SK::DoWhile(Box::new(b?), c)
            }
            StmtKind::Switch(sel, body) => {
                if !self.es3() {
                    self.error(s.line, "switch needs GLSL ES 3.00");
                    return Err(());
                }
                let sel = self.expr(sel)?;
                if !matches!(sel.ty, Ty::Scalar(Scalar::Int | Scalar::Uint)) {
                    self.error(s.line, "switch selector must be an integer scalar");
                    return Err(());
                }
                self.switches += 1;
                self.scopes.push(HashMap::new());
                let r = self.switch_body(&sel, body, s.line);
                self.scopes.pop();
                self.switches -= 1;
                SK::Switch(sel, r?)
            }
            StmtKind::Case(_) | StmtKind::Default => {
                self.error(s.line, "case label outside switch");
                return Err(());
            }
            StmtKind::Break => {
                if self.loops == 0 && self.switches == 0 {
                    self.error(s.line, "'break' : not in a loop or switch");
                    return Err(());
                }
                SK::Break
            }
            StmtKind::Continue => {
                if self.loops == 0 {
                    self.error(s.line, "'continue' : not in a loop");
                    return Err(());
                }
                SK::Continue
            }
            StmtKind::Discard => {
                if self.stage != Stage::Fragment {
                    self.error(s.line, "'discard' : only in fragment shaders");
                    return Err(());
                }
                SK::Discard
            }
            StmtKind::Return(e) => {
                let ret = self.cur_fn().ret.clone();
                match e {
                    None if ret == Ty::Void => SK::Return(None),
                    None => {
                        self.error(s.line, "'return' : function must return a value");
                        return Err(());
                    }
                    Some(e) => {
                        let t = self.expr(e)?;
                        if t.ty != ret {
                            self.error(s.line, "'return' : function return is not matching type");
                            return Err(());
                        }
                        SK::Return(Some(t))
                    }
                }
            }
        };
        Ok(TStmt { kind })
    }

    fn switch_body(
        &mut self,
        sel: &TExpr,
        body: &[Stmt],
        line: u32,
    ) -> R<Vec<(Vec<TExpr>, bool, Vec<TStmt>)>> {
        let mut groups: Vec<(Vec<TExpr>, bool, Vec<TStmt>)> = Vec::new();
        let mut open_labels = false;
        let mut seen = HashSet::new();
        for s in body {
            match &s.kind {
                StmtKind::Case(e) => {
                    let t = self.expr(e)?;
                    if t.ty != sel.ty {
                        self.error(s.line, "case label type must match the selector");
                        return Err(());
                    }
                    match fold(&t, self).and_then(Const::as_i64) {
                        Some(v) => {
                            if !seen.insert(v) {
                                self.error(s.line, "duplicate case label");
                            }
                        }
                        None => {
                            self.error(s.line, "case label must be a constant integer expression");
                            return Err(());
                        }
                    }
                    if !open_labels {
                        groups.push((Vec::new(), false, Vec::new()));
                        open_labels = true;
                    }
                    groups.last_mut().expect("group").0.push(t);
                }
                StmtKind::Default => {
                    if !open_labels {
                        groups.push((Vec::new(), false, Vec::new()));
                        open_labels = true;
                    }
                    groups.last_mut().expect("group").1 = true;
                }
                _ => {
                    let Some(g) = groups.last_mut() else {
                        self.error(s.line, "statement before the first case label");
                        return Err(());
                    };
                    let _ = g;
                    open_labels = false;
                    let t = self.stmt(s)?;
                    groups.last_mut().expect("group").2.push(t);
                }
            }
        }
        // WGSL cases do not fall through: every group except the last must
        // end with break/return/discard/continue.
        let n = groups.len();
        for (i, g) in groups.iter_mut().enumerate() {
            let ends = matches!(
                g.2.last().map(|s| &s.kind),
                Some(SK::Break | SK::Return(_) | SK::Discard | SK::Continue)
            );
            if !ends && i + 1 < n && !g.2.is_empty() {
                self.error(line, "fall-through between switch cases is not supported");
                return Err(());
            }
            if !ends && i + 1 < n && g.2.is_empty() {
                // Empty group followed by another: impossible (labels merge).
            }
        }
        Ok(groups)
    }

    fn cond(&mut self, e: &Expr) -> R<TExpr> {
        let t = self.expr(e)?;
        if t.ty != Ty::BOOL {
            self.error(e.line, "boolean expression expected");
            return Err(());
        }
        Ok(t)
    }

    fn local_decl(&mut self, d: &VarDecl) -> R<SK> {
        let base = self.resolve_type(&d.ty)?;
        let is_const = match d.quals.storage {
            None => false,
            Some("const") => true,
            Some(q) => {
                self.error(
                    d.ty.line,
                    &format!("'{q}' : not allowed on local variables"),
                );
                return Err(());
            }
        };
        if base.has_sampler(&self.structs) {
            self.error(d.ty.line, "local variables cannot be samplers");
            return Err(());
        }
        let mut out = Vec::new();
        for v in &d.vars {
            let ty = self.with_array(base.clone(), v.array.as_ref(), v.line)?;
            if ty == Ty::Void {
                self.error(v.line, "variables cannot be void");
                return Err(());
            }
            let init = match &v.init {
                Some(e) => {
                    let t = self.expr(e)?;
                    if t.ty != ty {
                        let msg = format!(
                            "'=' : cannot convert from '{}' to '{}'",
                            t.ty.glsl(&self.structs),
                            ty.glsl(&self.structs)
                        );
                        self.error(v.line, &msg);
                        return Err(());
                    }
                    Some(t)
                }
                None if is_const => {
                    self.error(v.line, "const variables must be initialized");
                    return Err(());
                }
                None => None,
            };
            let value = if is_const {
                init.as_ref().and_then(|i| fold(i, self))
            } else {
                None
            };
            let f = self.cur_fn();
            let l = f.locals.len();
            f.locals.push(Local {
                ty,
                param: None,
                value,
                is_const,
            });
            // The variable is in scope only after its declarator (GLSL ES §4.2.2).
            self.declare(&v.name, Sym::Var(VarRef::Local(l)), v.line);
            out.push((l, init));
        }
        Ok(SK::Decl(out))
    }

    // ---- expressions ----

    fn var_ty(&self, v: VarRef) -> Ty {
        match v {
            VarRef::Global(g) => self.globals[g].ty.clone(),
            VarRef::Local(l) => self.local_ty(l).clone(),
        }
    }

    pub(crate) fn const_of(&self, v: VarRef) -> Option<Const> {
        match v {
            VarRef::Global(g) => {
                let gl = &self.globals[g];
                if gl.kind == GKind::Const {
                    gl.value
                } else {
                    None
                }
            }
            VarRef::Local(l) => {
                let f = &self.funcs[self.cur?];
                let lo = &f.locals[l];
                if lo.is_const { lo.value } else { None }
            }
        }
    }

    pub(crate) fn is_const_var(&self, v: VarRef) -> bool {
        match v {
            VarRef::Global(g) => self.globals[g].kind == GKind::Const,
            VarRef::Local(l) => self.cur.is_some_and(|c| self.funcs[c].locals[l].is_const),
        }
    }

    fn expr(&mut self, e: &Expr) -> R<TExpr> {
        let line = e.line;
        match &e.kind {
            ExprKind::Int(s) => {
                let unsigned = s.ends_with(['u', 'U']);
                let Some(v) = parse_int(s) else {
                    self.error(line, &format!("'{s}' : invalid integer constant"));
                    return Err(());
                };
                if unsigned {
                    if !self.es3() || v > u32::MAX as u64 {
                        self.error(line, &format!("'{s}' : invalid unsigned constant"));
                        return Err(());
                    }
                    return Ok(TExpr {
                        kind: TK::Lit(Const::Uint(v)),
                        ty: Ty::UINT,
                    });
                }
                if v > u32::MAX as u64 {
                    self.error(line, &format!("'{s}' : integer constant overflow"));
                    return Err(());
                }
                // Hex/octal literals up to 0xFFFFFFFF are bit patterns.
                let v = if v > i32::MAX as u64 {
                    (v as u32) as i32 as i64
                } else {
                    v as i64
                };
                Ok(TExpr {
                    kind: TK::Lit(Const::Int(v)),
                    ty: Ty::INT,
                })
            }
            ExprKind::Float(s) => {
                let t = s.trim_end_matches(['f', 'F']);
                match t.parse::<f64>() {
                    Ok(v) => Ok(TExpr {
                        kind: TK::Lit(Const::Float(v)),
                        ty: Ty::FLOAT,
                    }),
                    Err(_) => {
                        self.error(line, &format!("'{s}' : invalid float constant"));
                        Err(())
                    }
                }
            }
            ExprKind::Bool(b) => Ok(TExpr {
                kind: TK::Lit(Const::Bool(*b)),
                ty: Ty::BOOL,
            }),
            ExprKind::Ident(n) => match self.lookup(n) {
                Some(Sym::Var(v)) => {
                    if let VarRef::Global(g) = v
                        && let Some(c) = self.cur
                    {
                        self.funcs[c].globals.insert(g);
                    }
                    Ok(TExpr {
                        kind: TK::Var(v),
                        ty: self.var_ty(v),
                    })
                }
                Some(Sym::Struct(_)) => {
                    self.error(line, &format!("'{n}' : a type cannot be used as a value"));
                    Err(())
                }
                None => {
                    self.error(line, &format!("'{n}' : undeclared identifier"));
                    Err(())
                }
            },
            ExprKind::Index(b, i) => {
                let b = self.expr(b)?;
                let i = self.expr(i)?;
                if !matches!(i.ty, Ty::Scalar(Scalar::Int | Scalar::Uint)) {
                    self.error(line, "'[]' : index must be an integer");
                    return Err(());
                }
                let (ty, len) = match &b.ty {
                    Ty::Array(e, n) => ((**e).clone(), *n),
                    Ty::Vec(s, n) => (Ty::Scalar(*s), *n as u32),
                    Ty::Mat(c, r) => (Ty::Vec(Scalar::Float, *r), *c as u32),
                    _ => {
                        self.error(line, "'[]' : left of '[' is not an array, matrix or vector");
                        return Err(());
                    }
                };
                if let Some(k) = fold(&i, self).and_then(Const::as_i64)
                    && (k < 0 || k >= len as i64)
                {
                    self.error(line, &format!("'[]' : index {k} out of range"));
                    return Err(());
                }
                let i = if matches!(&b.ty, Ty::Array(e, _) if e.is_sampler()) {
                    match fold(&i, self) {
                        Some(c) => TExpr {
                            kind: TK::Lit(c),
                            ty: i.ty,
                        },
                        None => {
                            self.error(
                                line,
                                "sampler arrays can only be indexed with constant expressions",
                            );
                            return Err(());
                        }
                    }
                } else {
                    i
                };
                Ok(TExpr {
                    kind: TK::Index(Box::new(b), Box::new(i)),
                    ty,
                })
            }
            ExprKind::Field(b, name) => {
                let b = self.expr(b)?;
                match &b.ty {
                    Ty::Struct(id) => {
                        let id = *id;
                        let Some(k) = self.structs[id].fields.iter().position(|f| &f.name == name)
                        else {
                            self.error(line, &format!("'{name}' : no such field"));
                            return Err(());
                        };
                        let ty = self.structs[id].fields[k].ty.clone();
                        Ok(TExpr {
                            kind: TK::Field(Box::new(b), k),
                            ty,
                        })
                    }
                    Ty::Vec(s, n) => {
                        let s = *s;
                        let n = *n;
                        let Some(comps) = swizzle(name, n) else {
                            self.error(
                                line,
                                &format!("'{name}' : vector swizzle selection out of range"),
                            );
                            return Err(());
                        };
                        let ty = Ty::vec(s, comps.len() as u8);
                        Ok(TExpr {
                            kind: TK::Swizzle(Box::new(b), comps),
                            ty,
                        })
                    }
                    Ty::Scalar(s) if self.es3() || true => {
                        // Scalar swizzles (`x.xxx`) are an extension some
                        // drivers accept; GLSL ES forbids them.
                        let _ = s;
                        self.error(
                            line,
                            &format!("'{name}' : field selection requires structure or vector"),
                        );
                        Err(())
                    }
                    _ => {
                        self.error(
                            line,
                            &format!("'{name}' : field selection requires structure or vector"),
                        );
                        Err(())
                    }
                }
            }
            ExprKind::Method(b, name, args) => {
                let b = self.expr(b)?;
                if name == "length"
                    && args.is_empty()
                    && let Ty::Array(_, n) = b.ty
                {
                    return Ok(TExpr {
                        kind: TK::Lit(Const::Int(n as i64)),
                        ty: Ty::INT,
                    });
                }
                self.error(line, &format!("'{name}' : unknown method"));
                Err(())
            }
            ExprKind::Unary(op, x) => {
                let x = self.expr(x)?;
                let ok = match *op {
                    "+" | "-" => x.ty.is_numeric(),
                    "!" => x.ty == Ty::BOOL,
                    "~" => self.es3() && x.ty.is_int_like(),
                    _ => false,
                };
                if !ok {
                    let msg = format!("'{op}' : wrong operand type '{}'", x.ty.glsl(&self.structs));
                    self.error(line, &msg);
                    return Err(());
                }
                if *op == "+" {
                    return Ok(x);
                }
                let ty = x.ty.clone();
                Ok(TExpr {
                    kind: TK::Unary(op, Box::new(x)),
                    ty,
                })
            }
            ExprKind::IncDec { inc, post, e: x } => {
                let x = self.expr(x)?;
                if !x.ty.is_numeric() {
                    self.error(line, "'++/--' : wrong operand type");
                    return Err(());
                }
                if !self.lvalue(&x, line) {
                    return Err(());
                }
                let ty = x.ty.clone();
                Ok(TExpr {
                    kind: TK::IncDec {
                        inc: *inc,
                        post: *post,
                        e: Box::new(x),
                    },
                    ty,
                })
            }
            ExprKind::Binary(op, a, b) => {
                let a = self.expr(a)?;
                let b = self.expr(b)?;
                let Some(ty) = self.binary_ty(op, &a.ty, &b.ty) else {
                    let msg = format!(
                        "'{op}' : wrong operand types - no operation '{op}' exists that takes a left-hand operand of type '{}' and a right operand of type '{}'",
                        a.ty.glsl(&self.structs),
                        b.ty.glsl(&self.structs)
                    );
                    self.error(line, &msg);
                    return Err(());
                };
                Ok(TExpr {
                    kind: TK::Binary(op, Box::new(a), Box::new(b)),
                    ty,
                })
            }
            ExprKind::Assign(op, a, b) => {
                let a = self.expr(a)?;
                let b = self.expr(b)?;
                if !self.lvalue(&a, line) {
                    return Err(());
                }
                let bin = if *op == "=" {
                    None
                } else {
                    Some(&op[..op.len() - 1])
                };
                let bin: Option<&'static str> = bin.map(|s| match s {
                    "+" => "+",
                    "-" => "-",
                    "*" => "*",
                    "/" => "/",
                    "%" => "%",
                    "<<" => "<<",
                    ">>" => ">>",
                    "&" => "&",
                    "|" => "|",
                    _ => "^",
                });
                let ok = match bin {
                    None => a.ty == b.ty,
                    Some(o) => self.binary_ty(o, &a.ty, &b.ty).is_some_and(|t| t == a.ty),
                };
                if !ok || a.ty.has_sampler(&self.structs) {
                    let msg = format!(
                        "'{op}' : cannot convert from '{}' to '{}'",
                        b.ty.glsl(&self.structs),
                        a.ty.glsl(&self.structs)
                    );
                    self.error(line, &msg);
                    return Err(());
                }
                let ty = a.ty.clone();
                Ok(TExpr {
                    kind: TK::Assign(bin, Box::new(a), Box::new(b)),
                    ty,
                })
            }
            ExprKind::Ternary(c, a, b) => {
                let c = self.cond(c)?;
                let a = self.expr(a)?;
                let b = self.expr(b)?;
                if a.ty != b.ty || matches!(a.ty, Ty::Array(..)) || a.ty == Ty::Void && false {
                    self.error(line, "'?:' : wrong operand types");
                    return Err(());
                }
                let ty = a.ty.clone();
                Ok(TExpr {
                    kind: TK::Ternary(Box::new(c), Box::new(a), Box::new(b)),
                    ty,
                })
            }
            ExprKind::Comma(a, b) => {
                let a = self.expr(a)?;
                let b = self.expr(b)?;
                let ty = b.ty.clone();
                Ok(TExpr {
                    kind: TK::Comma(Box::new(a), Box::new(b)),
                    ty,
                })
            }
            ExprKind::Call { name, ctor, args } => {
                let mut targs = Vec::new();
                for a in args {
                    targs.push(self.expr(a)?);
                }
                if let Some(ts) = ctor {
                    return self.constructor(ts, targs, line);
                }
                self.call(name, targs, line)
            }
        }
    }

    fn lvalue(&mut self, e: &TExpr, line: u32) -> bool {
        let ok = match &e.kind {
            TK::Var(VarRef::Global(g)) => {
                let gl = &self.globals[*g];
                match gl.kind {
                    GKind::Private | GKind::FragOut => true,
                    GKind::Varying => self.stage == Stage::Vertex,
                    GKind::Builtin(b) => matches!(
                        b,
                        BuiltinVar::Position
                            | BuiltinVar::PointSize
                            | BuiltinVar::FragColor
                            | BuiltinVar::FragData
                            | BuiltinVar::FragDepth
                    ),
                    _ => false,
                }
            }
            TK::Var(VarRef::Local(l)) => {
                !self.funcs[self.cur.expect("function")].locals[*l].is_const
            }
            TK::Index(b, _) | TK::Field(b, _) => return self.lvalue(b, line),
            TK::Swizzle(b, c) => {
                let mut seen = 0u8;
                for &k in c {
                    if seen & (1 << k) != 0 {
                        self.error(line, "l-value of swizzle cannot have duplicate components");
                        return false;
                    }
                    seen |= 1 << k;
                }
                return self.lvalue(b, line);
            }
            _ => false,
        };
        if !ok {
            self.error(
                line,
                "l-value required (can't modify a const, uniform, input or expression)",
            );
        }
        ok
    }

    pub(crate) fn binary_ty(&self, op: &str, a: &Ty, b: &Ty) -> Option<Ty> {
        let es3 = self.es3();
        match op {
            "+" | "-" | "*" | "/" => {
                if !a.is_numeric() || !b.is_numeric() || a.scalar() != b.scalar() {
                    return None;
                }
                match (a, b) {
                    _ if a == b && !(op == "*" && matches!(a, Ty::Mat(..))) => Some(a.clone()),
                    (Ty::Scalar(_), Ty::Vec(..) | Ty::Mat(..)) => Some(b.clone()),
                    (Ty::Vec(..) | Ty::Mat(..), Ty::Scalar(_)) => Some(a.clone()),
                    (Ty::Mat(c1, r1), Ty::Mat(c2, r2)) if op == "*" => {
                        (c1 == r2).then_some(Ty::Mat(*c2, *r1))
                    }
                    (Ty::Vec(_, n), Ty::Mat(c, r)) if op == "*" => {
                        (n == r).then_some(Ty::Vec(Scalar::Float, *c))
                    }
                    (Ty::Mat(c, r), Ty::Vec(_, n)) if op == "*" => {
                        (n == c).then_some(Ty::Vec(Scalar::Float, *r))
                    }
                    _ => None,
                }
            }
            "%" => {
                if !es3 || !a.is_int_like() || !b.is_int_like() || a.scalar() != b.scalar() {
                    return None;
                }
                match (a, b) {
                    _ if a == b => Some(a.clone()),
                    (Ty::Scalar(_), Ty::Vec(..)) => Some(b.clone()),
                    (Ty::Vec(..), Ty::Scalar(_)) => Some(a.clone()),
                    _ => None,
                }
            }
            "<<" | ">>" => {
                if !es3 || !a.is_int_like() || !b.is_int_like() {
                    return None;
                }
                (b.is_scalar() || b.comps() == a.comps()).then(|| a.clone())
            }
            "&" | "|" | "^" => {
                if !es3 || !a.is_int_like() || !b.is_int_like() || a.scalar() != b.scalar() {
                    return None;
                }
                match (a, b) {
                    _ if a == b => Some(a.clone()),
                    (Ty::Scalar(_), Ty::Vec(..)) => Some(b.clone()),
                    (Ty::Vec(..), Ty::Scalar(_)) => Some(a.clone()),
                    _ => None,
                }
            }
            "<" | ">" | "<=" | ">=" => {
                (a == b && matches!(a, Ty::Scalar(s) if *s != Scalar::Bool)).then_some(Ty::BOOL)
            }
            "==" | "!=" => {
                let ok = a == b
                    && !a.has_sampler(&self.structs)
                    && *a != Ty::Void
                    && (es3 || !a.has_array(&self.structs));
                ok.then_some(Ty::BOOL)
            }
            "&&" | "||" | "^^" => (*a == Ty::BOOL && *b == Ty::BOOL).then_some(Ty::BOOL),
            _ => None,
        }
    }

    fn constructor(&mut self, ts: &TypeSpec, args: Vec<TExpr>, line: u32) -> R<TExpr> {
        let fail = |s: &mut Self, msg: &str| -> R<TExpr> {
            s.error(line, &format!("constructor : {msg}"));
            Err(())
        };
        let base = match &ts.base {
            BaseType::Named(n) => match self.named_type(n) {
                Some(t) => t,
                None => match self.lookup(n) {
                    Some(Sym::Struct(id)) => Ty::Struct(id),
                    _ => return fail(self, "unknown type"),
                },
            },
            BaseType::Struct(_) => {
                return fail(self, "struct declarations are not allowed in constructors");
            }
        };
        if let Some(size) = &ts.array {
            if !self.es3() {
                return fail(self, "array constructors need GLSL ES 3.00");
            }
            let n = match size {
                None => args.len() as u32,
                Some(e) => self.array_size(Some(e), line)?,
            };
            if args.len() as u32 != n || args.iter().any(|a| a.ty != base) {
                return fail(self, "wrong arguments for array constructor");
            }
            return Ok(TExpr {
                kind: TK::Construct(args),
                ty: Ty::Array(Box::new(base), n),
            });
        }
        if args.is_empty() {
            return fail(self, "constructor needs arguments");
        }
        for a in &args {
            if a.ty.has_sampler(&self.structs) || a.ty == Ty::Void {
                return fail(self, "invalid argument type");
            }
        }
        match &base {
            Ty::Struct(id) => {
                let fields: Vec<Ty> = self.structs[*id]
                    .fields
                    .iter()
                    .map(|f| f.ty.clone())
                    .collect();
                if fields.len() != args.len() || fields.iter().zip(&args).any(|(f, a)| *f != a.ty) {
                    return fail(self, "wrong arguments for structure constructor");
                }
            }
            Ty::Scalar(_) => {
                if args.len() != 1
                    || !matches!(args[0].ty, Ty::Scalar(_) | Ty::Vec(..) | Ty::Mat(..))
                {
                    return fail(self, "too many arguments");
                }
            }
            Ty::Vec(_, n) | Ty::Mat(n, _) => {
                let need = base.comps() as usize;
                let _ = n;
                if args
                    .iter()
                    .any(|a| !matches!(a.ty, Ty::Scalar(_) | Ty::Vec(..) | Ty::Mat(..)))
                {
                    return fail(self, "invalid argument type");
                }
                let single = args.len() == 1;
                if matches!(base, Ty::Mat(..))
                    && !single
                    && args.iter().any(|a| matches!(a.ty, Ty::Mat(..)))
                {
                    return fail(self, "a matrix argument must be the only argument");
                }
                if !(single
                    && (args[0].ty.is_scalar()
                        || matches!(args[0].ty, Ty::Mat(..))
                        || args[0].ty.comps() as usize >= need))
                {
                    // Count components; the last argument may be partially used.
                    let mut total = 0usize;
                    for (i, a) in args.iter().enumerate() {
                        if total >= need {
                            return fail(self, "too many arguments");
                        }
                        total += a.ty.comps() as usize;
                        let _ = i;
                    }
                    if total < need {
                        return fail(self, "not enough data provided for construction");
                    }
                    if matches!(base, Ty::Mat(..)) && total != need {
                        return fail(self, "too many arguments");
                    }
                }
            }
            Ty::Array(..) | Ty::Void | Ty::Sampler(_) => {
                return fail(self, "cannot construct this type");
            }
        }
        Ok(TExpr {
            kind: TK::Construct(args),
            ty: base,
        })
    }

    fn call(&mut self, name: &str, args: Vec<TExpr>, line: u32) -> R<TExpr> {
        if let Some(ids) = self.func_names.get(name) {
            let tys: Vec<Ty> = args.iter().map(|a| a.ty.clone()).collect();
            if let Some(f) = ids
                .iter()
                .copied()
                .find(|&f| self.funcs[f].param_tys == tys)
            {
                // out/inout arguments must be l-values.
                let params = self.funcs[f].param_quals.clone();
                for (a, q) in args.iter().zip(&params) {
                    if *q != "in" && !self.lvalue(a, line) {
                        return Err(());
                    }
                }
                if let Some(c) = self.cur {
                    self.funcs[c].calls.insert(f);
                    if c == f {
                        self.error(line, "recursion is not allowed");
                        return Err(());
                    }
                }
                let ret = self.funcs[f].ret.clone();
                return Ok(TExpr {
                    kind: TK::Call(f, args),
                    ty: ret,
                });
            }
            if static_name(name).is_none() {
                self.error(
                    line,
                    &format!("'{name}' : no matching overloaded function found"),
                );
                return Err(());
            }
        }
        let Some(sname) = static_name(name) else {
            self.error(
                line,
                &format!("'{name}' : no matching overloaded function found"),
            );
            return Err(());
        };
        match self.builtin_ty(sname, &args) {
            Ok(ty) => {
                if sname == "modf" && !self.lvalue(&args[1], line) {
                    return Err(());
                }
                Ok(TExpr {
                    kind: TK::Builtin(sname, args),
                    ty,
                })
            }
            Err(msg) => {
                let tys: Vec<String> = args.iter().map(|a| a.ty.glsl(&self.structs)).collect();
                self.error(
                    line,
                    &format!(
                        "'{name}' : no matching overloaded function found ({}){msg}",
                        tys.join(", ")
                    ),
                );
                Err(())
            }
        }
    }

    fn builtin_ty(&self, name: &'static str, args: &[TExpr]) -> Result<Ty, String> {
        use Scalar::*;
        let t: Vec<&Ty> = args.iter().map(|a| &a.ty).collect();
        let n = t.len();
        let es3 = self.es3();
        let frag = self.stage == Stage::Fragment;
        let gf = |x: &Ty| x.is_float_like();
        let none = || Err(String::new());
        let ok = |x: &Ty| Ok(x.clone());
        let fscalar = |x: &Ty| *x == Ty::FLOAT;
        let same_scalar_of = |x: &Ty, s: &Ty| s.is_scalar() && x.scalar() == s.scalar();
        match name {
            "radians" | "degrees" | "sin" | "cos" | "tan" | "asin" | "acos" | "exp" | "log"
            | "exp2" | "log2" | "sqrt" | "inversesqrt" | "floor" | "ceil" | "fract"
            | "normalize" => {
                if n == 1 && gf(t[0]) {
                    ok(t[0])
                } else {
                    none()
                }
            }
            "sinh" | "cosh" | "tanh" | "asinh" | "acosh" | "atanh" | "trunc" | "round"
            | "roundEven" => {
                if es3 && n == 1 && gf(t[0]) {
                    ok(t[0])
                } else {
                    none()
                }
            }
            "dFdx" | "dFdy" | "fwidth" => {
                if frag && n == 1 && gf(t[0]) {
                    ok(t[0])
                } else {
                    Err(" (derivatives are only available in fragment shaders)".into())
                }
            }
            "abs" | "sign" => {
                if n == 1
                    && (gf(t[0])
                        || (es3 && matches!(t[0].scalar(), Some(Int)) && t[0].is_scalar_or_vec()))
                {
                    ok(t[0])
                } else {
                    none()
                }
            }
            "atan" => match n {
                1 if gf(t[0]) => ok(t[0]),
                2 if gf(t[0]) && t[0] == t[1] => ok(t[0]),
                _ => none(),
            },
            "pow" => {
                if n == 2 && gf(t[0]) && t[0] == t[1] {
                    ok(t[0])
                } else {
                    none()
                }
            }
            "mod" => {
                if n == 2 && gf(t[0]) && (t[0] == t[1] || fscalar(t[1])) {
                    ok(t[0])
                } else {
                    none()
                }
            }
            "modf" => {
                if es3 && n == 2 && gf(t[0]) && t[0] == t[1] {
                    ok(t[0])
                } else {
                    none()
                }
            }
            "min" | "max" => {
                let base_ok = gf(t[0]) || (es3 && t[0].is_int_like());
                if n == 2 && base_ok && (t[0] == t[1] || same_scalar_of(t[0], t[1])) {
                    ok(t[0])
                } else {
                    none()
                }
            }
            "clamp" => {
                let base_ok = gf(t.first().copied().unwrap_or(&Ty::Void))
                    || (es3 && t.first().is_some_and(|x| x.is_int_like()));
                if n == 3
                    && base_ok
                    && ((t[1] == t[0] && t[2] == t[0])
                        || (same_scalar_of(t[0], t[1]) && t[1] == t[2]))
                {
                    ok(t[0])
                } else {
                    none()
                }
            }
            "mix" => {
                if n == 3
                    && gf(t[0])
                    && t[0] == t[1]
                    && (t[2] == t[0]
                        || fscalar(t[2])
                        || (es3 && t[2].is_bool_like() && t[2].comps() == t[0].comps()))
                {
                    ok(t[0])
                } else {
                    none()
                }
            }
            "step" => {
                if n == 2 && gf(t[1]) && (t[0] == t[1] || fscalar(t[0])) {
                    ok(t[1])
                } else {
                    none()
                }
            }
            "smoothstep" => {
                if n == 3
                    && gf(t[2])
                    && ((t[0] == t[2] && t[1] == t[2]) || (fscalar(t[0]) && fscalar(t[1])))
                {
                    ok(t[2])
                } else {
                    none()
                }
            }
            "isnan" | "isinf" => {
                if es3 && n == 1 && gf(t[0]) {
                    Ok(Ty::vec(Bool, t[0].comps()))
                } else {
                    none()
                }
            }
            "floatBitsToInt" | "floatBitsToUint" => {
                if es3 && n == 1 && gf(t[0]) {
                    Ok(Ty::vec(
                        if name == "floatBitsToInt" { Int } else { Uint },
                        t[0].comps(),
                    ))
                } else {
                    none()
                }
            }
            "intBitsToFloat" | "uintBitsToFloat" => {
                let want = if name == "intBitsToFloat" { Int } else { Uint };
                if es3 && n == 1 && t[0].is_scalar_or_vec() && t[0].scalar() == Some(want) {
                    Ok(Ty::vec(Float, t[0].comps()))
                } else {
                    none()
                }
            }
            "packSnorm2x16" | "packUnorm2x16" | "packHalf2x16" => {
                if es3 && n == 1 && *t[0] == Ty::Vec(Float, 2) {
                    Ok(Ty::UINT)
                } else {
                    none()
                }
            }
            "unpackSnorm2x16" | "unpackUnorm2x16" | "unpackHalf2x16" => {
                if es3 && n == 1 && *t[0] == Ty::UINT {
                    Ok(Ty::Vec(Float, 2))
                } else {
                    none()
                }
            }
            "length" => {
                if n == 1 && gf(t[0]) {
                    Ok(Ty::FLOAT)
                } else {
                    none()
                }
            }
            "distance" | "dot" => {
                if n == 2 && gf(t[0]) && t[0] == t[1] {
                    Ok(Ty::FLOAT)
                } else {
                    none()
                }
            }
            "cross" => {
                if n == 2 && *t[0] == Ty::Vec(Float, 3) && *t[1] == *t[0] {
                    ok(t[0])
                } else {
                    none()
                }
            }
            "faceforward" => {
                if n == 3 && gf(t[0]) && t[1] == t[0] && t[2] == t[0] {
                    ok(t[0])
                } else {
                    none()
                }
            }
            "reflect" => {
                if n == 2 && gf(t[0]) && t[1] == t[0] {
                    ok(t[0])
                } else {
                    none()
                }
            }
            "refract" => {
                if n == 3 && gf(t[0]) && t[1] == t[0] && fscalar(t[2]) {
                    ok(t[0])
                } else {
                    none()
                }
            }
            "matrixCompMult" => {
                if n == 2 && matches!(t[0], Ty::Mat(..)) && t[0] == t[1] {
                    ok(t[0])
                } else {
                    none()
                }
            }
            "outerProduct" => match (n, t.first(), t.get(1)) {
                (2, Some(Ty::Vec(Float, c)), Some(Ty::Vec(Float, r))) if es3 => Ok(Ty::Mat(*r, *c)),
                _ => none(),
            },
            "transpose" => match t.first() {
                Some(Ty::Mat(c, r)) if es3 && n == 1 => Ok(Ty::Mat(*r, *c)),
                _ => none(),
            },
            "determinant" => match t.first() {
                Some(Ty::Mat(c, r)) if es3 && n == 1 && c == r => Ok(Ty::FLOAT),
                _ => none(),
            },
            "inverse" => match t.first() {
                Some(Ty::Mat(c, r)) if es3 && n == 1 && c == r => ok(t[0]),
                _ => none(),
            },
            "lessThan" | "lessThanEqual" | "greaterThan" | "greaterThanEqual" => {
                if n == 2 && t[0].is_vec() && t[0] == t[1] && !t[0].is_bool_like() {
                    Ok(Ty::Vec(Bool, t[0].comps()))
                } else {
                    none()
                }
            }
            "equal" | "notEqual" => {
                if n == 2 && t[0].is_vec() && t[0] == t[1] {
                    Ok(Ty::Vec(Bool, t[0].comps()))
                } else {
                    none()
                }
            }
            "any" | "all" => {
                if n == 1 && matches!(t[0], Ty::Vec(Bool, _)) {
                    Ok(Ty::BOOL)
                } else {
                    none()
                }
            }
            "not" => {
                if n == 1 && matches!(t[0], Ty::Vec(Bool, _)) {
                    ok(t[0])
                } else {
                    none()
                }
            }
            _ => self.texture_ty(name, &t),
        }
    }

    fn texture_ty(&self, name: &str, t: &[&Ty]) -> Result<Ty, String> {
        use Scalar::*;
        let n = t.len();
        let none = || Err(String::new());
        let Some(Ty::Sampler(s)) = t.first() else {
            return none();
        };
        let s = *s;
        let frag = self.stage == Stage::Fragment;
        let fv = |x: &Ty, k: u8| *x == Ty::vec(Float, k);
        let iv = |x: &Ty, k: u8| *x == Ty::vec(Int, k);
        let f = |x: &Ty| *x == Ty::FLOAT;
        let s2d = s.dim == SamplerDim::D2 && s.kind == Float && !s.shadow;
        let cube = s.dim == SamplerDim::Cube && s.kind == Float && !s.shadow;
        let vec4 = Ty::Vec(Float, 4);
        let gvec4 = Ty::Vec(s.kind, 4);
        let shadow_or = |r: Ty| if s.shadow { Ty::FLOAT } else { r };
        // Coordinate size for `texture` (with the shadow reference).
        let p = s.coord_dims() + s.shadow as u8;
        let lod_ext = self.extensions.contains("GL_EXT_shader_texture_lod");
        match name {
            "texture2D" => {
                if s2d && ((n == 2 && fv(t[1], 2)) || (n == 3 && frag && fv(t[1], 2) && f(t[2]))) {
                    Ok(vec4)
                } else {
                    none()
                }
            }
            "texture2DProj" => {
                if s2d && (n == 2 || (n == 3 && frag && f(t[2]))) && (fv(t[1], 3) || fv(t[1], 4)) {
                    Ok(vec4)
                } else {
                    none()
                }
            }
            "texture2DLod" | "texture2DLodEXT" => {
                let allowed = if name == "texture2DLod" {
                    !frag
                } else {
                    frag && lod_ext || frag
                };
                if allowed && s2d && n == 3 && fv(t[1], 2) && f(t[2]) {
                    Ok(vec4)
                } else {
                    none()
                }
            }
            "texture2DProjLod" | "texture2DProjLodEXT" => {
                if s2d && n == 3 && (fv(t[1], 3) || fv(t[1], 4)) && f(t[2]) {
                    Ok(vec4)
                } else {
                    none()
                }
            }
            "texture2DGradEXT" => {
                if s2d && n == 4 && fv(t[1], 2) && fv(t[2], 2) && fv(t[3], 2) {
                    Ok(vec4)
                } else {
                    none()
                }
            }
            "texture2DProjGradEXT" => {
                if s2d && n == 4 && (fv(t[1], 3) || fv(t[1], 4)) && fv(t[2], 2) && fv(t[3], 2) {
                    Ok(vec4)
                } else {
                    none()
                }
            }
            "textureCube" => {
                if cube && ((n == 2 && fv(t[1], 3)) || (n == 3 && frag && fv(t[1], 3) && f(t[2]))) {
                    Ok(vec4)
                } else {
                    none()
                }
            }
            "textureCubeLod" | "textureCubeLodEXT" => {
                if cube && n == 3 && fv(t[1], 3) && f(t[2]) {
                    Ok(vec4)
                } else {
                    none()
                }
            }
            "textureCubeGradEXT" => {
                if cube && n == 4 && fv(t[1], 3) && fv(t[2], 3) && fv(t[3], 3) {
                    Ok(vec4)
                } else {
                    none()
                }
            }
            "texture" => {
                let pok = fv(t.get(1).copied().unwrap_or(&Ty::Void), p.min(4)) && p <= 4;
                if pok && (n == 2 || (n == 3 && frag && f(t[2]))) {
                    Ok(shadow_or(gvec4))
                } else {
                    none()
                }
            }
            "textureProj" => {
                let ok = match (s.dim, s.shadow) {
                    (SamplerDim::D2, false) => n >= 2 && (fv(t[1], 3) || fv(t[1], 4)),
                    (SamplerDim::D2, true) | (SamplerDim::D3, false) => n >= 2 && fv(t[1], 4),
                    _ => false,
                };
                if ok && (n == 2 || (n == 3 && frag && f(t[2]))) {
                    Ok(shadow_or(gvec4))
                } else {
                    none()
                }
            }
            "textureLod" => {
                let pok = n == 3
                    && fv(t[1], p.min(4))
                    && f(t[2])
                    && !(s.shadow && s.dim != SamplerDim::D2);
                if pok { Ok(shadow_or(gvec4)) } else { none() }
            }
            "textureProjLod" => {
                let ok = n == 3
                    && f(t[2])
                    && match (s.dim, s.shadow) {
                        (SamplerDim::D2, false) => fv(t[1], 3) || fv(t[1], 4),
                        (SamplerDim::D2, true) | (SamplerDim::D3, false) => fv(t[1], 4),
                        _ => false,
                    };
                if ok { Ok(shadow_or(gvec4)) } else { none() }
            }
            "textureOffset" | "textureLodOffset" => {
                let od = if s.dim == SamplerDim::D3 { 3 } else { 2 };
                let base = n >= 3 && fv(t[1], p.min(4)) && s.dim != SamplerDim::Cube;
                let ok = if name == "textureOffset" {
                    base && iv(t[2], od) && (n == 3 || (n == 4 && frag && f(t[3])))
                } else {
                    base && n == 4 && f(t[2]) && iv(t[3], od) && !s.shadow
                };
                if ok { Ok(shadow_or(gvec4)) } else { none() }
            }
            "texelFetch" | "texelFetchOffset" => {
                let pd = if s.dim == SamplerDim::D2 { 2 } else { 3 };
                let base = !s.shadow
                    && s.dim != SamplerDim::Cube
                    && n >= 3
                    && iv(t[1], pd)
                    && *t[2] == Ty::INT;
                let ok = if name == "texelFetch" {
                    base && n == 3
                } else {
                    base && n == 4 && iv(t[3], if s.dim == SamplerDim::D3 { 3 } else { 2 })
                };
                if ok { Ok(gvec4) } else { none() }
            }
            "textureGrad" | "textureGradOffset" => {
                let gd = if s.dim == SamplerDim::D2 || s.dim == SamplerDim::D2Array {
                    2
                } else {
                    3
                };
                let ok = n >= 4 && fv(t[1], p.min(4)) && fv(t[2], gd) && fv(t[3], gd);
                let ok = if name == "textureGrad" {
                    ok && n == 4
                } else {
                    ok && n == 5 && s.dim != SamplerDim::Cube
                };
                if ok { Ok(shadow_or(gvec4)) } else { none() }
            }
            "textureSize" => {
                if n == 2 && *t[1] == Ty::INT {
                    Ok(match s.dim {
                        SamplerDim::D2 | SamplerDim::Cube => Ty::Vec(Int, 2),
                        _ => Ty::Vec(Int, 3),
                    })
                } else {
                    none()
                }
            }
            _ => none(),
        }
    }
}

/// Parses a swizzle selector for a vector of `n` components.
fn swizzle(s: &str, n: u8) -> Option<Vec<u8>> {
    if s.is_empty() || s.len() > 4 {
        return None;
    }
    let sets = ["xyzw", "rgba", "stpq"];
    let set = sets.iter().find(|set| s.chars().all(|c| set.contains(c)))?;
    let comps: Vec<u8> = s
        .chars()
        .map(|c| set.find(c).expect("in set") as u8)
        .collect();
    comps.iter().all(|&c| c < n).then_some(comps)
}

/// Collects globals referenced by `e`.
pub(crate) fn collect_globals(e: &TExpr, out: &mut BTreeSet<usize>) {
    walk(e, &mut |x| {
        if let TK::Var(VarRef::Global(g)) = x.kind {
            out.insert(g);
        }
    });
}

pub(crate) fn walk(e: &TExpr, f: &mut dyn FnMut(&TExpr)) {
    f(e);
    match &e.kind {
        TK::Lit(_) | TK::Var(_) => {}
        TK::Index(a, b) | TK::Binary(_, a, b) | TK::Assign(_, a, b) | TK::Comma(a, b) => {
            walk(a, f);
            walk(b, f);
        }
        TK::Field(a, _) | TK::Swizzle(a, _) | TK::Unary(_, a) | TK::IncDec { e: a, .. } => {
            walk(a, f)
        }
        TK::Ternary(a, b, c) => {
            walk(a, f);
            walk(b, f);
            walk(c, f);
        }
        TK::Call(_, args) | TK::Builtin(_, args) | TK::Construct(args) => {
            for a in args {
                walk(a, f);
            }
        }
    }
}

/// Whether `e` is a constant expression (literals, constants, constructors
/// and built-in calls over them).
fn is_constant_expr(e: &TExpr, c: &Checker<'_>) -> bool {
    match &e.kind {
        TK::Lit(_) => true,
        TK::Var(v) => c.is_const_var(*v),
        TK::Index(a, b) | TK::Binary(_, a, b) => is_constant_expr(a, c) && is_constant_expr(b, c),
        TK::Field(a, _) | TK::Swizzle(a, _) | TK::Unary(_, a) => is_constant_expr(a, c),
        TK::Ternary(a, b, d) => {
            is_constant_expr(a, c) && is_constant_expr(b, c) && is_constant_expr(d, c)
        }
        TK::Construct(args) | TK::Builtin(_, args) => args.iter().all(|a| is_constant_expr(a, c)),
        _ => false,
    }
}

/// Folds scalar constant expressions.
pub(crate) fn fold(e: &TExpr, c: &Checker<'_>) -> Option<Const> {
    match &e.kind {
        TK::Lit(v) => Some(*v),
        TK::Var(v) => c.const_of(*v),
        TK::Unary(op, x) => {
            let v = fold(x, c)?;
            match (*op, v) {
                ("-", Const::Int(i)) => Some(Const::Int((i as i32).wrapping_neg() as i64)),
                ("-", Const::Uint(u)) => Some(Const::Uint((u as u32).wrapping_neg() as u64)),
                ("-", Const::Float(f)) => Some(Const::Float(-f)),
                ("!", Const::Bool(b)) => Some(Const::Bool(!b)),
                ("~", Const::Int(i)) => Some(Const::Int(!(i as i32) as i64)),
                ("~", Const::Uint(u)) => Some(Const::Uint(!(u as u32) as u64)),
                _ => None,
            }
        }
        TK::Binary(op, a, b) => {
            let (a, b) = (fold(a, c)?, fold(b, c)?);
            fold_binary(op, a, b)
        }
        TK::Ternary(k, a, b) => match fold(k, c)? {
            Const::Bool(true) => fold(a, c),
            Const::Bool(false) => fold(b, c),
            _ => None,
        },
        TK::Construct(args) if e.ty.is_scalar() && args.len() == 1 && args[0].ty.is_scalar() => {
            let v = fold(&args[0], c)?;
            let f = match v {
                Const::Bool(b) => b as i64 as f64,
                Const::Int(i) => i as f64,
                Const::Uint(u) => u as f64,
                Const::Float(f) => f,
            };
            Some(match e.ty {
                Ty::Scalar(Scalar::Bool) => Const::Bool(f != 0.0),
                Ty::Scalar(Scalar::Int) => Const::Int(match v {
                    Const::Uint(u) => u as u32 as i32 as i64,
                    _ => f.trunc().clamp(i32::MIN as f64, i32::MAX as f64) as i64,
                }),
                Ty::Scalar(Scalar::Uint) => Const::Uint(match v {
                    Const::Int(i) => i as i32 as u32 as u64,
                    _ => f.trunc().clamp(0.0, u32::MAX as f64) as u64,
                }),
                _ => Const::Float(f),
            })
        }
        _ => None,
    }
}

fn fold_binary(op: &str, a: Const, b: Const) -> Option<Const> {
    use Const::*;
    Some(match (a, b) {
        (Int(x), Int(y)) => {
            let (x, y) = (x as i32, y as i32);
            match op {
                "+" => Int(x.wrapping_add(y) as i64),
                "-" => Int(x.wrapping_sub(y) as i64),
                "*" => Int(x.wrapping_mul(y) as i64),
                "/" if y != 0 => Int(x.wrapping_div(y) as i64),
                "%" if y != 0 => Int(x.wrapping_rem(y) as i64),
                "<<" => Int(x.wrapping_shl(y as u32) as i64),
                ">>" => Int(x.wrapping_shr(y as u32) as i64),
                "&" => Int((x & y) as i64),
                "|" => Int((x | y) as i64),
                "^" => Int((x ^ y) as i64),
                "<" => Bool(x < y),
                ">" => Bool(x > y),
                "<=" => Bool(x <= y),
                ">=" => Bool(x >= y),
                "==" => Bool(x == y),
                "!=" => Bool(x != y),
                _ => return None,
            }
        }
        (Uint(x), Uint(y)) => {
            let (x, y) = (x as u32, y as u32);
            match op {
                "+" => Uint(x.wrapping_add(y) as u64),
                "-" => Uint(x.wrapping_sub(y) as u64),
                "*" => Uint(x.wrapping_mul(y) as u64),
                "/" if y != 0 => Uint((x / y) as u64),
                "%" if y != 0 => Uint((x % y) as u64),
                "&" => Uint((x & y) as u64),
                "|" => Uint((x | y) as u64),
                "^" => Uint((x ^ y) as u64),
                "<" => Bool(x < y),
                ">" => Bool(x > y),
                "<=" => Bool(x <= y),
                ">=" => Bool(x >= y),
                "==" => Bool(x == y),
                "!=" => Bool(x != y),
                _ => return None,
            }
        }
        (Float(x), Float(y)) => match op {
            "+" => Float(x + y),
            "-" => Float(x - y),
            "*" => Float(x * y),
            "/" => Float(x / y),
            "<" => Bool(x < y),
            ">" => Bool(x > y),
            "<=" => Bool(x <= y),
            ">=" => Bool(x >= y),
            "==" => Bool(x == y),
            "!=" => Bool(x != y),
            _ => return None,
        },
        (Bool(x), Bool(y)) => match op {
            "&&" => Bool(x && y),
            "||" => Bool(x || y),
            "^^" => Bool(x != y),
            "==" => Bool(x == y),
            "!=" => Bool(x != y),
            _ => return None,
        },
        _ => return None,
    })
}
