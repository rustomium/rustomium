//! GLSL ES types and their WGSL spelling and storage layout.

use std::fmt;

/// Scalar kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Scalar {
    Bool,
    Int,
    Uint,
    Float,
}

impl Scalar {
    pub(crate) fn wgsl(self) -> &'static str {
        match self {
            Scalar::Bool => "bool",
            Scalar::Int => "i32",
            Scalar::Uint => "u32",
            Scalar::Float => "f32",
        }
    }
    fn glsl_prefix(self) -> &'static str {
        match self {
            Scalar::Bool => "b",
            Scalar::Int => "i",
            Scalar::Uint => "u",
            Scalar::Float => "",
        }
    }
}

/// Sampler types.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum SamplerDim {
    D2,
    D3,
    Cube,
    D2Array,
}

/// A sampler type: dimension, sampled scalar kind, shadow comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct SamplerTy {
    pub dim: SamplerDim,
    /// `Float`, `Int` or `Uint`.
    pub kind: Scalar,
    pub shadow: bool,
}

impl SamplerTy {
    pub(crate) fn coord_dims(self) -> u8 {
        match self.dim {
            SamplerDim::D2 => 2,
            SamplerDim::D3 | SamplerDim::Cube | SamplerDim::D2Array => 3,
        }
    }
    pub(crate) fn wgsl_texture(self) -> String {
        let d = match self.dim {
            SamplerDim::D2 => "2d",
            SamplerDim::D3 => "3d",
            SamplerDim::Cube => "cube",
            SamplerDim::D2Array => "2d_array",
        };
        if self.shadow {
            format!("texture_depth_{d}")
        } else {
            format!("texture_{d}<{}>", self.kind.wgsl())
        }
    }
    pub(crate) fn glsl(self) -> String {
        let d = match self.dim {
            SamplerDim::D2 => "2D",
            SamplerDim::D3 => "3D",
            SamplerDim::Cube => "Cube",
            SamplerDim::D2Array => "2DArray",
        };
        format!(
            "{}sampler{d}{}",
            self.kind.glsl_prefix(),
            if self.shadow { "Shadow" } else { "" }
        )
    }
}

/// Index of a struct in [`super::ir::Module::structs`].
pub(crate) type StructId = usize;

/// A GLSL type.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Ty {
    Void,
    Scalar(Scalar),
    /// Vector of 2–4 components.
    Vec(Scalar, u8),
    /// Float matrix: columns, rows.
    Mat(u8, u8),
    Array(Box<Ty>, u32),
    Struct(StructId),
    Sampler(SamplerTy),
}

impl Ty {
    pub const FLOAT: Ty = Ty::Scalar(Scalar::Float);
    pub const INT: Ty = Ty::Scalar(Scalar::Int);
    pub const UINT: Ty = Ty::Scalar(Scalar::Uint);
    pub const BOOL: Ty = Ty::Scalar(Scalar::Bool);

    pub(crate) fn vec(s: Scalar, n: u8) -> Ty {
        if n == 1 { Ty::Scalar(s) } else { Ty::Vec(s, n) }
    }
    /// The scalar kind of a scalar, vector or matrix.
    pub fn scalar(&self) -> Option<Scalar> {
        match self {
            Ty::Scalar(s) | Ty::Vec(s, _) => Some(*s),
            Ty::Mat(..) => Some(Scalar::Float),
            _ => None,
        }
    }
    /// Number of components of a scalar or vector (1 for scalars).
    pub fn comps(&self) -> u8 {
        match self {
            Ty::Scalar(_) => 1,
            Ty::Vec(_, n) => *n,
            Ty::Mat(c, r) => c * r,
            _ => 0,
        }
    }
    pub(crate) fn is_scalar(&self) -> bool {
        matches!(self, Ty::Scalar(_))
    }
    pub(crate) fn is_vec(&self) -> bool {
        matches!(self, Ty::Vec(..))
    }
    pub(crate) fn is_numeric(&self) -> bool {
        matches!(self, Ty::Scalar(s) | Ty::Vec(s, _) if *s != Scalar::Bool)
            || matches!(self, Ty::Mat(..))
    }
    pub(crate) fn is_float_like(&self) -> bool {
        matches!(self, Ty::Scalar(Scalar::Float) | Ty::Vec(Scalar::Float, _))
    }
    pub(crate) fn is_int_like(&self) -> bool {
        matches!(
            self,
            Ty::Scalar(Scalar::Int | Scalar::Uint) | Ty::Vec(Scalar::Int | Scalar::Uint, _)
        )
    }
    pub(crate) fn is_bool_like(&self) -> bool {
        matches!(self, Ty::Scalar(Scalar::Bool) | Ty::Vec(Scalar::Bool, _))
    }
    pub(crate) fn is_sampler(&self) -> bool {
        matches!(self, Ty::Sampler(_))
    }
    pub(crate) fn is_scalar_or_vec(&self) -> bool {
        matches!(self, Ty::Scalar(_) | Ty::Vec(..))
    }
    /// Whether the type contains a sampler anywhere.
    pub(crate) fn has_sampler(&self, structs: &[StructDef]) -> bool {
        match self {
            Ty::Sampler(_) => true,
            Ty::Array(e, _) => e.has_sampler(structs),
            Ty::Struct(id) => structs[*id]
                .fields
                .iter()
                .any(|f| f.ty.has_sampler(structs)),
            _ => false,
        }
    }
    pub(crate) fn has_bool(&self, structs: &[StructDef]) -> bool {
        match self {
            Ty::Scalar(Scalar::Bool) | Ty::Vec(Scalar::Bool, _) => true,
            Ty::Array(e, _) => e.has_bool(structs),
            Ty::Struct(id) => structs[*id].fields.iter().any(|f| f.ty.has_bool(structs)),
            _ => false,
        }
    }
    pub(crate) fn has_array(&self, structs: &[StructDef]) -> bool {
        match self {
            Ty::Array(..) => true,
            Ty::Struct(id) => structs[*id].fields.iter().any(|f| f.ty.has_array(structs)),
            _ => false,
        }
    }

    /// WGSL spelling (struct names through `structs`).
    pub(crate) fn wgsl(&self, structs: &[StructDef]) -> String {
        match self {
            Ty::Void => String::new(),
            Ty::Scalar(s) => s.wgsl().into(),
            Ty::Vec(s, n) => format!("vec{n}<{}>", s.wgsl()),
            Ty::Mat(c, r) => format!("mat{c}x{r}<f32>"),
            Ty::Array(e, n) => format!("array<{}, {n}>", e.wgsl(structs)),
            Ty::Struct(id) => format!("S_{}", structs[*id].name),
            Ty::Sampler(s) => s.wgsl_texture(),
        }
    }

    /// The host-shareable type used in storage buffers (bools as `u32`).
    pub(crate) fn wgsl_host(&self, structs: &[StructDef]) -> String {
        match self {
            Ty::Scalar(Scalar::Bool) => "u32".into(),
            Ty::Vec(Scalar::Bool, n) => format!("vec{n}<u32>"),
            Ty::Array(e, n) => format!("array<{}, {n}>", e.wgsl_host(structs)),
            Ty::Struct(id) if self.has_bool(structs) => format!("SH_{}", structs[*id].name),
            _ => self.wgsl(structs),
        }
    }

    /// GLSL spelling, for messages and reflection.
    pub fn glsl(&self, structs: &[StructDef]) -> String {
        match self {
            Ty::Void => "void".into(),
            Ty::Scalar(s) => match s {
                Scalar::Bool => "bool",
                Scalar::Int => "int",
                Scalar::Uint => "uint",
                Scalar::Float => "float",
            }
            .into(),
            Ty::Vec(s, n) => format!("{}vec{n}", s.glsl_prefix()),
            Ty::Mat(c, r) if c == r => format!("mat{c}"),
            Ty::Mat(c, r) => format!("mat{c}x{r}"),
            Ty::Array(e, n) => format!("{}[{n}]", e.glsl(structs)),
            Ty::Struct(id) => structs.get(*id).map_or("struct".into(), |s| s.name.clone()),
            Ty::Sampler(s) => s.glsl(),
        }
    }

    /// Storage-buffer alignment and size (WGSL host-shareable layout, with
    /// bools stored as 32-bit integers).
    pub(crate) fn layout(&self, structs: &[StructDef]) -> (u32, u32) {
        match self {
            Ty::Scalar(_) => (4, 4),
            Ty::Vec(_, 2) => (8, 8),
            Ty::Vec(_, 3) => (16, 12),
            Ty::Vec(_, _) => (16, 16),
            Ty::Mat(c, r) => {
                let (a, s) = Ty::Vec(Scalar::Float, *r).layout(structs);
                (a, *c as u32 * round_up(s, a))
            }
            Ty::Array(e, n) => {
                let (a, s) = e.layout(structs);
                (a, n * round_up(s, a))
            }
            Ty::Struct(id) => {
                let mut off = 0;
                let mut align = 4;
                for f in &structs[*id].fields {
                    let (a, s) = f.ty.layout(structs);
                    off = round_up(off, a) + s;
                    align = align.max(a);
                }
                (align, round_up(off.max(4), align))
            }
            Ty::Void | Ty::Sampler(_) => (4, 0),
        }
    }

    /// Array stride in a storage buffer.
    pub(crate) fn stride(&self, structs: &[StructDef]) -> u32 {
        let (a, s) = self.layout(structs);
        round_up(s, a)
    }
}

pub(crate) fn round_up(v: u32, a: u32) -> u32 {
    v.div_ceil(a) * a
}

/// A struct field.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Field {
    pub name: String,
    pub ty: Ty,
}

/// A struct definition. `name` is unique within a module (nested scopes
/// get a numeric suffix).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StructDef {
    pub name: String,
    /// The name in the source, for messages and reflection.
    pub source_name: String,
    pub fields: Vec<Field>,
}

impl fmt::Display for Scalar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.wgsl())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_follow_wgsl_storage_rules() {
        let s: Vec<StructDef> = vec![StructDef {
            name: "L".into(),
            source_name: "L".into(),
            fields: vec![
                Field {
                    name: "a".into(),
                    ty: Ty::Vec(Scalar::Float, 3),
                },
                Field {
                    name: "b".into(),
                    ty: Ty::FLOAT,
                },
            ],
        }];
        assert_eq!(Ty::Mat(3, 3).layout(&s), (16, 48));
        assert_eq!(Ty::Mat(2, 2).layout(&s), (8, 16));
        assert_eq!(Ty::Array(Box::new(Ty::FLOAT), 8).layout(&s), (4, 32));
        assert_eq!(
            Ty::Array(Box::new(Ty::Vec(Scalar::Float, 3)), 2).layout(&s),
            (16, 32)
        );
        assert_eq!(Ty::Struct(0).layout(&s), (16, 16));
    }
}
