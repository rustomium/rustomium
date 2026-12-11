//! Scope analysis.
//!
//! A pre-pass over the AST that builds the tree of scopes
//! ([§9.1 Environment Records](https://tc39.es/ecma262/#sec-environment-records)),
//! hoists declarations (`var`, functions, `let`/`const`/`class`, parameters,
//! Annex B.3.2 block functions), resolves every identifier reference and
//! decides where each binding lives:
//!
//! * bindings referenced only from their own function stay in **registers**;
//! * bindings captured by an inner closure live in a heap **environment**
//!   slot;
//! * scopes that contain a direct `eval` or a `with` statement (transitively)
//!   are pessimized: all their bindings and those of every enclosing scope
//!   live in environments, with names, so dynamic lookups can find them.
//!
//! The compiler queries the result by [`ScopeKey`] while it walks the AST
//! again, so both passes agree on which nodes create scopes.

use crate::hash::{FastHashMap as HashMap, FastHashSet as HashSet};

use oxide_js_parser::ast::{
    ArrayElement, Ast, ClassElement, ClassId, ExportDecl, ExprId, ExprKind, ForHead, ForInit,
    FuncId, FunctionBody, FunctionKind, ImportSpecifier, MemberProp, ObjectMember, PatId, PatKind,
    PropKey, StmtId, StmtKind, VarKind,
};
use oxide_js_parser::atom::Atom;

use crate::code::BindKind;

/// Name of a binding.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum BindName {
    /// An identifier.
    Atom(Atom),
    /// A function's `this` binding.
    This,
    /// A function's `new.target`.
    NewTarget,
    /// The active function object (home object / super constructor lookups).
    Func,
    /// A private name `#x`.
    Private(Atom),
    /// A compiler-internal binding (computed class field keys).
    Hidden(u32),
}

/// Identifies the AST node that creates a scope.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ScopeKey {
    /// The top level (script, module or eval code).
    Program,
    /// A function's parameter (and, without parameter expressions, body) scope.
    FuncParams(FuncId),
    /// A function's separate body scope (only with parameter expressions).
    FuncBody(FuncId),
    /// A block statement with lexical declarations.
    Block(StmtId),
    /// The lexical head of a `for`/`for-in`/`for-of`.
    ForHead(StmtId),
    /// A `switch` case block.
    Switch(StmtId),
    /// A `catch` parameter scope (keyed by the `try` statement).
    Catch(StmtId),
    /// A class scope (inner name, private names, hidden keys).
    Class(ClassId),
    /// A `with` object environment.
    With(StmtId),
    /// The synthetic field-initializer function of a class (`true` = static).
    FieldInit(ClassId, bool),
    /// A class static block's variable scope.
    StaticBlock(ClassId, u32),
}

/// What kind of scope.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ScopeType {
    /// Script top level (bindings are global).
    Script,
    /// Module top level.
    Module,
    /// Eval code top level.
    Eval,
    /// Function parameters (closure boundary).
    Function,
    /// Function body with separate var environment.
    FuncBody,
    /// Block-like scope.
    Block,
    /// Class scope.
    Class,
    /// `with` object environment.
    With,
    /// Synthetic class initializer function (closure boundary).
    FieldInit,
}

/// One binding of a scope.
#[derive(Clone, Debug)]
pub struct Binding {
    /// Name.
    pub name: BindName,
    /// Kind.
    pub kind: BindKind,
    /// Referenced from an inner closure (or pessimized).
    pub captured: bool,
    /// Environment slot when captured, else `u32::MAX`.
    pub slot: u32,
}

/// `arguments` object needs of a function.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ArgumentsKind {
    /// Not needed.
    #[default]
    None,
    /// Mapped (sloppy, simple parameters).
    Mapped,
    /// Unmapped.
    Unmapped,
}

/// A scope.
#[derive(Clone, Debug)]
pub struct Scope {
    /// Creating node.
    pub key: ScopeKey,
    /// Kind.
    pub ty: ScopeType,
    /// Enclosing scope.
    pub parent: Option<u32>,
    /// Bindings.
    pub bindings: Vec<Binding>,
    /// Contains `eval`/`with`: all bindings live in the environment.
    pub force_env: bool,
    /// Function boundary.
    pub is_closure: bool,
    /// Provides `this`/`new.target`/`%fn` (non-arrow functions, initializers).
    pub provides_this: bool,
    /// Target of `var` declarations.
    pub is_var_scope: bool,
    /// Non-strict direct eval may add `var` bindings here at runtime.
    pub sloppy_eval: bool,
    /// Needs a runtime environment.
    pub needs_env: bool,
    /// Strict mode code.
    pub strict: bool,
    /// `arguments` object (function scopes).
    pub arguments: ArgumentsKind,
    /// The function body contains a direct eval (function scopes).
    pub has_eval: bool,
    /// The `arguments` object is not created (function scopes; `Some(mapped)`):
    /// every use of it is `arguments.length`, a read `arguments[k]` or
    /// `f.apply(x, arguments)` in this function's own code, which the
    /// compiler emits as `LdaArgc`, `GetArgKeyed` and `CallApplyArgs` on the
    /// frame's arguments (see [`elide_arguments`]).
    pub args_elided: Option<bool>,
    /// Some use of `arguments` needs the object (see [`elide_arguments`]).
    args_heavy: bool,
    /// Kinds of light uses of `arguments` seen (`ARGS_*`).
    args_light: u8,
    /// Number of formal parameters (function scopes).
    nparams: u32,
    /// Binding `arguments` is blocked by a parameter/function/lexical name.
    args_blocked: bool,
    /// Simple parameter list (function scopes).
    simple_params: bool,
    /// Binding index by name, kept once a scope has more than
    /// [`INDEX_MIN_BINDINGS`] bindings (minified bundles declare thousands
    /// of names in one function scope, and every reference walks the scope
    /// chain).
    index: HashMap<BindName, u32>,
}

/// Bindings a scope holds before [`Scope::find`] uses a hash index.
const INDEX_MIN_BINDINGS: usize = 12;

impl Scope {
    /// Index of the binding named `name`.
    pub fn find(&self, name: BindName) -> Option<usize> {
        if self.bindings.len() > INDEX_MIN_BINDINGS {
            return self.index.get(&name).map(|&i| i as usize);
        }
        self.bindings.iter().position(|b| b.name == name)
    }

    /// Appends a binding (the only way bindings are added, so the index
    /// stays in sync).
    fn push_binding(&mut self, b: Binding) -> usize {
        let i = self.bindings.len();
        self.bindings.push(b);
        if self.bindings.len() > INDEX_MIN_BINDINGS {
            if self.index.is_empty() {
                self.index = self
                    .bindings
                    .iter()
                    .enumerate()
                    .map(|(i, b)| (b.name, i as u32))
                    .collect();
            } else {
                self.index.insert(self.bindings[i].name, i as u32);
            }
        }
        i
    }

    /// Number of environment slots.
    pub fn env_slots(&self) -> usize {
        self.bindings.iter().filter(|b| b.slot != u32::MAX).count()
    }
}

/// The result of scope analysis.
#[derive(Debug, Default)]
pub struct Resolution {
    /// All scopes.
    pub scopes: Vec<Scope>,
    /// Scope of each scope-creating node.
    pub by_key: HashMap<ScopeKey, u32>,
    /// Block-level function declarations hoisted by Annex B.3.2.1.
    pub annex_b: HashSet<FuncId>,
    /// Names of hoisted Annex B functions at the top level (scripts/eval).
    pub annex_b_names: Vec<Atom>,
    /// Hidden binding index of each computed class field key.
    pub hidden_keys: HashMap<(ClassId, u32), u32>,
    /// Top-level functions whose bodies are not analysed yet (with the
    /// name of a named function expression), see [`resolve_deferring`].
    pub deferred: HashMap<FuncId, Option<Atom>>,
}

impl Resolution {
    /// The scope created by `key`, if any.
    pub fn scope(&self, key: ScopeKey) -> Option<u32> {
        self.by_key.get(&key).copied()
    }
}

/// What the top level is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TopLevel {
    /// Classic script.
    Script,
    /// Module.
    Module,
    /// Eval code (strictness of the eval code itself).
    Eval {
        /// Strict eval code.
        strict: bool,
    },
}

// ------------------------------------------------------- declaration helpers

/// `BoundNames` of a pattern.
pub fn bound_names(ast: &Ast, pat: PatId, out: &mut Vec<Atom>) {
    let mut stack = vec![pat];
    while let Some(p) = stack.pop() {
        match &ast[p].kind {
            PatKind::Ident(a) => out.push(*a),
            PatKind::Expr(_) => {}
            PatKind::Array { elements, rest } => {
                stack.extend(rest.iter().copied());
                stack.extend(elements.iter().rev().flatten().copied());
            }
            PatKind::Object { properties, rest } => {
                stack.extend(rest.iter().copied());
                stack.extend(properties.iter().rev().map(|p| p.value));
            }
            PatKind::Assign { target, .. } => stack.push(*target),
        }
    }
}

/// `ContainsExpression` of a binding pattern.
pub fn contains_expression(ast: &Ast, pat: PatId) -> bool {
    match &ast[pat].kind {
        PatKind::Ident(_) => false,
        PatKind::Expr(_) | PatKind::Assign { .. } => true,
        PatKind::Array { elements, rest } => {
            elements
                .iter()
                .flatten()
                .any(|&p| contains_expression(ast, p))
                || rest.is_some_and(|r| contains_expression(ast, r))
        }
        PatKind::Object { properties, rest } => {
            properties
                .iter()
                .any(|p| matches!(p.key, PropKey::Computed(_)) || contains_expression(ast, p.value))
                || rest.is_some_and(|r| contains_expression(ast, r))
        }
    }
}

/// `VarDeclaredNames` of a statement (not descending into functions;
/// top-level function declarations are not included).
pub fn var_names(ast: &Ast, stmt: StmtId, out: &mut Vec<Atom>) {
    let mut stack = vec![stmt];
    while let Some(s) = stack.pop() {
        match &ast[s].kind {
            StmtKind::Var(d) if d.kind == VarKind::Var => {
                for decl in &d.declarations {
                    bound_names(ast, decl.target, out);
                }
            }
            StmtKind::Block(b) => stack.extend(b.iter().rev()),
            StmtKind::If {
                consequent,
                alternate,
                ..
            } => {
                stack.extend(alternate.iter());
                stack.push(*consequent);
            }
            StmtKind::For { init, body, .. } => {
                stack.push(*body);
                if let Some(ForInit::Var(d)) = init
                    && d.kind == VarKind::Var
                {
                    for decl in &d.declarations {
                        bound_names(ast, decl.target, out);
                    }
                }
            }
            StmtKind::ForIn { left, body, .. } | StmtKind::ForOf { left, body, .. } => {
                stack.push(*body);
                if let ForHead::Var(d) = left
                    && d.kind == VarKind::Var
                {
                    for decl in &d.declarations {
                        bound_names(ast, decl.target, out);
                    }
                }
            }
            StmtKind::While { body, .. }
            | StmtKind::DoWhile { body, .. }
            | StmtKind::Labeled { body, .. }
            | StmtKind::With { body, .. } => stack.push(*body),
            StmtKind::Try {
                block,
                handler,
                finalizer,
            } => {
                stack.extend(finalizer.iter());
                if let Some(h) = handler {
                    stack.push(h.body);
                }
                stack.push(*block);
            }
            StmtKind::Switch { cases, .. } => {
                for c in cases.iter().rev() {
                    stack.extend(c.body.iter().rev());
                }
            }
            StmtKind::Export(ExportDecl::Declaration(d)) => stack.push(*d),
            _ => {}
        }
    }
}

/// A lexically scoped declaration.
#[derive(Clone, Copy, Debug)]
pub struct LexDecl {
    /// Name.
    pub name: Atom,
    /// Kind.
    pub kind: BindKind,
    /// The function, for function declarations.
    pub func: Option<FuncId>,
}

fn unwrap_labels(ast: &Ast, mut s: StmtId) -> StmtId {
    while let StmtKind::Labeled { body, .. } = &ast[s].kind {
        s = *body;
    }
    s
}

/// `LexicallyScopedDeclarations` of a statement list. With `top_level`,
/// function declarations are skipped (they are var-scoped there).
pub fn lexical_decls(ast: &Ast, stmts: &[StmtId], top_level: bool, out: &mut Vec<LexDecl>) {
    for &s in stmts {
        let s = match &ast[s].kind {
            StmtKind::Export(ExportDecl::Declaration(d)) => *d,
            StmtKind::Export(ExportDecl::DefaultClass(c)) => {
                let name = ast[*c].name.map_or(Atom::STAR_DEFAULT, |n| n.name);
                out.push(LexDecl {
                    name,
                    kind: BindKind::Class,
                    func: None,
                });
                continue;
            }
            StmtKind::Export(ExportDecl::DefaultExpr(_)) => {
                out.push(LexDecl {
                    name: Atom::STAR_DEFAULT,
                    kind: BindKind::Const,
                    func: None,
                });
                continue;
            }
            _ => s,
        };
        let s = unwrap_labels(ast, s);
        match &ast[s].kind {
            StmtKind::Var(d) if d.kind != VarKind::Var => {
                let kind = if d.kind == VarKind::Let {
                    BindKind::Let
                } else {
                    BindKind::Const
                };
                let mut names = Vec::new();
                for decl in &d.declarations {
                    bound_names(ast, decl.target, &mut names);
                }
                out.extend(names.into_iter().map(|name| LexDecl {
                    name,
                    kind,
                    func: None,
                }));
            }
            StmtKind::Class(c) => {
                if let Some(n) = ast[*c].name {
                    out.push(LexDecl {
                        name: n.name,
                        kind: BindKind::Class,
                        func: None,
                    });
                }
            }
            StmtKind::Function(f) if !top_level => {
                if let Some(n) = ast[*f].name {
                    out.push(LexDecl {
                        name: n.name,
                        kind: BindKind::Function,
                        func: Some(*f),
                    });
                }
            }
            _ => {}
        }
    }
}

/// Function declarations at the top level of a function body or script
/// (`TopLevelVarScopedDeclarations` functions), in source order.
pub fn top_level_functions(ast: &Ast, stmts: &[StmtId], out: &mut Vec<FuncId>) {
    for &s in stmts {
        let s = match &ast[s].kind {
            StmtKind::Export(ExportDecl::Declaration(d)) => *d,
            _ => s,
        };
        let s = unwrap_labels(ast, s);
        if let StmtKind::Function(f) = &ast[s].kind {
            out.push(*f);
        }
    }
}

/// Finds Annex B.3.2 block-level function declarations that are also
/// var-scoped: for each, replacing it by `var F` must not cause an early
/// error, and `F` must not be in `blocked` (parameter names).
fn annex_b_functions(
    ast: &Ast,
    body: &[StmtId],
    top_lexicals: &[Atom],
    blocked: &[Atom],
    out: &mut Vec<FuncId>,
) {
    // Stack of the lexical names of enclosing blocks.
    fn walk(ast: &Ast, s: StmtId, enclosing: &mut Vec<Vec<Atom>>, out: &mut Vec<FuncId>) {
        match &ast[s].kind {
            StmtKind::Block(stmts) => walk_list(ast, stmts, enclosing, out),
            StmtKind::If {
                consequent,
                alternate,
                ..
            } => {
                for &b in std::iter::once(consequent).chain(alternate.iter()) {
                    if let StmtKind::Function(f) = &ast[b].kind {
                        // `if (x) function f(){}` behaves like a block.
                        check(ast, *f, enclosing, out);
                    } else {
                        walk(ast, b, enclosing, out);
                    }
                }
            }
            StmtKind::For { body, init, .. } => {
                let mut names = Vec::new();
                if let Some(ForInit::Var(d)) = init
                    && d.kind != VarKind::Var
                {
                    for decl in &d.declarations {
                        bound_names(ast, decl.target, &mut names);
                    }
                }
                enclosing.push(names);
                walk(ast, *body, enclosing, out);
                enclosing.pop();
            }
            StmtKind::ForIn { left, body, .. } | StmtKind::ForOf { left, body, .. } => {
                let mut names = Vec::new();
                if let ForHead::Var(d) = left
                    && d.kind != VarKind::Var
                {
                    for decl in &d.declarations {
                        bound_names(ast, decl.target, &mut names);
                    }
                }
                enclosing.push(names);
                walk(ast, *body, enclosing, out);
                enclosing.pop();
            }
            StmtKind::While { body, .. }
            | StmtKind::DoWhile { body, .. }
            | StmtKind::Labeled { body, .. }
            | StmtKind::With { body, .. } => walk(ast, *body, enclosing, out),
            StmtKind::Try {
                block,
                handler,
                finalizer,
            } => {
                walk(ast, *block, enclosing, out);
                if let Some(h) = handler {
                    let mut names = Vec::new();
                    if let Some(p) = h.param
                        && !matches!(ast[p].kind, PatKind::Ident(_))
                    {
                        bound_names(ast, p, &mut names);
                    }
                    enclosing.push(names);
                    walk(ast, h.body, enclosing, out);
                    enclosing.pop();
                }
                if let Some(f) = finalizer {
                    walk(ast, *f, enclosing, out);
                }
            }
            StmtKind::Switch { cases, .. } => {
                let all: Vec<StmtId> = cases.iter().flat_map(|c| c.body.iter().copied()).collect();
                walk_list(ast, &all, enclosing, out);
            }
            _ => {}
        }
    }

    fn walk_list(
        ast: &Ast,
        stmts: &[StmtId],
        enclosing: &mut Vec<Vec<Atom>>,
        out: &mut Vec<FuncId>,
    ) {
        let mut decls = Vec::new();
        lexical_decls(ast, stmts, false, &mut decls);
        // Names declared by let/const/class in this block conflict with a
        // hoisted `var` of a nested function; this block's own functions
        // are checked against enclosing blocks only.
        let funcs: Vec<FuncId> = decls.iter().filter_map(|d| d.func).collect();
        for &f in &funcs {
            let name = ast[f].name.map(|n| n.name);
            let conflict_here = decls
                .iter()
                .any(|d| d.func.is_none() && Some(d.name) == name);
            if !conflict_here && !ast[f].is_async && !ast[f].is_generator {
                check(ast, f, enclosing, out);
            }
        }
        enclosing.push(decls.iter().map(|d| d.name).collect());
        for &s in stmts {
            walk(ast, s, enclosing, out);
        }
        enclosing.pop();
    }

    fn check(ast: &Ast, f: FuncId, enclosing: &[Vec<Atom>], out: &mut Vec<FuncId>) {
        let Some(name) = ast[f].name.map(|n| n.name) else {
            return;
        };
        if enclosing.iter().any(|names| names.contains(&name)) {
            return;
        }
        out.push(f);
    }

    let mut enclosing = vec![top_lexicals.to_vec(), blocked.to_vec()];
    for &s in body {
        walk(ast, s, &mut enclosing, out);
    }
}

// ------------------------------------------------------------------ resolver

/// Runs scope analysis on a program.
/// A light use of `arguments`: `arguments.length`.
pub(crate) const ARGS_LENGTH: u8 = 1;
/// A light use of `arguments`: a read `arguments[k]`.
pub(crate) const ARGS_INDEX: u8 = 2;
/// A light use of `arguments`: `f.apply(x, arguments)`.
pub(crate) const ARGS_APPLY: u8 = 4;

/// If `e` is `arguments.length` or `arguments[k]` (no `?.`), which light
/// use it is (`ARGS_LENGTH` or `ARGS_INDEX`). Whether it is only read is up
/// to the caller: the resolver treats such a member as a write target,
/// callee, tag or `delete` operand as a heavy use.
pub(crate) fn arguments_member(ast: &Ast, e: ExprId) -> Option<u8> {
    let ExprKind::Member {
        object,
        property,
        optional: false,
    } = &ast[e].kind
    else {
        return None;
    };
    if !matches!(ast[*object].kind, ExprKind::Ident(Atom::ARGUMENTS)) {
        return None;
    }
    match property {
        MemberProp::Name(n) if n.name == Atom::LENGTH => Some(ARGS_LENGTH),
        MemberProp::Computed(_) => Some(ARGS_INDEX),
        _ => None,
    }
}

/// If a call (not `?.(`) with callee `callee` and `args` is
/// `x.apply(t, arguments)`, the expressions `x` and `t`.
pub(crate) fn apply_arguments(
    ast: &Ast,
    callee: ExprId,
    args: &[oxide_js_parser::ast::Argument],
    optional: bool,
) -> Option<(ExprId, ExprId)> {
    use oxide_js_parser::ast::Argument;
    if optional {
        return None;
    }
    let ExprKind::Member {
        object,
        property: MemberProp::Name(n),
        optional: false,
    } = &ast[callee].kind
    else {
        return None;
    };
    if n.name != Atom::APPLY {
        return None;
    }
    match args {
        [Argument::Expr(t), Argument::Expr(a)]
            if matches!(ast[*a].kind, ExprKind::Ident(Atom::ARGUMENTS)) =>
        {
            Some((*object, *t))
        }
        _ => None,
    }
}

/// Whether a function scope's `arguments` object can be left out
/// (design-js-perf-plan.md V6): it is needed (`arguments != None`), every
/// use is light and in the function's own code (not from an arrow function
/// or other closure inside it), there is no direct `eval` or `with` that
/// could reach the binding by name, the function is not a generator or
/// async function (its frame's arguments must stay readable across
/// suspensions), and, for a mapped object, the uses cannot see the
/// mapping: only `arguments.length`, or no formal parameters to map.
fn elide_arguments(scope: &Scope) -> Option<bool> {
    if scope.arguments == ArgumentsKind::None
        || scope.args_heavy
        || scope.args_light == 0
        || scope.force_env
        || scope.has_eval
        || scope.sloppy_eval
        || std::env::var_os("OXJS_ARGS_ELIDE").is_some_and(|v| v == "0")
    {
        return None;
    }
    let mapped = scope.arguments == ArgumentsKind::Mapped;
    if mapped && scope.args_light != ARGS_LENGTH && scope.nparams != 0 {
        return None;
    }
    Some(mapped)
}

pub fn resolve(
    ast: &Ast,
    body: &[StmtId],
    top: TopLevel,
    strict: bool,
    extra_functions: &[FuncId],
) -> Resolution {
    resolve_with(ast, body, top, strict, extra_functions, false)
}

/// [`resolve`] for code whose functions are compiled lazily: the bodies of
/// functions directly at the top level of a script or eval code are left
/// out (listed in [`Resolution::deferred`]) and analysed by
/// [`resolve_deferred`] before the function is first compiled, so a
/// function that never runs costs no scope analysis. Bundles and the
/// `eval`ed code of some libraries define large functions that are never
/// called.
///
/// Deferring is exact only while the top-level scope has no bindings
/// (global bindings of scripts and sloppy indirect evals are resolved by
/// name at run time): then nothing a function body does (references,
/// `eval`, `arguments`) can change the analysis of the code around it.
/// Otherwise every deferred function is analysed right away.
pub fn resolve_deferring(ast: &Ast, body: &[StmtId], top: TopLevel, strict: bool) -> Resolution {
    let defer = matches!(top, TopLevel::Script | TopLevel::Eval { .. });
    resolve_with(ast, body, top, strict, &[], defer)
}

/// Analyses the body of `func` if [`resolve_deferring`] deferred it
/// (no-op otherwise). The result is the same as if it had been analysed
/// with the rest of the program.
pub fn resolve_deferred(ast: &Ast, res: &mut Resolution, func: FuncId) {
    let Some(name) = res.deferred.remove(&func) else {
        return;
    };
    let mut r = Resolver {
        ast,
        res: std::mem::take(res),
        current: 0,
        defer: false,
    };
    let start = r.res.scopes.len();
    r.function(func, name);
    r.finish_from(start);
    *res = r.res;
}

fn resolve_with(
    ast: &Ast,
    body: &[StmtId],
    top: TopLevel,
    strict: bool,
    extra_functions: &[FuncId],
    defer: bool,
) -> Resolution {
    let mut r = Resolver {
        ast,
        res: Resolution::default(),
        current: 0,
        defer: false,
    };
    let ty = match top {
        TopLevel::Script => ScopeType::Script,
        TopLevel::Module => ScopeType::Module,
        TopLevel::Eval { .. } => ScopeType::Eval,
    };
    let root = r.push_scope(ScopeKey::Program, ty, strict);
    {
        let s = &mut r.res.scopes[root as usize];
        s.is_var_scope = true;
        s.provides_this = false;
    }
    match top {
        TopLevel::Script => {
            // Global bindings are resolved dynamically by name; only
            // Annex B functions need to be known.
            if !strict {
                let mut lex = Vec::new();
                lexical_decls(ast, body, true, &mut lex);
                let lex: Vec<Atom> = lex.iter().map(|d| d.name).collect();
                let mut fs = Vec::new();
                annex_b_functions(ast, body, &lex, &[], &mut fs);
                for f in fs {
                    r.res.annex_b.insert(f);
                    if let Some(n) = ast[f].name {
                        r.res.annex_b_names.push(n.name);
                    }
                }
            }
        }
        TopLevel::Module => {
            r.res.scopes[root as usize].force_env = true;
            let mut names = Vec::new();
            for &s in body {
                var_names(ast, s, &mut names);
            }
            let mut fs = Vec::new();
            top_level_functions(ast, body, &mut fs);
            for f in fs {
                if let Some(n) = ast[f].name {
                    names.push(n.name);
                }
            }
            for n in names {
                r.declare(root, BindName::Atom(n), BindKind::Var);
            }
            // Default-exported anonymous functions bind `*default*`.
            for &s in body {
                if let StmtKind::Export(ExportDecl::DefaultFunction(f)) = &ast[s].kind {
                    let n = ast[*f].name.map_or(Atom::STAR_DEFAULT, |n| n.name);
                    r.declare(root, BindName::Atom(n), BindKind::Var);
                }
                if let StmtKind::Import(imp) = &ast[s].kind {
                    for spec in &imp.specifiers {
                        let (local, kind) = match spec {
                            ImportSpecifier::Default(l) => (l.name, BindKind::Import),
                            ImportSpecifier::Named { local, .. } => (local.name, BindKind::Import),
                            ImportSpecifier::Namespace(l) => (l.name, BindKind::Const),
                        };
                        r.declare(root, BindName::Atom(local), kind);
                    }
                }
            }
            let mut lex = Vec::new();
            lexical_decls(ast, body, true, &mut lex);
            for d in lex {
                r.declare(root, BindName::Atom(d.name), d.kind);
            }
        }
        TopLevel::Eval {
            strict: eval_strict,
        } => {
            let mut lex = Vec::new();
            lexical_decls(ast, body, true, &mut lex);
            for d in &lex {
                r.declare(root, BindName::Atom(d.name), d.kind);
            }
            if eval_strict {
                let mut names = Vec::new();
                for &s in body {
                    var_names(ast, s, &mut names);
                }
                let mut fs = Vec::new();
                top_level_functions(ast, body, &mut fs);
                for f in fs {
                    if let Some(n) = ast[f].name {
                        names.push(n.name);
                    }
                }
                for n in names {
                    r.declare(root, BindName::Atom(n), BindKind::Var);
                }
            } else {
                r.res.scopes[root as usize].is_var_scope = false;
                let lex: Vec<Atom> = lex.iter().map(|d| d.name).collect();
                let mut fs = Vec::new();
                annex_b_functions(ast, body, &lex, &[], &mut fs);
                for f in fs {
                    r.res.annex_b.insert(f);
                    if let Some(n) = ast[f].name {
                        r.res.annex_b_names.push(n.name);
                    }
                }
            }
        }
    }
    r.defer = defer;
    for &s in body {
        r.stmt(s);
    }
    r.defer = false;
    if !r.res.deferred.is_empty() && !r.res.scopes[root as usize].bindings.is_empty() {
        // Not exact with top-level bindings (see `resolve_deferring`).
        let mut fs: Vec<FuncId> = r.res.deferred.keys().copied().collect();
        fs.sort_unstable();
        for f in fs {
            if let Some(name) = r.res.deferred.remove(&f) {
                r.current = root;
                r.function(f, name);
            }
        }
        r.current = root;
    }
    for &f in extra_functions {
        r.function(f, None);
    }
    r.finish_from(0);
    r.res
}

struct Resolver<'a> {
    ast: &'a Ast,
    res: Resolution,
    current: u32,
    /// Defer the bodies of functions met at the top level (see
    /// [`resolve_deferring`]).
    defer: bool,
}

impl Resolver<'_> {
    fn push_scope(&mut self, key: ScopeKey, ty: ScopeType, strict: bool) -> u32 {
        let id = self.res.scopes.len() as u32;
        let parent = if self.res.scopes.is_empty() {
            None
        } else {
            Some(self.current)
        };
        self.res.scopes.push(Scope {
            key,
            ty,
            parent,
            bindings: Vec::new(),
            force_env: false,
            is_closure: matches!(ty, ScopeType::Function | ScopeType::FieldInit),
            provides_this: ty == ScopeType::FieldInit,
            is_var_scope: matches!(ty, ScopeType::FieldInit),
            sloppy_eval: false,
            needs_env: false,
            strict,
            arguments: ArgumentsKind::None,
            has_eval: false,
            args_elided: None,
            args_heavy: false,
            args_light: 0,
            nparams: 0,
            args_blocked: false,
            simple_params: true,
            index: HashMap::default(),
        });
        self.res.by_key.insert(key, id);
        self.current = id;
        id
    }

    /// Enters an existing scope (used for class initializer scopes that
    /// are visited once per element).
    fn enter_or_push(&mut self, key: ScopeKey, ty: ScopeType, strict: bool) -> u32 {
        if let Some(&id) = self.res.by_key.get(&key) {
            self.current = id;
            id
        } else {
            self.push_scope(key, ty, strict)
        }
    }

    fn pop_to(&mut self, scope: u32) {
        self.current = scope;
    }

    fn scope(&mut self, id: u32) -> &mut Scope {
        &mut self.res.scopes[id as usize]
    }

    fn strict(&self) -> bool {
        self.res.scopes[self.current as usize].strict
    }

    fn declare(&mut self, scope: u32, name: BindName, kind: BindKind) -> usize {
        let s = self.scope(scope);
        if let Some(i) = s.find(name) {
            // Later function declarations win over vars; lexical kinds stay.
            if kind == BindKind::Function && s.bindings[i].kind == BindKind::Var {
                s.bindings[i].kind = BindKind::Function;
            }
            return i;
        }
        s.push_binding(Binding {
            name,
            kind,
            captured: false,
            slot: u32::MAX,
        })
    }

    /// Resolves an identifier reference from the current scope.
    fn reference(&mut self, name: Atom) {
        self.reference_use(name, 0);
    }

    /// Notes a use of the `arguments` object of function scope `f`: `light`
    /// is its `ARGS_*` kind, 0 for a use that needs the object.
    fn note_arguments(&mut self, f: u32, light: u8) {
        let scope = self.scope(f);
        if light == 0 {
            scope.args_heavy = true;
        } else {
            scope.args_light |= light;
        }
    }

    /// [`Resolver::reference`] with the kind of use (`ARGS_*` for a light
    /// use of `arguments`, 0 otherwise).
    fn reference_use(&mut self, name: Atom, light: u8) {
        let mut s = self.current;
        let mut crossed = false;
        loop {
            let scope = &self.res.scopes[s as usize];
            if let Some(i) = scope.find(BindName::Atom(name)) {
                if name == Atom::ARGUMENTS
                    && scope.bindings[i].kind == BindKind::Var
                    && let Some(f) = self.function_scope_of(s)
                    && !self.res.scopes[f as usize].args_blocked
                {
                    self.need_arguments(f);
                    // `var arguments` declared in a separate body scope is
                    // another binding: never light.
                    let light = if crossed || f != s { 0 } else { light };
                    self.note_arguments(f, light);
                }
                if crossed {
                    self.res.scopes[s as usize].bindings[i].captured = true;
                }
                return;
            }
            if name == Atom::ARGUMENTS
                && scope.ty == ScopeType::Function
                && scope.provides_this
                && !scope.args_blocked
            {
                self.need_arguments(s);
                self.note_arguments(s, if crossed { 0 } else { light });
                if crossed {
                    let i = self.res.scopes[s as usize]
                        .find(BindName::Atom(name))
                        .expect("arguments binding just declared");
                    self.res.scopes[s as usize].bindings[i].captured = true;
                }
                return;
            }
            if scope.is_closure {
                crossed = true;
            }
            match scope.parent {
                Some(p) => s = p,
                None => return,
            }
        }
    }

    /// For a scope that is a function's param or body scope, the param scope.
    fn function_scope_of(&self, s: u32) -> Option<u32> {
        let scope = &self.res.scopes[s as usize];
        match scope.ty {
            ScopeType::Function if scope.provides_this => Some(s),
            ScopeType::FuncBody => {
                let p = scope.parent?;
                let ps = &self.res.scopes[p as usize];
                (ps.ty == ScopeType::Function && ps.provides_this).then_some(p)
            }
            _ => None,
        }
    }

    fn need_arguments(&mut self, f: u32) {
        let scope = self.scope(f);
        if scope.arguments == ArgumentsKind::None {
            scope.arguments = if !scope.strict && scope.simple_params {
                ArgumentsKind::Mapped
            } else {
                ArgumentsKind::Unmapped
            };
        }
        self.declare(f, BindName::Atom(Atom::ARGUMENTS), BindKind::Var);
    }

    /// Resolves `this` / `new.target` / `%fn`.
    fn special(&mut self, name: BindName) {
        let mut s = self.current;
        let mut crossed = false;
        loop {
            let scope = &self.res.scopes[s as usize];
            if scope.provides_this {
                let i = self.declare(s, name, BindKind::Special);
                if crossed {
                    self.res.scopes[s as usize].bindings[i].captured = true;
                }
                return;
            }
            if scope.is_closure {
                crossed = true;
            }
            match scope.parent {
                Some(p) => s = p,
                None => return,
            }
        }
    }

    fn mark_eval(&mut self) {
        let strict = self.strict();
        let mut s = Some(self.current);
        let mut found_this = false;
        let mut found_var = strict;
        while let Some(id) = s {
            let scope = &mut self.res.scopes[id as usize];
            scope.force_env = true;
            if !found_var && scope.is_var_scope {
                scope.sloppy_eval = true;
                found_var = true;
            }
            let provides = scope.provides_this;
            let parent = scope.parent;
            if provides && !found_this {
                found_this = true;
                scope.has_eval = true;
                for n in [BindName::This, BindName::NewTarget, BindName::Func] {
                    self.declare(id, n, BindKind::Special);
                }
                let scope = &self.res.scopes[id as usize];
                if scope.ty == ScopeType::Function && !scope.args_blocked {
                    self.need_arguments(id);
                    self.note_arguments(id, 0);
                }
            }
            s = parent;
        }
    }

    fn mark_with(&mut self) {
        let mut s = Some(self.current);
        while let Some(id) = s {
            let scope = &mut self.res.scopes[id as usize];
            scope.force_env = true;
            s = scope.parent;
        }
    }

    /// Assigns environment slots in the scopes from index `start` on.
    fn finish_from(&mut self, start: usize) {
        for scope in self.res.scopes.iter_mut().skip(start) {
            if let Some(mapped) = elide_arguments(scope) {
                // The `arguments` binding stays (an unused register).
                scope.args_elided = Some(mapped);
                scope.arguments = ArgumentsKind::None;
            }
            if scope.arguments == ArgumentsKind::Mapped {
                // Mapped arguments alias parameter bindings, which must
                // therefore live in the environment.
                for b in &mut scope.bindings {
                    if b.kind == BindKind::Var {
                        b.captured = true;
                    }
                }
            }
            let mut slot = 0;
            for b in &mut scope.bindings {
                if scope.force_env
                    || b.captured
                    || matches!(b.kind, BindKind::Hidden)
                    || scope.ty == ScopeType::Module
                {
                    b.captured = true;
                    b.slot = slot;
                    slot += 1;
                }
            }
            scope.needs_env = slot > 0
                || scope.ty == ScopeType::With
                || scope.ty == ScopeType::Eval
                || (scope.sloppy_eval && scope.ty != ScopeType::Script)
                || scope.ty == ScopeType::Module;
        }
    }

    // ------------------------------------------------------------- walking

    fn function(&mut self, fid: FuncId, expr_name: Option<Atom>) {
        if self.defer && self.current == 0 {
            self.res.deferred.insert(fid, expr_name);
            return;
        }
        let ast = self.ast;
        let f = &ast[fid];
        let outer = self.current;
        let is_arrow = f.kind == FunctionKind::Arrow;
        let has_param_exprs = f
            .params
            .iter()
            .chain(f.rest.iter())
            .any(|&p| contains_expression(ast, p));
        let s = self.push_scope(ScopeKey::FuncParams(fid), ScopeType::Function, f.strict);
        if f.kind == FunctionKind::DerivedConstructor {
            // The implicit `return this` reads the (TDZ) this binding.
            self.declare(s, BindName::This, BindKind::Special);
        }
        {
            let scope = self.scope(s);
            scope.provides_this = !is_arrow;
            scope.simple_params = f.simple_params;
            scope.is_var_scope = !has_param_exprs;
            scope.nparams = (f.params.len() + usize::from(f.rest.is_some())) as u32;
            // Suspended frames: see `elide_arguments`.
            scope.args_heavy = f.is_generator || f.is_async;
        }
        let mut params = Vec::new();
        for &p in f.params.iter().chain(f.rest.iter()) {
            bound_names(ast, p, &mut params);
        }
        // With parameter expressions, parameters are in the TDZ until
        // initialized (IteratorBindingInitialization order).
        let pkind = if has_param_exprs {
            BindKind::Let
        } else {
            BindKind::Var
        };
        for &p in &params {
            self.declare(s, BindName::Atom(p), pkind);
        }
        let stmts: &[StmtId] = match &f.body {
            FunctionBody::Block(b) => b,
            FunctionBody::Expr(_) => &[],
        };
        let mut vars = Vec::new();
        for &st in stmts {
            var_names(ast, st, &mut vars);
        }
        let mut funcs = Vec::new();
        top_level_functions(ast, stmts, &mut funcs);
        let mut lex = Vec::new();
        lexical_decls(ast, stmts, true, &mut lex);
        let func_names: Vec<Atom> = funcs
            .iter()
            .filter_map(|&f| ast[f].name.map(|n| n.name))
            .collect();
        let args_blocked = params.contains(&Atom::ARGUMENTS)
            || (!has_param_exprs
                && (func_names.contains(&Atom::ARGUMENTS)
                    || lex.iter().any(|d| d.name == Atom::ARGUMENTS)));
        self.scope(s).args_blocked = args_blocked || is_arrow;
        let mut annex = Vec::new();
        if !f.strict {
            let lex_names: Vec<Atom> = lex.iter().map(|d| d.name).collect();
            let mut blocked = params.clone();
            blocked.push(Atom::ARGUMENTS);
            annex_b_functions(ast, stmts, &lex_names, &blocked, &mut annex);
        }
        // Walk parameters in the parameter scope.
        let body_scope = if has_param_exprs {
            for &p in f.params.iter().chain(f.rest.iter()) {
                self.pat(p);
            }
            let b = self.push_scope(ScopeKey::FuncBody(fid), ScopeType::FuncBody, f.strict);
            self.scope(b).is_var_scope = true;
            b
        } else {
            s
        };
        for &v in &vars {
            self.declare(body_scope, BindName::Atom(v), BindKind::Var);
        }
        for &n in &func_names {
            self.declare(body_scope, BindName::Atom(n), BindKind::Function);
        }
        for &af in &annex {
            if let Some(n) = ast[af].name {
                self.res.annex_b.insert(af);
                self.declare(body_scope, BindName::Atom(n.name), BindKind::Var);
            }
        }
        for d in &lex {
            self.declare(body_scope, BindName::Atom(d.name), d.kind);
        }
        if let Some(n) = expr_name
            && self.res.scopes[s as usize]
                .find(BindName::Atom(n))
                .is_none()
            && self.res.scopes[body_scope as usize]
                .find(BindName::Atom(n))
                .is_none()
        {
            self.declare(s, BindName::Atom(n), BindKind::FuncName);
        }
        if !has_param_exprs {
            for &p in f.params.iter().chain(f.rest.iter()) {
                self.pat(p);
            }
        }
        match &f.body {
            FunctionBody::Block(b) => {
                for &st in b.iter() {
                    self.stmt(st);
                }
            }
            FunctionBody::Expr(e) => self.expr(*e),
        }
        self.pop_to(outer);
    }

    fn class(&mut self, cid: ClassId) {
        let ast = self.ast;
        let c = &ast[cid];
        let outer = self.current;
        let s = self.push_scope(ScopeKey::Class(cid), ScopeType::Class, true);
        if let Some(n) = c.name {
            self.declare(s, BindName::Atom(n.name), BindKind::ClassInner);
        }
        let mut hidden = 0u32;
        for (i, el) in c.body.iter().enumerate() {
            match el {
                ClassElement::Method { key, .. } | ClassElement::Field { key, .. } => {
                    if let PropKey::Private(a) = key {
                        let i = self.declare(s, BindName::Private(*a), BindKind::Private);
                        // Field initializers and brand checks read private
                        // names from synthetic functions: keep them in the env.
                        self.res.scopes[s as usize].bindings[i].captured = true;
                    }
                    if let (ClassElement::Field { .. }, PropKey::Computed(_)) = (el, key) {
                        self.declare(s, BindName::Hidden(hidden), BindKind::Hidden);
                        self.res.hidden_keys.insert((cid, i as u32), hidden);
                        hidden += 1;
                    }
                }
                ClassElement::StaticBlock { .. } => {}
            }
        }
        if let Some(h) = c.super_class {
            self.expr(h);
        }
        for (i, el) in c.body.iter().enumerate() {
            match el {
                ClassElement::Method { key, value, .. } => {
                    self.prop_key(key);
                    self.function(*value, None);
                }
                ClassElement::Field {
                    key,
                    value,
                    is_static,
                    ..
                } => {
                    self.prop_key(key);
                    let init = self.enter_or_push(
                        ScopeKey::FieldInit(cid, *is_static),
                        ScopeType::FieldInit,
                        true,
                    );
                    let _ = init;
                    if let Some(v) = value {
                        self.expr(*v);
                    }
                    self.pop_to(s);
                }
                ClassElement::StaticBlock { body, .. } => {
                    self.enter_or_push(ScopeKey::FieldInit(cid, true), ScopeType::FieldInit, true);
                    let b = self.push_scope(
                        ScopeKey::StaticBlock(cid, i as u32),
                        ScopeType::Block,
                        true,
                    );
                    self.scope(b).is_var_scope = true;
                    let mut vars = Vec::new();
                    for &st in body.iter() {
                        var_names(ast, st, &mut vars);
                    }
                    let mut funcs = Vec::new();
                    top_level_functions(ast, body, &mut funcs);
                    for v in vars {
                        self.declare(b, BindName::Atom(v), BindKind::Var);
                    }
                    for f in funcs {
                        if let Some(n) = ast[f].name {
                            self.declare(b, BindName::Atom(n.name), BindKind::Function);
                        }
                    }
                    let mut lex = Vec::new();
                    lexical_decls(ast, body, true, &mut lex);
                    for d in lex {
                        self.declare(b, BindName::Atom(d.name), d.kind);
                    }
                    for &st in body.iter() {
                        self.stmt(st);
                    }
                    self.pop_to(s);
                }
            }
        }
        self.pop_to(outer);
    }

    fn prop_key(&mut self, key: &PropKey) {
        if let PropKey::Computed(e) = key {
            self.expr(*e);
        }
    }

    fn block(&mut self, key: ScopeKey, stmts: &[StmtId]) {
        let mut lex = Vec::new();
        lexical_decls(self.ast, stmts, false, &mut lex);
        let outer = self.current;
        if !lex.is_empty() {
            let strict = self.strict();
            let s = self.push_scope(key, ScopeType::Block, strict);
            for d in lex {
                self.declare(s, BindName::Atom(d.name), d.kind);
            }
        }
        for &st in stmts {
            self.stmt(st);
        }
        self.pop_to(outer);
    }

    fn var_decl_names(&self, d: &oxide_js_parser::ast::VarDecl) -> Vec<Atom> {
        let mut names = Vec::new();
        for decl in &d.declarations {
            bound_names(self.ast, decl.target, &mut names);
        }
        names
    }

    fn stmt(&mut self, s: StmtId) {
        let ast = self.ast;
        match &ast[s].kind {
            StmtKind::Expr(e) => self.expr(*e),
            StmtKind::Block(b) => self.block(ScopeKey::Block(s), b),
            StmtKind::Empty | StmtKind::Debugger | StmtKind::Continue(_) | StmtKind::Break(_) => {}
            StmtKind::Var(d) => {
                for decl in &d.declarations {
                    self.pat(decl.target);
                    if let Some(i) = decl.init {
                        self.expr(i);
                    }
                }
            }
            StmtKind::Function(f) => self.function(*f, None),
            StmtKind::Class(c) => {
                if let Some(n) = ast[*c].name {
                    self.reference(n.name);
                }
                self.class(*c);
            }
            StmtKind::If {
                test,
                consequent,
                alternate,
            } => {
                self.expr(*test);
                // Annex B.3.3: a function declaration as an if-body is
                // treated as if it were in a block.
                for &b in std::iter::once(consequent).chain(alternate.iter()) {
                    if let StmtKind::Function(_) = &ast[b].kind {
                        self.block(ScopeKey::Block(b), &[b]);
                    } else {
                        self.stmt(b);
                    }
                }
            }
            StmtKind::For {
                init,
                test,
                update,
                body,
            } => {
                let outer = self.current;
                if let Some(ForInit::Var(d)) = init
                    && d.kind != VarKind::Var
                {
                    let strict = self.strict();
                    let h = self.push_scope(ScopeKey::ForHead(s), ScopeType::Block, strict);
                    let kind = if d.kind == VarKind::Let {
                        BindKind::Let
                    } else {
                        BindKind::Const
                    };
                    for n in self.var_decl_names(d) {
                        self.declare(h, BindName::Atom(n), kind);
                    }
                }
                match init {
                    Some(ForInit::Var(d)) => {
                        for decl in &d.declarations {
                            self.pat(decl.target);
                            if let Some(i) = decl.init {
                                self.expr(i);
                            }
                        }
                    }
                    Some(ForInit::Expr(e)) => self.expr(*e),
                    None => {}
                }
                if let Some(t) = test {
                    self.expr(*t);
                }
                if let Some(u) = update {
                    self.expr(*u);
                }
                self.stmt(*body);
                self.pop_to(outer);
            }
            StmtKind::ForIn { left, right, body }
            | StmtKind::ForOf {
                left, right, body, ..
            } => {
                let outer = self.current;
                if let ForHead::Var(d) = left
                    && d.kind != VarKind::Var
                {
                    let strict = self.strict();
                    let h = self.push_scope(ScopeKey::ForHead(s), ScopeType::Block, strict);
                    let kind = if d.kind == VarKind::Let {
                        BindKind::Let
                    } else {
                        BindKind::Const
                    };
                    for n in self.var_decl_names(d) {
                        self.declare(h, BindName::Atom(n), kind);
                    }
                }
                self.expr(*right);
                match left {
                    ForHead::Var(d) => {
                        for decl in &d.declarations {
                            self.pat(decl.target);
                            if let Some(i) = decl.init {
                                self.expr(i);
                            }
                        }
                    }
                    ForHead::Pat(p) => self.pat(*p),
                }
                self.stmt(*body);
                self.pop_to(outer);
            }
            StmtKind::While { test, body } | StmtKind::DoWhile { body, test } => {
                self.expr(*test);
                self.stmt(*body);
            }
            StmtKind::Return(e) => {
                if let Some(e) = e {
                    self.expr(*e);
                }
            }
            StmtKind::With { object, body } => {
                self.expr(*object);
                let outer = self.current;
                let strict = self.strict();
                self.push_scope(ScopeKey::With(s), ScopeType::With, strict);
                self.mark_with();
                self.stmt(*body);
                self.pop_to(outer);
            }
            StmtKind::Switch {
                discriminant,
                cases,
            } => {
                self.expr(*discriminant);
                let all: Vec<StmtId> = cases.iter().flat_map(|c| c.body.iter().copied()).collect();
                let mut lex = Vec::new();
                lexical_decls(ast, &all, false, &mut lex);
                let outer = self.current;
                if !lex.is_empty() {
                    let strict = self.strict();
                    let sc = self.push_scope(ScopeKey::Switch(s), ScopeType::Block, strict);
                    for d in lex {
                        self.declare(sc, BindName::Atom(d.name), d.kind);
                    }
                }
                for c in cases.iter() {
                    if let Some(t) = c.test {
                        self.expr(t);
                    }
                    for &st in c.body.iter() {
                        self.stmt(st);
                    }
                }
                self.pop_to(outer);
            }
            StmtKind::Labeled { body, .. } => self.stmt(*body),
            StmtKind::Throw(e) => self.expr(*e),
            StmtKind::Try {
                block,
                handler,
                finalizer,
            } => {
                self.stmt(*block);
                if let Some(h) = handler {
                    let outer = self.current;
                    if let Some(p) = h.param {
                        let strict = self.strict();
                        let c = self.push_scope(ScopeKey::Catch(s), ScopeType::Block, strict);
                        let mut names = Vec::new();
                        bound_names(ast, p, &mut names);
                        for n in names {
                            self.declare(c, BindName::Atom(n), BindKind::Catch);
                        }
                        self.pat(p);
                    }
                    self.stmt(h.body);
                    self.pop_to(outer);
                }
                if let Some(f) = finalizer {
                    self.stmt(*f);
                }
            }
            StmtKind::Import(_) => {}
            StmtKind::Export(e) => match e {
                ExportDecl::Named {
                    specifiers, source, ..
                } => {
                    if source.is_none() {
                        for sp in specifiers.iter() {
                            if !sp.local.is_string {
                                self.reference(sp.local.name);
                            }
                        }
                    }
                }
                ExportDecl::All { .. } => {}
                ExportDecl::Declaration(d) => self.stmt(*d),
                ExportDecl::DefaultExpr(e) => self.expr(*e),
                ExportDecl::DefaultFunction(f) => self.function(*f, None),
                ExportDecl::DefaultClass(c) => self.class(*c),
            },
        }
    }

    fn pat(&mut self, p: PatId) {
        let ast = self.ast;
        match &ast[p].kind {
            PatKind::Ident(a) => self.reference(*a),
            PatKind::Expr(e) => {
                // `arguments[k] = v`, `[arguments.length] = a`, ...
                self.heavy_arguments_member(*e);
                self.expr(*e)
            }
            PatKind::Array { elements, rest } => {
                for &e in elements.iter().flatten() {
                    self.pat(e);
                }
                if let Some(r) = rest {
                    self.pat(*r);
                }
            }
            PatKind::Object { properties, rest } => {
                for prop in properties.iter() {
                    self.prop_key(&prop.key);
                    self.pat(prop.value);
                }
                if let Some(r) = rest {
                    self.pat(*r);
                }
            }
            PatKind::Assign { target, default } => {
                self.pat(*target);
                self.expr(*default);
            }
        }
    }

    /// If `e` (parentheses removed) is `arguments.length` or `arguments[k]`
    /// in a position other than a read (an assignment target, a callee, a
    /// tag, a `delete` operand), that use needs the object.
    fn heavy_arguments_member(&mut self, e: ExprId) {
        let mut e = e;
        while let ExprKind::Paren(inner) = &self.ast[e].kind {
            e = *inner;
        }
        if arguments_member(self.ast, e).is_some() {
            self.reference(Atom::ARGUMENTS);
        }
    }

    fn member_prop(&mut self, p: &MemberProp) {
        match p {
            MemberProp::Name(_) => {}
            MemberProp::Computed(e) => self.expr(*e),
            MemberProp::Private(n) => self.private(n.name),
        }
    }

    fn private(&mut self, name: Atom) {
        let mut s = self.current;
        let mut crossed = false;
        loop {
            let scope = &self.res.scopes[s as usize];
            if let Some(i) = scope.find(BindName::Private(name)) {
                if crossed {
                    self.res.scopes[s as usize].bindings[i].captured = true;
                }
                return;
            }
            if scope.is_closure {
                crossed = true;
            }
            match scope.parent {
                Some(p) => s = p,
                None => return,
            }
        }
    }

    fn args(&mut self, args: &[oxide_js_parser::ast::Argument]) {
        for a in args {
            match a {
                oxide_js_parser::ast::Argument::Expr(e)
                | oxide_js_parser::ast::Argument::Spread(e) => self.expr(*e),
            }
        }
    }

    fn expr(&mut self, e: ExprId) {
        let ast = self.ast;
        match &ast[e].kind {
            ExprKind::Ident(a) => self.reference(*a),
            ExprKind::This => self.special(BindName::This),
            ExprKind::Null
            | ExprKind::Bool(_)
            | ExprKind::Number(_)
            | ExprKind::BigInt(_)
            | ExprKind::String(_)
            | ExprKind::RegExp { .. }
            | ExprKind::ImportMeta => {}
            ExprKind::NewTarget => self.special(BindName::NewTarget),
            ExprKind::Template(t) => {
                for &x in t.expressions.iter() {
                    self.expr(x);
                }
            }
            ExprKind::TaggedTemplate { tag, quasi } => {
                self.heavy_arguments_member(*tag);
                self.expr(*tag);
                for &x in quasi.expressions.iter() {
                    self.expr(x);
                }
            }
            ExprKind::Array(els) => {
                for el in els.iter() {
                    match el {
                        ArrayElement::Hole => {}
                        ArrayElement::Expr(x) | ArrayElement::Spread(x) => self.expr(*x),
                    }
                }
            }
            ExprKind::Object(members) => {
                for m in members.iter() {
                    match m {
                        ObjectMember::Property(p) => {
                            self.prop_key(&p.key);
                            self.expr(p.value);
                        }
                        ObjectMember::Spread(x) => self.expr(*x),
                    }
                }
            }
            ExprKind::Function(f) => {
                let name = ast[*f].name.map(|n| n.name);
                self.function(*f, name);
            }
            ExprKind::Arrow(f) => self.function(*f, None),
            ExprKind::Class(c) => self.class(*c),
            ExprKind::Unary { argument, op } => {
                if *op == oxide_js_parser::ast::UnaryOp::Delete {
                    self.heavy_arguments_member(*argument);
                }
                self.expr(*argument)
            }
            ExprKind::Update { argument, .. } => {
                self.heavy_arguments_member(*argument);
                self.expr(*argument)
            }
            ExprKind::Binary { left, right, .. } | ExprKind::Logical { left, right, .. } => {
                self.expr(*left);
                self.expr(*right);
            }
            ExprKind::PrivateIn { name, right } => {
                self.private(name.name);
                self.expr(*right);
            }
            ExprKind::Assign { target, value, .. } => {
                self.pat(*target);
                self.expr(*value);
            }
            ExprKind::Conditional {
                test,
                consequent,
                alternate,
            } => {
                self.expr(*test);
                self.expr(*consequent);
                self.expr(*alternate);
            }
            ExprKind::Call {
                callee,
                arguments,
                optional,
            } => {
                let mut c = *callee;
                while let ExprKind::Paren(inner) = &ast[c].kind {
                    c = *inner;
                }
                if matches!(ast[c].kind, ExprKind::Ident(Atom::EVAL)) {
                    self.mark_eval();
                }
                if let Some((x, t)) = apply_arguments(ast, c, arguments, *optional) {
                    self.expr(x);
                    self.expr(t);
                    self.reference_use(Atom::ARGUMENTS, ARGS_APPLY);
                    return;
                }
                // `arguments[k](...)` passes the object as `this`.
                self.heavy_arguments_member(c);
                self.expr(*callee);
                self.args(arguments);
            }
            ExprKind::New { callee, arguments } => {
                self.expr(*callee);
                self.args(arguments);
            }
            ExprKind::Member {
                object, property, ..
            } => {
                if let Some(light) = arguments_member(ast, e) {
                    self.reference_use(Atom::ARGUMENTS, light);
                } else {
                    self.expr(*object);
                }
                self.member_prop(property);
            }
            ExprKind::OptionalChain(x) | ExprKind::Paren(x) | ExprKind::Await(x) => self.expr(*x),
            ExprKind::SuperMember(p) => {
                self.special(BindName::Func);
                self.special(BindName::This);
                self.member_prop(p);
            }
            ExprKind::SuperCall(args) => {
                self.special(BindName::Func);
                self.special(BindName::NewTarget);
                self.special(BindName::This);
                self.args(args);
            }
            ExprKind::ImportCall {
                source, options, ..
            } => {
                self.expr(*source);
                if let Some(o) = options {
                    self.expr(*o);
                }
            }
            ExprKind::Sequence(xs) => {
                for &x in xs.iter() {
                    self.expr(x);
                }
            }
            ExprKind::Yield { argument, .. } => {
                if let Some(a) = argument {
                    self.expr(*a);
                }
            }
        }
    }
}
