//! Typed intermediate representation produced by the checker.

use std::collections::BTreeSet;

use super::types::{StructDef, Ty};

/// Shader stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Stage {
    Vertex,
    Fragment,
}

/// A scalar constant.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Const {
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
}

impl Const {
    pub(crate) fn as_i64(self) -> Option<i64> {
        match self {
            Const::Int(v) => Some(v),
            Const::Uint(v) => i64::try_from(v).ok(),
            _ => None,
        }
    }
}

/// A variable reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum VarRef {
    Global(usize),
    /// A local or parameter of the function being emitted.
    Local(usize),
}

#[derive(Clone, Debug)]
pub(crate) struct TExpr {
    pub(crate) kind: TK,
    pub(crate) ty: Ty,
}

#[derive(Clone, Debug)]
pub(crate) enum TK {
    Lit(Const),
    Var(VarRef),
    Index(Box<TExpr>, Box<TExpr>),
    Field(Box<TExpr>, usize),
    Swizzle(Box<TExpr>, Vec<u8>),
    Unary(&'static str, Box<TExpr>),
    Binary(&'static str, Box<TExpr>, Box<TExpr>),
    /// Compound operator (`"+"` for `+=`) or `None` for `=`.
    Assign(Option<&'static str>, Box<TExpr>, Box<TExpr>),
    IncDec {
        inc: bool,
        post: bool,
        e: Box<TExpr>,
    },
    Ternary(Box<TExpr>, Box<TExpr>, Box<TExpr>),
    Call(usize, Vec<TExpr>),
    Builtin(&'static str, Vec<TExpr>),
    /// Constructor of `ty`.
    Construct(Vec<TExpr>),
    Comma(Box<TExpr>, Box<TExpr>),
}

#[derive(Clone, Debug)]
pub(crate) struct TStmt {
    pub(crate) kind: SK,
}

#[derive(Clone, Debug)]
pub(crate) enum SK {
    /// Local declarations: (local, initializer).
    Decl(Vec<(usize, Option<TExpr>)>),
    Expr(TExpr),
    Block(Vec<TStmt>),
    If(TExpr, Box<TStmt>, Option<Box<TStmt>>),
    For {
        init: Box<TStmt>,
        cond: Option<TExpr>,
        update: Option<TExpr>,
        body: Box<TStmt>,
    },
    While(TExpr, Box<TStmt>),
    DoWhile(Box<TStmt>, TExpr),
    /// Selector and groups of (case values, `default` present, body).
    Switch(TExpr, Vec<(Vec<TExpr>, bool, Vec<TStmt>)>),
    Break,
    Continue,
    Return(Option<TExpr>),
    Discard,
}

/// Where a global lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GKind {
    Uniform,
    /// Vertex shader input.
    Attribute,
    /// Vertex output (vertex shader) or fragment input (fragment shader).
    Varying,
    /// Fragment output (`out` in GLSL ES 3.00).
    FragOut,
    Private,
    Const,
    Builtin(BuiltinVar),
}

/// Built-in variables.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum BuiltinVar {
    Position,
    PointSize,
    FragCoord,
    FrontFacing,
    FragColor,
    FragData,
    FragDepth,
    PointCoord,
    VertexId,
    InstanceId,
}

#[derive(Clone, Debug)]
pub(crate) struct Global {
    pub(crate) name: String,
    pub(crate) kind: GKind,
    pub(crate) ty: Ty,
    pub(crate) init: Option<TExpr>,
    pub(crate) value: Option<Const>,
    pub(crate) flat: bool,
    pub(crate) location: Option<u32>,
}

#[derive(Clone, Debug)]
pub(crate) struct Local {
    pub(crate) ty: Ty,
    /// `in`, `out`, `inout` for parameters.
    pub(crate) param: Option<&'static str>,
    pub(crate) value: Option<Const>,
    pub(crate) is_const: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Func {
    pub(crate) name: String,
    /// Unique WGSL name.
    pub(crate) mangled: String,
    pub(crate) params: Vec<usize>,
    pub(crate) param_tys: Vec<Ty>,
    pub(crate) param_quals: Vec<&'static str>,
    pub(crate) ret: Ty,
    pub(crate) locals: Vec<Local>,
    pub(crate) body: Option<Vec<TStmt>>,
    pub(crate) globals: BTreeSet<usize>,
    pub(crate) calls: BTreeSet<usize>,
    pub(crate) line: u32,
}

/// A checked shader.
#[derive(Clone, Debug)]
pub(crate) struct Module {
    pub(crate) stage: Stage,
    pub(crate) version: u32,
    pub(crate) structs: Vec<StructDef>,
    pub(crate) globals: Vec<Global>,
    pub(crate) funcs: Vec<Func>,
    pub(crate) main: usize,
    /// Functions reachable from `main` (including it).
    pub(crate) reachable: BTreeSet<usize>,
    /// Globals referenced by reachable functions.
    pub(crate) used_globals: BTreeSet<usize>,
    /// Uniform blocks (lowered to default-block uniforms).
    pub(crate) blocks: Vec<BlockInfo>,
}

/// A `uniform Name { … } [instance];` block.
#[derive(Clone, Debug)]
pub(crate) struct BlockInfo {
    pub(crate) name: String,
    /// The member globals, or the one struct global of an instance block.
    pub(crate) globals: Vec<usize>,
    pub(crate) instance: bool,
}
