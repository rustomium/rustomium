//! Syntax tree and recursive-descent parser for GLSL ES 1.00 and 3.00.

use std::collections::HashSet;

use super::Diag;
use super::pp::{Tok, Token};

/// Maximum expression/statement nesting (keeps native recursion bounded).
const MAX_DEPTH: u32 = 200;

#[derive(Clone, Debug)]
pub(crate) struct Expr {
    pub(crate) kind: ExprKind,
    pub(crate) line: u32,
}

#[derive(Clone, Debug)]
pub(crate) enum ExprKind {
    Ident(String),
    Int(String),
    Float(String),
    Bool(bool),
    /// A function call or constructor. Constructors have `ctor: Some`.
    Call {
        name: String,
        ctor: Option<TypeSpec>,
        args: Vec<Expr>,
    },
    /// `e.length()` and other method calls.
    Method(Box<Expr>, String, Vec<Expr>),
    Index(Box<Expr>, Box<Expr>),
    Field(Box<Expr>, String),
    Unary(&'static str, Box<Expr>),
    /// `++x`/`--x` (`post = false`) and `x++`/`x--`.
    IncDec {
        inc: bool,
        post: bool,
        e: Box<Expr>,
    },
    Binary(&'static str, Box<Expr>, Box<Expr>),
    /// `op` is `"="` or a compound operator like `"+="`.
    Assign(&'static str, Box<Expr>, Box<Expr>),
    Ternary(Box<Expr>, Box<Expr>, Box<Expr>),
    Comma(Box<Expr>, Box<Expr>),
}

/// An array dimension: `[]` (None) or `[expr]`.
pub(crate) type ArrSize = Option<Box<Expr>>;

#[derive(Clone, Debug)]
pub(crate) struct TypeSpec {
    pub(crate) base: BaseType,
    pub(crate) array: Option<ArrSize>,
    pub(crate) line: u32,
}

#[derive(Clone, Debug)]
pub(crate) enum BaseType {
    /// A built-in type keyword or a struct name.
    Named(String),
    Struct(Box<StructDecl>),
}

#[derive(Clone, Debug)]
pub(crate) struct StructDecl {
    pub(crate) name: Option<String>,
    pub(crate) fields: Vec<(TypeSpec, Vec<(String, Option<ArrSize>)>)>,
    pub(crate) line: u32,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Quals {
    /// `const`, `attribute`, `varying`, `uniform`, `in`, `out`, `inout`.
    pub(crate) storage: Option<&'static str>,
    pub(crate) flat: bool,
    pub(crate) invariant: bool,
    pub(crate) centroid: bool,
    pub(crate) layout: Vec<(String, Option<i64>)>,
}

#[derive(Clone, Debug)]
pub(crate) struct Declarator {
    pub(crate) name: String,
    pub(crate) array: Option<ArrSize>,
    pub(crate) init: Option<Expr>,
    pub(crate) line: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct VarDecl {
    pub(crate) quals: Quals,
    pub(crate) ty: TypeSpec,
    pub(crate) vars: Vec<Declarator>,
}

#[derive(Clone, Debug)]
pub(crate) struct Param {
    pub(crate) qual: &'static str,
    pub(crate) is_const: bool,
    pub(crate) ty: TypeSpec,
    pub(crate) name: Option<String>,
    pub(crate) array: Option<ArrSize>,
}

#[derive(Clone, Debug)]
pub(crate) struct FuncDecl {
    pub(crate) ret: TypeSpec,
    pub(crate) name: String,
    pub(crate) params: Vec<Param>,
    pub(crate) body: Option<Vec<Stmt>>,
    pub(crate) line: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct BlockDecl {
    pub(crate) _quals: Quals,
    pub(crate) name: String,
    pub(crate) fields: Vec<(TypeSpec, Vec<(String, Option<ArrSize>)>)>,
    pub(crate) instance: Option<(String, Option<ArrSize>)>,
    pub(crate) line: u32,
}

#[derive(Clone, Debug)]
pub(crate) enum External {
    Var(VarDecl),
    Func(FuncDecl),
    Block(BlockDecl),
}

#[derive(Clone, Debug)]
pub(crate) struct Stmt {
    pub(crate) kind: StmtKind,
    pub(crate) line: u32,
}

#[derive(Clone, Debug)]
pub(crate) enum StmtKind {
    Empty,
    Decl(VarDecl),
    Expr(Expr),
    Block(Vec<Stmt>),
    If(Expr, Box<Stmt>, Option<Box<Stmt>>),
    For {
        init: Box<Stmt>,
        cond: Option<Expr>,
        update: Option<Expr>,
        body: Box<Stmt>,
    },
    While(Expr, Box<Stmt>),
    DoWhile(Box<Stmt>, Expr),
    Switch(Expr, Vec<Stmt>),
    Case(Expr),
    Default,
    Break,
    Continue,
    Return(Option<Expr>),
    Discard,
}

const TYPE_KEYWORDS: &[&str] = &[
    "void",
    "bool",
    "int",
    "uint",
    "float",
    "vec2",
    "vec3",
    "vec4",
    "bvec2",
    "bvec3",
    "bvec4",
    "ivec2",
    "ivec3",
    "ivec4",
    "uvec2",
    "uvec3",
    "uvec4",
    "mat2",
    "mat3",
    "mat4",
    "mat2x2",
    "mat2x3",
    "mat2x4",
    "mat3x2",
    "mat3x3",
    "mat3x4",
    "mat4x2",
    "mat4x3",
    "mat4x4",
    "sampler2D",
    "samplerCube",
    "sampler3D",
    "sampler2DArray",
    "sampler2DShadow",
    "samplerCubeShadow",
    "sampler2DArrayShadow",
    "isampler2D",
    "isampler3D",
    "isamplerCube",
    "isampler2DArray",
    "usampler2D",
    "usampler3D",
    "usamplerCube",
    "usampler2DArray",
    "samplerExternalOES",
];

/// Keywords that are not valid identifiers.
const RESERVED: &[&str] = &[
    "attribute",
    "const",
    "uniform",
    "varying",
    "break",
    "continue",
    "do",
    "for",
    "while",
    "if",
    "else",
    "in",
    "out",
    "inout",
    "true",
    "false",
    "lowp",
    "mediump",
    "highp",
    "precision",
    "invariant",
    "discard",
    "return",
    "struct",
    "asm",
    "class",
    "union",
    "enum",
    "typedef",
    "template",
    "this",
    "packed",
    "goto",
    "switch",
    "default",
    "inline",
    "noinline",
    "volatile",
    "public",
    "static",
    "extern",
    "external",
    "interface",
    "flat",
    "long",
    "short",
    "double",
    "half",
    "fixed",
    "unsigned",
    "superp",
    "input",
    "output",
    "hvec2",
    "hvec3",
    "hvec4",
    "dvec2",
    "dvec3",
    "dvec4",
    "fvec2",
    "fvec3",
    "fvec4",
    "sampler1D",
    "sampler1DShadow",
    "sampler2DRect",
    "sampler3DRect",
    "sampler2DRectShadow",
    "sizeof",
    "cast",
    "namespace",
    "using",
    "case",
    "centroid",
    "layout",
    "smooth",
    "resource",
    "filter",
    "common",
    "partition",
    "active",
    "coherent",
    "restrict",
    "readonly",
    "writeonly",
];

pub(crate) fn is_type_keyword(s: &str) -> bool {
    TYPE_KEYWORDS.contains(&s)
}

pub(crate) struct Parser<'a> {
    toks: &'a [Token],
    pos: usize,
    pub(crate) diag: &'a mut Diag,
    /// Struct names visible (scoped).
    types: Vec<HashSet<String>>,
    depth: u32,
    version: u32,
    max_ident: usize,
    failed: bool,
}

type PResult<T> = Result<T, ()>;

impl<'a> Parser<'a> {
    pub(crate) fn new(toks: &'a [Token], version: u32, diag: &'a mut Diag) -> Self {
        Parser {
            toks,
            pos: 0,
            diag,
            types: vec![HashSet::new()],
            depth: 0,
            version,
            max_ident: if version >= 300 { 1024 } else { 256 },
            failed: false,
        }
    }

    fn line(&self) -> u32 {
        self.toks
            .get(self.pos)
            .or(self.toks.last())
            .map_or(0, |t| t.line)
    }
    fn peek(&self) -> Option<&Token> {
        self.toks.get(self.pos)
    }
    fn peek_at(&self, n: usize) -> Option<&Token> {
        self.toks.get(self.pos + n)
    }
    fn at(&self, p: &str) -> bool {
        self.peek().is_some_and(|t| t.is(p))
    }
    fn at_ident(&self, s: &str) -> bool {
        self.peek().and_then(|t| t.ident()) == Some(s)
    }
    fn eat(&mut self, p: &str) -> bool {
        if self.at(p) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn eat_ident(&mut self, s: &str) -> bool {
        if self.at_ident(s) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn err<T>(&mut self, msg: &str) -> PResult<T> {
        if !self.failed {
            let near = self
                .peek()
                .map(|t| super::pp::tok_text(&t.tok).to_string())
                .unwrap_or_else(|| "end of file".into());
            let line = self.line();
            self.diag
                .error(line, &format!("'{near}' : syntax error: {msg}"));
            self.failed = true;
        }
        Err(())
    }
    fn expect(&mut self, p: &str) -> PResult<()> {
        if self.eat(p) {
            Ok(())
        } else {
            self.err(&format!("expected '{p}'"))
        }
    }
    fn ident(&mut self) -> PResult<String> {
        match self.peek().map(|t| t.tok.clone()) {
            Some(Tok::Ident(s)) if !RESERVED.contains(&s.as_str()) && !is_type_keyword(&s) => {
                if s.len() > self.max_ident {
                    let line = self.line();
                    self.diag
                        .error(line, &format!("identifier '{}…' too long", &s[..32]));
                }
                self.pos += 1;
                Ok(s)
            }
            _ => self.err("expected an identifier"),
        }
    }
    fn enter(&mut self) -> PResult<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return self.err("nesting too deep");
        }
        Ok(())
    }
    fn leave(&mut self) {
        self.depth -= 1;
    }

    fn is_type_name(&self, s: &str) -> bool {
        is_type_keyword(s) || self.types.iter().any(|t| t.contains(s))
    }

    /// Whether the tokens at the cursor start a declaration.
    fn at_decl(&self) -> bool {
        let Some(id) = self.peek().and_then(|t| t.ident()) else {
            return false;
        };
        match id {
            "const" | "attribute" | "varying" | "uniform" | "in" | "out" | "inout" | "flat"
            | "smooth" | "centroid" | "invariant" | "highp" | "mediump" | "lowp" | "struct"
            | "precision" | "layout" => true,
            _ if self.is_type_name(id) => {
                // `vec3(…)` starts an expression statement (a constructor).
                !self.peek_at(1).is_some_and(|t| t.is("(") || t.is("."))
                    && !(self.peek_at(1).is_some_and(|t| t.is("[")) && self.ctor_array_follows())
            }
            _ => false,
        }
    }

    /// `float[2](…)` (array constructor) vs `float[2] x;`.
    fn ctor_array_follows(&self) -> bool {
        let mut i = self.pos + 1;
        let mut level = 0;
        while let Some(t) = self.toks.get(i) {
            if t.is("[") {
                level += 1;
            } else if t.is("]") {
                level -= 1;
                if level == 0 {
                    return self.toks.get(i + 1).is_some_and(|t| t.is("("));
                }
            }
            i += 1;
        }
        false
    }

    pub(crate) fn translation_unit(&mut self) -> Vec<External> {
        let mut out = Vec::new();
        while self.peek().is_some() {
            match self.external() {
                Ok(Some(e)) => out.push(e),
                Ok(None) => {}
                Err(()) => break,
            }
        }
        out
    }

    fn precision_qualifier(&mut self) -> bool {
        self.eat_ident("highp") || self.eat_ident("mediump") || self.eat_ident("lowp")
    }

    fn quals(&mut self) -> PResult<Quals> {
        let mut q = Quals::default();
        loop {
            let Some(id) = self.peek().and_then(|t| t.ident()).map(str::to_string) else {
                break;
            };
            match id.as_str() {
                "const" | "attribute" | "varying" | "uniform" | "in" | "out" | "inout" => {
                    if q.storage.is_some() {
                        return self.err("multiple storage qualifiers");
                    }
                    q.storage = Some(match id.as_str() {
                        "const" => "const",
                        "attribute" => "attribute",
                        "varying" => "varying",
                        "uniform" => "uniform",
                        "in" => "in",
                        "out" => "out",
                        _ => "inout",
                    });
                    self.pos += 1;
                }
                "flat" => {
                    q.flat = true;
                    self.pos += 1;
                }
                "smooth" => self.pos += 1,
                "centroid" => {
                    q.centroid = true;
                    self.pos += 1;
                }
                "invariant" => {
                    q.invariant = true;
                    self.pos += 1;
                }
                "highp" | "mediump" | "lowp" => self.pos += 1,
                "layout" if self.version >= 300 => {
                    self.pos += 1;
                    self.expect("(")?;
                    loop {
                        let name = self.ident_any()?;
                        let mut value = None;
                        if self.eat("=") {
                            match self.peek().map(|t| t.tok.clone()) {
                                Some(Tok::Int(s)) => {
                                    self.pos += 1;
                                    value = super::pp::parse_int(&s).map(|v| v as i64);
                                }
                                _ => return self.err("expected an integer layout value"),
                            }
                        }
                        q.layout.push((name, value));
                        if !self.eat(",") {
                            break;
                        }
                    }
                    self.expect(")")?;
                }
                _ => break,
            }
        }
        Ok(q)
    }

    fn ident_any(&mut self) -> PResult<String> {
        match self.peek().map(|t| t.tok.clone()) {
            Some(Tok::Ident(s)) => {
                self.pos += 1;
                Ok(s)
            }
            _ => self.err("expected an identifier"),
        }
    }

    fn array_suffix(&mut self) -> PResult<Option<ArrSize>> {
        if !self.at("[") {
            return Ok(None);
        }
        self.pos += 1;
        if self.eat("]") {
            if self.at("[") {
                return self.err("arrays of arrays are not supported");
            }
            return Ok(Some(None));
        }
        let e = self.expr()?;
        self.expect("]")?;
        if self.at("[") {
            return self.err("arrays of arrays are not supported");
        }
        Ok(Some(Some(Box::new(e))))
    }

    fn type_spec(&mut self) -> PResult<TypeSpec> {
        let line = self.line();
        self.precision_qualifier();
        if self.eat_ident("struct") {
            let name = if self.at("{") {
                None
            } else {
                Some(self.ident()?)
            };
            self.expect("{")?;
            let mut fields = Vec::new();
            while !self.eat("}") {
                self.precision_qualifier();
                let ty = self.type_spec()?;
                let mut names = Vec::new();
                loop {
                    let n = self.ident()?;
                    let a = self.array_suffix()?;
                    names.push((n, a));
                    if !self.eat(",") {
                        break;
                    }
                }
                self.expect(";")?;
                fields.push((ty, names));
                if self.peek().is_none() {
                    return self.err("unterminated struct");
                }
            }
            if let Some(n) = &name {
                self.types.last_mut().expect("scope").insert(n.clone());
            }
            let array = self.array_suffix()?;
            return Ok(TypeSpec {
                base: BaseType::Struct(Box::new(StructDecl { name, fields, line })),
                array,
                line,
            });
        }
        match self.peek().and_then(|t| t.ident()).map(str::to_string) {
            Some(id) if self.is_type_name(&id) => {
                self.pos += 1;
                let array = self.array_suffix()?;
                Ok(TypeSpec {
                    base: BaseType::Named(id),
                    array,
                    line,
                })
            }
            _ => self.err("expected a type"),
        }
    }

    fn external(&mut self) -> PResult<Option<External>> {
        if self.eat(";") {
            return Ok(None);
        }
        if self.eat_ident("precision") {
            self.precision_qualifier();
            self.type_spec()?;
            self.expect(";")?;
            return Ok(None);
        }
        // `invariant gl_Position;`
        if self.at_ident("invariant")
            && self.peek_at(1).and_then(|t| t.ident()).is_some_and(|n| {
                !self.is_type_name(n)
                    && !matches!(
                        n,
                        "varying"
                            | "out"
                            | "centroid"
                            | "flat"
                            | "smooth"
                            | "highp"
                            | "mediump"
                            | "lowp"
                    )
            })
        {
            self.pos += 1;
            loop {
                self.ident_any()?;
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(";")?;
            return Ok(None);
        }
        let line = self.line();
        let quals = self.quals()?;
        // Interface block: `uniform Name { … } instance;`
        if quals.storage == Some("uniform")
            && self
                .peek()
                .and_then(|t| t.ident())
                .is_some_and(|n| !self.is_type_name(n))
            && self.peek_at(1).is_some_and(|t| t.is("{"))
        {
            let name = self.ident()?;
            self.expect("{")?;
            let mut fields = Vec::new();
            while !self.eat("}") {
                let _ = self.quals()?;
                let ty = self.type_spec()?;
                let mut names = Vec::new();
                loop {
                    let n = self.ident()?;
                    let a = self.array_suffix()?;
                    names.push((n, a));
                    if !self.eat(",") {
                        break;
                    }
                }
                self.expect(";")?;
                fields.push((ty, names));
                if self.peek().is_none() {
                    return self.err("unterminated block");
                }
            }
            let instance = if self.at(";") {
                None
            } else {
                let n = self.ident()?;
                let a = self.array_suffix()?;
                Some((n, a))
            };
            self.expect(";")?;
            return Ok(Some(External::Block(BlockDecl {
                _quals: quals,
                name,
                fields,
                instance,
                line,
            })));
        }
        // `layout(...) in;` style default declarations.
        if self.at(";") && (quals.storage.is_some() || !quals.layout.is_empty()) {
            self.pos += 1;
            return Ok(None);
        }
        let ty = self.type_spec()?;
        if self.eat(";") {
            return Ok(Some(External::Var(VarDecl {
                quals,
                ty,
                vars: Vec::new(),
            })));
        }
        let name_line = self.line();
        let name = self.ident()?;
        if self.at("(") {
            if quals.storage.is_some() {
                return self.err("functions cannot have storage qualifiers");
            }
            return self
                .function(ty, name, name_line)
                .map(|f| Some(External::Func(f)));
        }
        let vars = self.declarators(name, name_line)?;
        Ok(Some(External::Var(VarDecl { quals, ty, vars })))
    }

    fn declarators(&mut self, first: String, line: u32) -> PResult<Vec<Declarator>> {
        let mut vars = Vec::new();
        let mut name = first;
        let mut line = line;
        loop {
            let array = self.array_suffix()?;
            let init = if self.eat("=") {
                Some(self.assignment()?)
            } else {
                None
            };
            vars.push(Declarator {
                name,
                array,
                init,
                line,
            });
            if !self.eat(",") {
                break;
            }
            line = self.line();
            name = self.ident()?;
        }
        self.expect(";")?;
        Ok(vars)
    }

    fn function(&mut self, ret: TypeSpec, name: String, line: u32) -> PResult<FuncDecl> {
        self.expect("(")?;
        let mut params = Vec::new();
        if self.at_ident("void") && self.peek_at(1).is_some_and(|t| t.is(")")) {
            self.pos += 1;
        }
        if !self.at(")") {
            loop {
                let mut is_const = false;
                let mut qual = "in";
                loop {
                    if self.eat_ident("const") {
                        is_const = true;
                    } else if self.eat_ident("in") {
                        qual = "in";
                    } else if self.eat_ident("out") {
                        qual = "out";
                    } else if self.eat_ident("inout") {
                        qual = "inout";
                    } else if !self.precision_qualifier() {
                        break;
                    }
                }
                let ty = self.type_spec()?;
                let (pname, array) = if self.peek().and_then(|t| t.ident()).is_some() {
                    let n = self.ident()?;
                    (Some(n), self.array_suffix()?)
                } else {
                    (None, None)
                };
                params.push(Param {
                    qual,
                    is_const,
                    ty,
                    name: pname,
                    array,
                });
                if !self.eat(",") {
                    break;
                }
            }
        }
        self.expect(")")?;
        if self.eat(";") {
            return Ok(FuncDecl {
                ret,
                name,
                params,
                body: None,
                line,
            });
        }
        if !self.at("{") {
            return self.err("expected a function body");
        }
        self.pos += 1;
        self.types.push(HashSet::new());
        let body = self.block_rest();
        self.types.pop();
        Ok(FuncDecl {
            ret,
            name,
            params,
            body: Some(body?),
            line,
        })
    }

    fn block_rest(&mut self) -> PResult<Vec<Stmt>> {
        let mut out = Vec::new();
        while !self.eat("}") {
            if self.peek().is_none() {
                return self.err("unexpected end of file, expected '}'");
            }
            out.push(self.statement()?);
        }
        Ok(out)
    }

    fn statement(&mut self) -> PResult<Stmt> {
        self.enter()?;
        let r = self.statement_inner();
        self.leave();
        r
    }

    fn statement_inner(&mut self) -> PResult<Stmt> {
        let line = self.line();
        let s = |kind| Ok(Stmt { kind, line });
        if self.eat(";") {
            return s(StmtKind::Empty);
        }
        if self.eat("{") {
            self.types.push(HashSet::new());
            let b = self.block_rest();
            self.types.pop();
            return s(StmtKind::Block(b?));
        }
        let Some(id) = self.peek().and_then(|t| t.ident()).map(str::to_string) else {
            let e = self.expr()?;
            self.expect(";")?;
            return s(StmtKind::Expr(e));
        };
        match id.as_str() {
            "if" => {
                self.pos += 1;
                self.expect("(")?;
                let c = self.expr()?;
                self.expect(")")?;
                let t = self.scoped_statement()?;
                let e = if self.eat_ident("else") {
                    Some(Box::new(self.scoped_statement()?))
                } else {
                    None
                };
                s(StmtKind::If(c, Box::new(t), e))
            }
            "for" => {
                self.pos += 1;
                self.expect("(")?;
                self.types.push(HashSet::new());
                let r = (|| {
                    let init = if self.eat(";") {
                        Stmt {
                            kind: StmtKind::Empty,
                            line,
                        }
                    } else if self.at_decl() {
                        self.declaration_stmt()?
                    } else {
                        let e = self.expr()?;
                        self.expect(";")?;
                        Stmt {
                            kind: StmtKind::Expr(e),
                            line,
                        }
                    };
                    let cond = if self.at(";") {
                        None
                    } else {
                        Some(self.expr()?)
                    };
                    self.expect(";")?;
                    let update = if self.at(")") {
                        None
                    } else {
                        Some(self.expr()?)
                    };
                    self.expect(")")?;
                    let body = self.scoped_statement()?;
                    Ok(StmtKind::For {
                        init: Box::new(init),
                        cond,
                        update,
                        body: Box::new(body),
                    })
                })();
                self.types.pop();
                s(r?)
            }
            "while" => {
                self.pos += 1;
                self.expect("(")?;
                let c = self.expr()?;
                self.expect(")")?;
                let b = self.scoped_statement()?;
                s(StmtKind::While(c, Box::new(b)))
            }
            "do" => {
                self.pos += 1;
                let b = self.scoped_statement()?;
                if !self.eat_ident("while") {
                    return self.err("expected 'while'");
                }
                self.expect("(")?;
                let c = self.expr()?;
                self.expect(")")?;
                self.expect(";")?;
                s(StmtKind::DoWhile(Box::new(b), c))
            }
            "switch" => {
                self.pos += 1;
                self.expect("(")?;
                let c = self.expr()?;
                self.expect(")")?;
                self.expect("{")?;
                self.types.push(HashSet::new());
                let b = self.block_rest();
                self.types.pop();
                s(StmtKind::Switch(c, b?))
            }
            "case" => {
                self.pos += 1;
                let e = self.expr()?;
                self.expect(":")?;
                s(StmtKind::Case(e))
            }
            "default" => {
                self.pos += 1;
                self.expect(":")?;
                s(StmtKind::Default)
            }
            "break" => {
                self.pos += 1;
                self.expect(";")?;
                s(StmtKind::Break)
            }
            "continue" => {
                self.pos += 1;
                self.expect(";")?;
                s(StmtKind::Continue)
            }
            "discard" => {
                self.pos += 1;
                self.expect(";")?;
                s(StmtKind::Discard)
            }
            "return" => {
                self.pos += 1;
                let e = if self.at(";") {
                    None
                } else {
                    Some(self.expr()?)
                };
                self.expect(";")?;
                s(StmtKind::Return(e))
            }
            "precision" => {
                self.pos += 1;
                self.precision_qualifier();
                self.type_spec()?;
                self.expect(";")?;
                s(StmtKind::Empty)
            }
            _ if self.at_decl() => self.declaration_stmt(),
            _ => {
                let e = self.expr()?;
                self.expect(";")?;
                s(StmtKind::Expr(e))
            }
        }
    }

    /// A sub-statement of if/for/while: gets its own scope.
    fn scoped_statement(&mut self) -> PResult<Stmt> {
        self.types.push(HashSet::new());
        let r = self.statement();
        self.types.pop();
        r
    }

    fn declaration_stmt(&mut self) -> PResult<Stmt> {
        let line = self.line();
        let quals = self.quals()?;
        let ty = self.type_spec()?;
        if self.eat(";") {
            return Ok(Stmt {
                kind: StmtKind::Decl(VarDecl {
                    quals,
                    ty,
                    vars: Vec::new(),
                }),
                line,
            });
        }
        let nl = self.line();
        let name = self.ident()?;
        let vars = self.declarators(name, nl)?;
        Ok(Stmt {
            kind: StmtKind::Decl(VarDecl { quals, ty, vars }),
            line,
        })
    }

    // ---- expressions ----

    pub(crate) fn expr(&mut self) -> PResult<Expr> {
        let mut e = self.assignment()?;
        while self.at(",") {
            let line = self.line();
            self.pos += 1;
            let r = self.assignment()?;
            e = Expr {
                kind: ExprKind::Comma(Box::new(e), Box::new(r)),
                line,
            };
        }
        Ok(e)
    }

    fn assignment(&mut self) -> PResult<Expr> {
        self.enter()?;
        let r = self.assignment_inner();
        self.leave();
        r
    }

    fn assignment_inner(&mut self) -> PResult<Expr> {
        let lhs = self.ternary()?;
        let op = match self.peek().map(|t| &t.tok) {
            Some(Tok::Punct(p))
                if matches!(
                    *p,
                    "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "<<=" | ">>=" | "&=" | "|=" | "^="
                ) =>
            {
                *p
            }
            _ => return Ok(lhs),
        };
        let line = self.line();
        self.pos += 1;
        let rhs = self.assignment()?;
        Ok(Expr {
            kind: ExprKind::Assign(op, Box::new(lhs), Box::new(rhs)),
            line,
        })
    }

    fn ternary(&mut self) -> PResult<Expr> {
        let c = self.binary(0)?;
        if !self.at("?") {
            return Ok(c);
        }
        let line = self.line();
        self.pos += 1;
        let a = self.expr()?;
        self.expect(":")?;
        let b = self.assignment()?;
        Ok(Expr {
            kind: ExprKind::Ternary(Box::new(c), Box::new(a), Box::new(b)),
            line,
        })
    }

    fn binary(&mut self, min_prec: u8) -> PResult<Expr> {
        let mut lhs = self.unary()?;
        loop {
            let Some(Token {
                tok: Tok::Punct(op),
                line,
            }) = self.peek().cloned()
            else {
                break;
            };
            let prec = match op {
                "||" => 1,
                "^^" => 2,
                "&&" => 3,
                "|" => 4,
                "^" => 5,
                "&" => 6,
                "==" | "!=" => 7,
                "<" | ">" | "<=" | ">=" => 8,
                "<<" | ">>" => 9,
                "+" | "-" => 10,
                "*" | "/" | "%" => 11,
                _ => break,
            };
            if prec < min_prec {
                break;
            }
            self.pos += 1;
            self.enter()?;
            let rhs = self.binary(prec + 1);
            self.leave();
            lhs = Expr {
                kind: ExprKind::Binary(op, Box::new(lhs), Box::new(rhs?)),
                line,
            };
        }
        Ok(lhs)
    }

    fn unary(&mut self) -> PResult<Expr> {
        let line = self.line();
        let op = match self.peek().map(|t| &t.tok) {
            Some(Tok::Punct(p)) if matches!(*p, "+" | "-" | "!" | "~" | "++" | "--") => *p,
            _ => return self.postfix(),
        };
        self.pos += 1;
        self.enter()?;
        let e = self.unary();
        self.leave();
        let e = Box::new(e?);
        Ok(Expr {
            kind: match op {
                "++" => ExprKind::IncDec {
                    inc: true,
                    post: false,
                    e,
                },
                "--" => ExprKind::IncDec {
                    inc: false,
                    post: false,
                    e,
                },
                _ => ExprKind::Unary(op, e),
            },
            line,
        })
    }

    fn postfix(&mut self) -> PResult<Expr> {
        let mut e = self.primary()?;
        loop {
            let line = self.line();
            if self.eat("[") {
                let i = self.expr()?;
                self.expect("]")?;
                e = Expr {
                    kind: ExprKind::Index(Box::new(e), Box::new(i)),
                    line,
                };
            } else if self.eat(".") {
                let name = self.ident_any()?;
                if self.eat("(") {
                    let args = self.call_args()?;
                    e = Expr {
                        kind: ExprKind::Method(Box::new(e), name, args),
                        line,
                    };
                } else {
                    e = Expr {
                        kind: ExprKind::Field(Box::new(e), name),
                        line,
                    };
                }
            } else if self.eat("++") {
                e = Expr {
                    kind: ExprKind::IncDec {
                        inc: true,
                        post: true,
                        e: Box::new(e),
                    },
                    line,
                };
            } else if self.eat("--") {
                e = Expr {
                    kind: ExprKind::IncDec {
                        inc: false,
                        post: true,
                        e: Box::new(e),
                    },
                    line,
                };
            } else {
                break;
            }
        }
        Ok(e)
    }

    fn call_args(&mut self) -> PResult<Vec<Expr>> {
        let mut args = Vec::new();
        if self.at_ident("void") && self.peek_at(1).is_some_and(|t| t.is(")")) {
            self.pos += 1;
        }
        if self.eat(")") {
            return Ok(args);
        }
        loop {
            args.push(self.assignment()?);
            if !self.eat(",") {
                break;
            }
        }
        self.expect(")")?;
        Ok(args)
    }

    fn primary(&mut self) -> PResult<Expr> {
        let line = self.line();
        let Some(t) = self.peek().cloned() else {
            return self.err("unexpected end of file");
        };
        let e = |kind| Ok(Expr { kind, line });
        match t.tok {
            Tok::Int(s) => {
                self.pos += 1;
                e(ExprKind::Int(s))
            }
            Tok::Float(s) => {
                self.pos += 1;
                e(ExprKind::Float(s))
            }
            Tok::Punct("(") => {
                self.pos += 1;
                self.enter()?;
                let x = self.expr();
                self.leave();
                let x = x?;
                self.expect(")")?;
                Ok(x)
            }
            Tok::Ident(id) => {
                if id == "true" || id == "false" {
                    self.pos += 1;
                    return e(ExprKind::Bool(id == "true"));
                }
                if self.is_type_name(&id) {
                    // Constructor, possibly an array constructor `T[n](…)`.
                    let ty = self.type_spec()?;
                    self.expect("(")?;
                    let args = self.call_args()?;
                    return e(ExprKind::Call {
                        name: id,
                        ctor: Some(ty),
                        args,
                    });
                }
                if RESERVED.contains(&id.as_str()) {
                    return self.err("reserved word");
                }
                self.pos += 1;
                if self.eat("(") {
                    let args = self.call_args()?;
                    return e(ExprKind::Call {
                        name: id,
                        ctor: None,
                        args,
                    });
                }
                e(ExprKind::Ident(id))
            }
            _ => self.err("expected an expression"),
        }
    }
}
