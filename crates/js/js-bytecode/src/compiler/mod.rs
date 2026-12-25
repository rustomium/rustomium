//! AST → bytecode compiler.
//!
//! The compiler walks the AST a second time after [`crate::scope::resolve`]
//! and emits accumulator-style register bytecode. Expressions leave their
//! value in the accumulator; temporaries are allocated LIFO from a register
//! stack. Control flow that crosses `finally` blocks, iterator-closing
//! regions (for-of, destructuring) and environment pushes is lowered by a
//! control stack ([`Control`]) so that `break`/`continue`/`return` run the
//! required cleanup on the way out.

mod class;
mod expr;
mod func;
mod lazy;
mod module;
mod pattern;
mod stmt;

use crate::hash::FastHashMap as HashMap;
use std::rc::Rc;

use oxide_js_parser::Program;
use oxide_js_parser::ast::{Ast, FuncId};
use oxide_js_parser::atom::{Atom, Interner};

use crate::code::{
    BindKind, CodeBlock, CodeKind, Constant, ErrorKind, Handler, Insn, Reg, ScopeInfo,
};
use crate::scope::{BindName, Resolution, ScopeType, TopLevel, resolve};
use crate::string::JsStr;

pub use lazy::{
    LazyCode, ReleasedTrees, dead_trees_pending, defer_tree_drops, end_tree_drop_deferral,
    rebuilt_trees, release_dead_trees, release_syntax_trees, syntax_tree_epoch,
};
pub use module::{
    ModuleExport, ModuleImport, ModuleInfo, ModuleRequest, bigint_literal_to_decimal,
    number_to_string,
};

/// A compilation failure (resource limits; early errors are reported by
/// the parser).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileError {
    /// Description.
    pub message: String,
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CompileError {}

type CResult<T> = Result<T, CompileError>;

/// Completion kinds stored in a finally block's kind register.
const COMPLETION_NORMAL: i32 = 0;
const COMPLETION_THROW: i32 = 1;
const COMPLETION_RETURN: i32 = 2;
/// Jump completions are numbered from here.
const COMPLETION_JUMP: i32 = 3;

const MAX_REGS: u32 = 60_000;
/// Native stack the compiler may use (it recurses over the AST).
const MAX_STACK_BYTES: usize = 6 * 1024 * 1024;

#[inline(never)]
fn stack_position() -> usize {
    let probe = 0u8;
    std::hint::black_box(&probe) as *const u8 as usize
}

/// A forward-referencable code position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Label(u32);

/// Where a jump out of a control region goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JumpTarget {
    Break(usize),
    Continue(usize),
}

#[derive(Debug)]
enum Control {
    /// A breakable statement (loops, switch, labeled statements).
    Breakable {
        labels: Vec<Atom>,
        /// Whether `continue` may target it (loops).
        is_loop: bool,
        /// Whether an unlabeled `break` targets it (loops and switch).
        unlabeled_break: bool,
        break_label: Label,
        continue_label: Label,
        env_depth: u32,
        /// for-of iterator to close on `break` and outward jumps.
        iter: Option<(Reg, bool)>,
    },
    /// A `try … finally`.
    Finally {
        kind_reg: Reg,
        value_reg: Reg,
        label: Label,
        env_depth: u32,
        /// Registered outward jumps (index = completion code - COMPLETION_JUMP).
        jumps: Vec<JumpTarget>,
        /// Whether a `return` routes through this finally.
        has_return: bool,
    },
    /// A destructuring region whose iterator must be closed when leaving
    /// abruptly (only via `yield` resumptions with return).
    IterClose {
        iter: Reg,
        done: Reg,
        is_async: bool,
    },
}

/// Per-function compilation state.
struct FuncState {
    kind: CodeKind,
    strict: bool,
    is_async: bool,
    is_generator: bool,
    insns: Vec<Insn>,
    consts: Vec<Constant>,
    string_consts: HashMap<JsStr, u32>,
    number_consts: HashMap<u64, u32>,
    handlers: Vec<Handler>,
    labels: Vec<Option<u32>>,
    fixups: Vec<(usize, Label)>,
    next_reg: Reg,
    max_reg: Reg,
    ics: u32,
    keyed: u32,
    /// Allocation sites (`CreateObject`).
    alloc: u32,
    /// Current resolver scope.
    scope: u32,
    /// Registers of non-captured bindings: (scope, binding index) → register.
    binding_regs: HashMap<(u32, usize), Reg>,
    /// Environments pushed in this function.
    env_depth: u32,
    control: Vec<Control>,
    /// Completion value register (script/eval code).
    completion: Option<Reg>,
    /// Function id (for derived-constructor checks).
    func: Option<FuncId>,
    /// Pending labels for the next statement (labelled statements).
    pending_labels: Vec<Atom>,
    /// Short-circuit targets of the enclosing optional chains.
    opt_nullish: Vec<Label>,
    /// Derived constructors: shared return-check block (label, env depth,
    /// scope), placed outside every exception handler.
    derived_ret: Option<(Label, u32, u32)>,
    /// Register of the DisposeCapability of the innermost scope with
    /// `using` declarations.
    using_stack: Option<Reg>,
    /// Source positions recorded so far (`(pc, offset)`).
    positions: Vec<(u32, u32)>,
    /// Current source position.
    cur_pos: u32,
}

impl FuncState {
    fn new(kind: CodeKind, strict: bool, scope: u32) -> Self {
        FuncState {
            kind,
            strict,
            is_async: false,
            is_generator: false,
            insns: Vec::new(),
            consts: Vec::new(),
            string_consts: HashMap::default(),
            number_consts: HashMap::default(),
            handlers: Vec::new(),
            labels: Vec::new(),
            fixups: Vec::new(),
            next_reg: 0,
            max_reg: 0,
            ics: 0,
            keyed: 0,
            alloc: 0,
            scope,
            binding_regs: HashMap::default(),
            env_depth: 0,
            control: Vec::new(),
            completion: None,
            func: None,
            pending_labels: Vec::new(),
            opt_nullish: Vec::new(),
            derived_ret: None,
            using_stack: None,
            positions: Vec::new(),
            cur_pos: u32::MAX,
        }
    }
}

/// A resolved variable location.
#[derive(Clone, Copy, Debug)]
enum Loc {
    Reg(Reg, BindKind),
    Env {
        depth: u32,
        slot: u32,
        kind: BindKind,
    },
    Global,
    Dynamic,
}

static NEXT_SITE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// A new template site id (see [`Constant::Template`]).
pub(crate) fn next_template_site() -> u64 {
    NEXT_SITE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

pub(crate) struct Compiler<'a> {
    ast: &'a Ast,
    atoms: &'a Interner,
    res: &'a Resolution,
    /// The program kept for lazily compiled functions (`None`: nested
    /// functions are compiled with their parent).
    unit: Option<Rc<lazy::Unit>>,
    source: Rc<str>,
    fs: FuncState,
    top: TopLevel,
    stack_base: usize,
    module: Option<module::ModuleBuilder>,
    /// Set while initializing a top-level lexical declaration of a script.
    lexical_init: bool,
    /// Context of the direct eval being compiled (for nested evals).
    eval_ctx: Rc<crate::code::EvalInfo>,
    /// Interned strings when there is no `unit` (see
    /// [`lazy::Unit::intern`]).
    strs: std::cell::RefCell<crate::hash::FastHashSet<JsStr>>,
}

pub(crate) fn err(msg: impl Into<String>) -> CompileError {
    CompileError {
        message: msg.into(),
    }
}

/// Compiles a classic script (every function body with it; see
/// [`compile_script_lazy`]).
pub fn compile_script(program: &Program, source: Rc<str>) -> CResult<Rc<CodeBlock>> {
    let res = resolve(
        &program.ast,
        &program.body,
        TopLevel::Script,
        program.strict,
        &[],
    );
    let mut c = Compiler::new(program, &res, source, TopLevel::Script, CodeKind::Script);
    c.script_body(&program.body)?;
    Ok(c.finish_function(JsStr::empty(), 0, (0, program.span.end), false))
}

/// Compiles a classic script; nested function bodies are compiled on their
/// first call (see [`LazyCode`]).
pub fn compile_script_lazy(program: Program, source: Rc<str>) -> CResult<Rc<CodeBlock>> {
    let res = lazy::resolve_unit(&program, &program.body, TopLevel::Script, program.strict);
    let unit = lazy::Unit::new(
        program,
        res,
        source,
        TopLevel::Script,
        Rc::default(),
        lazy::Origin::Script,
    );
    let tree = unit.tree()?;
    let res = tree.res.borrow();
    let mut c = Compiler::for_unit(&unit, &tree, &res, CodeKind::Script);
    c.script_body(&tree.program.body)?;
    let code = c.finish_function(JsStr::empty(), 0, (0, tree.program.span.end), false);
    unit.after_use();
    Ok(code)
}

/// Compiles direct or indirect eval code. `strict` is the strictness of the
/// eval code (caller strictness or a `"use strict"` directive).
pub fn compile_eval(
    program: &Program,
    source: Rc<str>,
    strict: bool,
    ctx: Rc<crate::code::EvalInfo>,
) -> CResult<Rc<CodeBlock>> {
    let res = resolve(
        &program.ast,
        &program.body,
        TopLevel::Eval { strict },
        strict,
        &[],
    );
    let mut c = Compiler::new(
        program,
        &res,
        source,
        TopLevel::Eval { strict },
        CodeKind::Eval,
    );
    c.fs.strict = strict;
    c.eval_ctx = ctx;
    c.eval_body(&program.body, strict)?;
    Ok(c.finish_function(JsStr::empty(), 0, (0, program.span.end), false))
}

/// [`compile_eval`] with lazily compiled nested functions. `direct`: the
/// program was parsed with the context of a direct eval's call site
/// (`ctx`), not as a plain script.
pub fn compile_eval_lazy(
    program: Program,
    source: Rc<str>,
    strict: bool,
    ctx: Rc<crate::code::EvalInfo>,
    direct: bool,
) -> CResult<Rc<CodeBlock>> {
    let res = lazy::resolve_unit(&program, &program.body, TopLevel::Eval { strict }, strict);
    let unit = lazy::Unit::new(
        program,
        res,
        source,
        TopLevel::Eval { strict },
        ctx,
        lazy::Origin::Eval { strict, direct },
    );
    let tree = unit.tree()?;
    let res = tree.res.borrow();
    let mut c = Compiler::for_unit(&unit, &tree, &res, CodeKind::Eval);
    c.fs.strict = strict;
    c.eval_body(&tree.program.body, strict)?;
    let code = c.finish_function(JsStr::empty(), 0, (0, tree.program.span.end), false);
    unit.after_use();
    Ok(code)
}

/// Compiles the single function expression of a program produced for
/// `new Function(…)` / `GeneratorFunction(…)` etc. Returns the function's code.
pub fn compile_function_body(
    program: &Program,
    source: Rc<str>,
    func: FuncId,
) -> CResult<Rc<CodeBlock>> {
    let res = resolve(&program.ast, &[], TopLevel::Script, false, &[func]);
    let mut c = Compiler::new(program, &res, source, TopLevel::Script, CodeKind::Script);
    c.compile_function_now(func, Some(JsStr::from("anonymous")), None)
}

/// [`compile_function_body`] with lazily compiled nested functions.
pub fn compile_function_body_lazy(
    program: Program,
    source: Rc<str>,
    func: FuncId,
) -> CResult<Rc<CodeBlock>> {
    let res = resolve(&program.ast, &[], TopLevel::Script, false, &[func]);
    let unit = lazy::Unit::new(
        program,
        res,
        source,
        TopLevel::Script,
        Rc::default(),
        lazy::Origin::FunctionBody(func),
    );
    let tree = unit.tree()?;
    let res = tree.res.borrow();
    let mut c = Compiler::for_unit(&unit, &tree, &res, CodeKind::Script);
    let code = c.compile_function_now(func, Some(JsStr::from("anonymous")), None);
    unit.after_use();
    code
}

/// Compiles a module. Returns the body code and the module's static
/// import/export information.
pub fn compile_module(program: &Program, source: Rc<str>) -> CResult<(Rc<CodeBlock>, ModuleInfo)> {
    let res = resolve(&program.ast, &program.body, TopLevel::Module, true, &[]);
    let mut c = Compiler::new(program, &res, source, TopLevel::Module, CodeKind::Module);
    c.fs.strict = true;
    let info = c.module_body(&program.body)?;
    let code = c.finish_function(JsStr::empty(), 0, (0, program.span.end), false);
    Ok((code, info))
}

/// [`compile_module`] with lazily compiled nested functions.
pub fn compile_module_lazy(
    program: Program,
    source: Rc<str>,
) -> CResult<(Rc<CodeBlock>, ModuleInfo)> {
    let res = resolve(&program.ast, &program.body, TopLevel::Module, true, &[]);
    let unit = lazy::Unit::new(
        program,
        res,
        source,
        TopLevel::Module,
        Rc::default(),
        lazy::Origin::Module,
    );
    let tree = unit.tree()?;
    let res = tree.res.borrow();
    let mut c = Compiler::for_unit(&unit, &tree, &res, CodeKind::Module);
    c.fs.strict = true;
    let info = c.module_body(&tree.program.body)?;
    let code = c.finish_function(JsStr::empty(), 0, (0, tree.program.span.end), false);
    unit.after_use();
    Ok((code, info))
}

impl<'a> Compiler<'a> {
    fn new(
        program: &'a Program,
        res: &'a Resolution,
        source: Rc<str>,
        top: TopLevel,
        kind: CodeKind,
    ) -> Self {
        let strict = program.strict;
        Compiler {
            ast: &program.ast,
            atoms: &program.atoms,
            res,
            unit: None,
            source,
            fs: FuncState::new(kind, strict, 0),
            top,
            stack_base: stack_position(),
            module: None,
            lexical_init: false,
            eval_ctx: Rc::default(),
            strs: Default::default(),
        }
    }

    /// A compiler for `unit` whose nested functions are compiled lazily
    /// (unless `OXJS_LAZY_COMPILE=0`).
    fn for_unit(
        unit: &Rc<lazy::Unit>,
        tree: &'a lazy::Tree,
        res: &'a Resolution,
        kind: CodeKind,
    ) -> Self {
        let mut c = Compiler::new(&tree.program, res, unit.source.clone(), unit.top, kind);
        if lazy::enabled() {
            c.unit = Some(unit.clone());
        }
        c.eval_ctx = unit.eval_ctx.clone();
        c
    }

    fn check_stack(&self) -> CResult<()> {
        if stack_position().abs_diff(self.stack_base) > MAX_STACK_BYTES {
            return Err(err("too much nesting"));
        }
        Ok(())
    }

    // ------------------------------------------------------------ emitting

    fn emit(&mut self, insn: Insn) {
        self.fs.insns.push(insn);
    }

    /// Sets the source position of the instructions emitted next; returns
    /// the previous one (restore it with `set_pos` when done).
    fn set_pos(&mut self, offset: u32) -> u32 {
        let prev = self.fs.cur_pos;
        if offset == prev || offset == u32::MAX {
            return prev;
        }
        self.fs.cur_pos = offset;
        let pc = self.fs.insns.len() as u32;
        match self.fs.positions.last_mut() {
            Some(last) if last.0 == pc => last.1 = offset,
            _ => self.fs.positions.push((pc, offset)),
        }
        prev
    }

    fn pc(&self) -> u32 {
        self.fs.insns.len() as u32
    }

    fn new_label(&mut self) -> Label {
        self.fs.labels.push(None);
        Label(self.fs.labels.len() as u32 - 1)
    }

    fn bind(&mut self, l: Label) {
        self.fs.labels[l.0 as usize] = Some(self.pc());
    }

    /// Emits a jump-like instruction whose target is patched later.
    fn emit_jump(&mut self, insn: Insn, l: Label) {
        self.fs.fixups.push((self.fs.insns.len(), l));
        self.emit(insn);
    }

    fn jump(&mut self, l: Label) {
        self.emit_jump(Insn::Jump(0), l);
    }

    fn alloc_reg(&mut self) -> CResult<Reg> {
        let r = self.fs.next_reg;
        if r >= MAX_REGS {
            return Err(err("function too large (register limit)"));
        }
        self.fs.next_reg += 1;
        self.fs.max_reg = self.fs.max_reg.max(self.fs.next_reg);
        Ok(r)
    }

    fn alloc_regs(&mut self, n: u32) -> CResult<Reg> {
        let r = self.fs.next_reg;
        if r + n >= MAX_REGS {
            return Err(err("function too large (register limit)"));
        }
        self.fs.next_reg += n;
        self.fs.max_reg = self.fs.max_reg.max(self.fs.next_reg);
        Ok(r)
    }

    fn reg_mark(&self) -> Reg {
        self.fs.next_reg
    }

    fn reg_reset(&mut self, mark: Reg) {
        self.fs.next_reg = mark;
    }

    fn new_ic(&mut self) -> u32 {
        self.fs.ics += 1;
        self.fs.ics - 1
    }

    /// A new allocation site (`CreateObject`).
    fn new_alloc_site(&mut self) -> u32 {
        self.fs.alloc += 1;
        self.fs.alloc - 1
    }

    /// A new keyed-load cache site (`GetKeyed`).
    fn new_keyed_ic(&mut self) -> u32 {
        self.fs.keyed += 1;
        self.fs.keyed - 1
    }

    fn add_const(&mut self, c: Constant) -> u32 {
        self.fs.consts.push(c);
        self.fs.consts.len() as u32 - 1
    }

    fn str_const(&mut self, s: JsStr) -> u32 {
        if let Some(&i) = self.fs.string_consts.get(&s) {
            return i;
        }
        let i = self.add_const(Constant::String(s.clone()));
        self.fs.string_consts.insert(s, i);
        i
    }

    fn atom_str(&self, a: Atom) -> JsStr {
        let units = self.atoms.get(a);
        match &self.unit {
            Some(u) => u.intern(units),
            None => lazy::intern_in(&mut self.strs.borrow_mut(), units),
        }
    }

    fn atom_const(&mut self, a: Atom) -> u32 {
        let s = self.atom_str(a);
        self.str_const(s)
    }

    fn num_const(&mut self, n: f64) -> u32 {
        if let Some(&i) = self.fs.number_consts.get(&n.to_bits()) {
            return i;
        }
        let i = self.add_const(Constant::Number(n));
        self.fs.number_consts.insert(n.to_bits(), i);
        i
    }

    fn load_number(&mut self, n: f64) {
        if n.fract() == 0.0 && n.abs() < 1e9 && !(n == 0.0 && n.is_sign_negative()) {
            self.emit(Insn::LdaInt(n as i32));
        } else {
            let c = self.num_const(n);
            self.emit(Insn::LdaConst(c));
        }
    }

    fn load_str(&mut self, s: JsStr) {
        let c = self.str_const(s);
        self.emit(Insn::LdaConst(c));
    }

    fn throw_error(&mut self, kind: ErrorKind, msg: &str) {
        let msg = self.str_const(JsStr::from(msg));
        self.emit(Insn::ThrowError { kind, msg });
    }

    fn add_handler(&mut self, start: u32, end: u32, target: Label, env_depth: u32) {
        // Target is patched at finish; store the label index for now.
        self.fs.handlers.push(Handler {
            start,
            end,
            target: target.0,
            env_depth,
        });
    }

    fn finish_function(
        &mut self,
        name: JsStr,
        length: u32,
        span: (u32, u32),
        is_constructor: bool,
    ) -> Rc<CodeBlock> {
        let fs = &mut self.fs;
        for &(at, l) in &fs.fixups {
            let target = fs.labels[l.0 as usize].unwrap_or(0);
            patch(&mut fs.insns[at], target);
        }
        for h in &mut fs.handlers {
            h.target = fs.labels[h.target as usize].unwrap_or(0);
        }
        let ics: Box<[crate::code::InlineCache]> = (0..fs.ics)
            .map(|_| crate::code::InlineCache::default())
            .collect();
        Rc::new(CodeBlock {
            name,
            kind: fs.kind,
            strict: fs.strict,
            is_async: fs.is_async,
            is_generator: fs.is_generator,
            length,
            insns: std::mem::take(&mut fs.insns),
            consts: std::mem::take(&mut fs.consts),
            handlers: std::mem::take(&mut fs.handlers),
            num_regs: fs.max_reg,
            ics,
            keyed: (0..fs.keyed)
                .map(|_| crate::code::KeyedCache::default())
                .collect(),
            alloc: (0..fs.alloc)
                .map(|_| crate::code::AllocSite::default())
                .collect(),
            source: self.source.clone(),
            span,
            positions: std::mem::take(&mut fs.positions).into_boxed_slice(),
            is_constructor,
            has_fields: false,
            jit: crate::code::JitInfo::default(),
            lazy: None,
        })
    }

    // --------------------------------------------------------------- scopes

    fn scope_info(&self, scope: u32) -> Rc<ScopeInfo> {
        let s = &self.res.scopes[scope as usize];
        let mut names = Vec::new();
        let mut kinds = Vec::new();
        for b in s.bindings.iter().filter(|b| b.slot != u32::MAX) {
            names.push(self.bind_name_str(b.name));
            kinds.push(b.kind);
        }
        Rc::new(ScopeInfo {
            names,
            kinds,
            is_var_scope: s.is_var_scope,
            is_function_scope: s.provides_this,
        })
    }

    fn bind_name_str(&self, n: BindName) -> JsStr {
        match n {
            BindName::Atom(a) => self.atom_str(a),
            BindName::This => JsStr::from("this"),
            BindName::NewTarget => JsStr::from("new.target"),
            BindName::Func => JsStr::from("%fn"),
            BindName::Private(a) => {
                let mut v = vec![u16::from(b'#')];
                v.extend_from_slice(self.atoms.get(a));
                JsStr::from_vec(v)
            }
            BindName::Hidden(i) => JsStr::from(format!("%h{i}")),
        }
    }

    /// Enters a resolver scope: allocates registers for its non-captured
    /// bindings, pushes its environment if it has one and puts lexical
    /// register bindings in the TDZ.
    fn enter_scope(&mut self, scope: u32) -> CResult<()> {
        self.enter_scope_with(scope, false)
    }

    /// [`Compiler::enter_scope`] at a function's entry, where every
    /// register still holds `undefined` (no initialization needed for
    /// `var`-like bindings).
    fn enter_scope_fresh(&mut self, scope: u32) -> CResult<()> {
        self.enter_scope_with(scope, true)
    }

    fn enter_scope_with(&mut self, scope: u32, fresh: bool) -> CResult<()> {
        self.fs.scope = scope;
        let s = &self.res.scopes[scope as usize];
        let needs_env = s.needs_env && s.ty != ScopeType::With;
        let mut tdz = Vec::new();
        let mut regs = Vec::new();
        for (i, b) in s.bindings.iter().enumerate() {
            if b.slot == u32::MAX {
                regs.push((i, needs_tdz_init(b.kind)));
            }
        }
        for (i, hole) in regs {
            let r = self.alloc_reg()?;
            self.fs.binding_regs.insert((scope, i), r);
            if hole {
                tdz.push(r);
            } else if !fresh {
                // Registers may hold stale values from an earlier scope
                // that reused them (e.g. loops); vars start undefined.
                self.emit(Insn::LdaUndefined);
                self.emit(Insn::Star(r));
            }
        }
        for r in tdz {
            self.emit(Insn::LdaHole);
            self.emit(Insn::Star(r));
        }
        if needs_env {
            let info = self.scope_info(scope);
            let c = self.add_const(Constant::Scope(info));
            self.emit(Insn::PushEnv(c));
            self.fs.env_depth += 1;
        }
        Ok(())
    }

    /// Leaves a scope entered with [`Compiler::enter_scope`].
    fn leave_scope(&mut self, scope: u32, parent: u32) {
        let s = &self.res.scopes[scope as usize];
        if s.needs_env && s.ty != ScopeType::With {
            self.emit(Insn::PopEnv);
            self.fs.env_depth -= 1;
        }
        self.fs.scope = parent;
    }

    fn scope_has_env(&self, scope: u32) -> bool {
        self.res.scopes[scope as usize].needs_env
    }

    /// Resolves a binding name from the current scope.
    fn lookup(&self, name: BindName) -> Loc {
        let mut s = self.fs.scope;
        let mut depth = 0;
        loop {
            let scope = &self.res.scopes[s as usize];
            if let Some(i) = scope.find(name) {
                let b = &scope.bindings[i];
                if b.slot != u32::MAX {
                    return Loc::Env {
                        depth,
                        slot: b.slot,
                        kind: b.kind,
                    };
                }
                if let Some(&r) = self.fs.binding_regs.get(&(s, i)) {
                    return Loc::Reg(r, b.kind);
                }
                // A register binding of another function cannot be reached;
                // the resolver marks those captured, so this is a fallback.
                return Loc::Dynamic;
            }
            if scope.ty == ScopeType::With {
                return Loc::Dynamic;
            }
            if scope.is_var_scope && scope.sloppy_eval && scope.ty != ScopeType::Script {
                return Loc::Dynamic;
            }
            if scope.needs_env {
                depth += 1;
            }
            match scope.parent {
                Some(p) => s = p,
                None => {
                    return match scope.ty {
                        ScopeType::Eval => Loc::Dynamic,
                        _ => Loc::Global,
                    };
                }
            }
        }
    }

    /// `Some(mapped)` if `arguments` here names the arguments object of a
    /// function that does not create it (`Scope::args_elided`).
    pub(super) fn elided_arguments(&self) -> Option<bool> {
        let name = BindName::Atom(Atom::ARGUMENTS);
        let mut s = self.fs.scope;
        loop {
            let scope = &self.res.scopes[s as usize];
            if scope.find(name).is_some() {
                return scope.args_elided;
            }
            if scope.ty == ScopeType::With
                || (scope.is_var_scope && scope.sloppy_eval)
                || scope.is_closure
            {
                return None;
            }
            s = scope.parent?;
        }
    }

    /// Whether the `this` binding found for `name` needs a TDZ check
    /// (derived constructors).
    fn special_scope_is_derived(&self) -> bool {
        let mut s = self.fs.scope;
        loop {
            let scope = &self.res.scopes[s as usize];
            if scope.provides_this {
                if let crate::scope::ScopeKey::FuncParams(f) = scope.key {
                    return self.ast[f].kind
                        == oxide_js_parser::ast::FunctionKind::DerivedConstructor;
                }
                return false;
            }
            match scope.parent {
                Some(p) => s = p,
                None => return false,
            }
        }
    }

    fn name_const(&mut self, name: BindName) -> u32 {
        let s = self.bind_name_str(name);
        self.str_const(s)
    }

    /// Loads a binding into the accumulator.
    fn load_binding(&mut self, name: BindName) {
        if name == BindName::Atom(Atom::ARGUMENTS)
            && let Some(mapped) = self.elided_arguments()
        {
            // Not a use the scope analysis counted as light (it would have
            // kept the object): a fresh object reads the same.
            debug_assert!(false, "load of an elided arguments object");
            if mapped {
                let c = self.add_const(Constant::ArgMap(Rc::from(Vec::new())));
                self.emit(Insn::CreateMappedArguments(c));
            } else {
                self.emit(Insn::CreateUnmappedArguments);
            }
            return;
        }
        let loc = self.lookup(name);
        match loc {
            Loc::Reg(r, kind) => {
                self.emit(Insn::Ldar(r));
                self.tdz_check(name, kind);
            }
            Loc::Env { depth, slot, kind } => {
                self.emit(Insn::LdaEnv { depth, slot });
                self.tdz_check(name, kind);
            }
            Loc::Global => match name {
                BindName::This => {
                    if self.top == TopLevel::Module {
                        self.emit(Insn::LdaUndefined);
                    } else {
                        self.emit(Insn::LdaGlobalThis);
                    }
                }
                BindName::NewTarget => self.emit(Insn::LdaUndefined),
                BindName::Func => self.emit(Insn::LdaUndefined),
                _ => {
                    let n = self.name_const(name);
                    let ic = self.new_ic();
                    self.emit(Insn::LdaGlobal { name: n, ic });
                }
            },
            Loc::Dynamic => {
                let n = self.name_const(name);
                match name {
                    BindName::This | BindName::NewTarget | BindName::Func => {
                        self.emit(Insn::LdaDynSpecial { name: n });
                        if name == BindName::This {
                            self.emit(Insn::ThrowIfHole(n));
                        }
                    }
                    _ => self.emit(Insn::LdaName { name: n }),
                }
            }
        }
    }

    fn needs_tdz(&self, name: BindName, kind: BindKind) -> bool {
        match kind {
            BindKind::Let
            | BindKind::Const
            | BindKind::Class
            | BindKind::ClassInner
            | BindKind::Import => true,
            BindKind::Special => name == BindName::This && self.special_scope_is_derived(),
            _ => false,
        }
    }

    fn tdz_check(&mut self, name: BindName, kind: BindKind) {
        if self.needs_tdz(name, kind) {
            let n = self.name_const(name);
            self.emit(Insn::ThrowIfHole(n));
        }
    }

    /// The register of a binding whose load is a plain `Ldar` (a
    /// non-captured local without a TDZ check), if `e` is one. Such a
    /// register can only be written by this function's own code, so an
    /// expression that does not syntactically assign it (see
    /// [`Compiler::no_writes`]) cannot change it.
    pub(super) fn pure_reg(&self, e: oxide_js_parser::ast::ExprId) -> Option<Reg> {
        let e = self.unparen(e);
        let name = match &self.ast[e].kind {
            oxide_js_parser::ast::ExprKind::Ident(a) => BindName::Atom(*a),
            oxide_js_parser::ast::ExprKind::This => BindName::This,
            _ => return None,
        };
        if name == BindName::Atom(Atom::ARGUMENTS) && self.elided_arguments().is_some() {
            return None;
        }
        match self.lookup(name) {
            Loc::Reg(r, kind) if !self.needs_tdz(name, kind) => Some(r),
            _ => None,
        }
    }

    /// Whether evaluating `e` cannot assign any binding of this function
    /// (no assignment or update outside nested functions, no `yield` /
    /// `await`). Conservative: unknown forms answer false.
    pub(super) fn no_writes(&self, e: oxide_js_parser::ast::ExprId) -> bool {
        self.no_writes_depth(e, 0)
    }

    fn no_writes_depth(&self, e: oxide_js_parser::ast::ExprId, depth: u32) -> bool {
        use oxide_js_parser::ast::{Argument, ArrayElement, ExprKind, MemberProp};
        if depth > 24 {
            return false;
        }
        let d = depth + 1;
        match &self.ast[e].kind {
            ExprKind::Ident(_)
            | ExprKind::This
            | ExprKind::Null
            | ExprKind::Bool(_)
            | ExprKind::Number(_)
            | ExprKind::BigInt(_)
            | ExprKind::String(_)
            | ExprKind::RegExp { .. }
            | ExprKind::Function(_)
            | ExprKind::Arrow(_)
            | ExprKind::NewTarget => true,
            ExprKind::Unary { argument, .. } => self.no_writes_depth(*argument, d),
            ExprKind::Binary { left, right, .. } | ExprKind::Logical { left, right, .. } => {
                self.no_writes_depth(*left, d) && self.no_writes_depth(*right, d)
            }
            ExprKind::Conditional {
                test,
                consequent,
                alternate,
            } => {
                self.no_writes_depth(*test, d)
                    && self.no_writes_depth(*consequent, d)
                    && self.no_writes_depth(*alternate, d)
            }
            ExprKind::Paren(x) | ExprKind::OptionalChain(x) => self.no_writes_depth(*x, d),
            ExprKind::Member {
                object, property, ..
            } => {
                self.no_writes_depth(*object, d)
                    && match property {
                        MemberProp::Computed(k) => self.no_writes_depth(*k, d),
                        _ => true,
                    }
            }
            ExprKind::Call {
                callee, arguments, ..
            }
            | ExprKind::New { callee, arguments } => {
                // A direct `eval` could assign anything.
                !matches!(&self.ast[self.unparen(*callee)].kind, ExprKind::Ident(a) if self.atom_str(*a).eq_str("eval"))
                    && self.no_writes_depth(*callee, d)
                    && arguments.iter().all(|a| match a {
                        Argument::Expr(x) | Argument::Spread(x) => self.no_writes_depth(*x, d),
                    })
            }
            ExprKind::Array(els) => els.iter().all(|el| match el {
                ArrayElement::Hole => true,
                ArrayElement::Expr(x) | ArrayElement::Spread(x) => self.no_writes_depth(*x, d),
            }),
            ExprKind::Sequence(xs) => xs.iter().all(|x| self.no_writes_depth(*x, d)),
            _ => false,
        }
    }

    /// Stores the accumulator into a binding. `init` is true for binding
    /// initialization (declarations), false for assignment (PutValue).
    /// The accumulator is preserved.
    fn store_binding(&mut self, name: BindName, init: bool) -> CResult<()> {
        let loc = self.lookup(name);
        match loc {
            Loc::Reg(r, kind) => {
                if !init && !self.check_assignable(name, kind, Loc::Reg(r, kind))? {
                    return Ok(());
                }
                self.emit(Insn::Star(r));
            }
            Loc::Env { depth, slot, kind } => {
                if !init && !self.check_assignable(name, kind, loc)? {
                    return Ok(());
                }
                self.emit(Insn::StaEnv { depth, slot });
            }
            Loc::Global => {
                let n = self.name_const(name);
                if init && self.is_top_lexical_init() {
                    self.emit(Insn::InitGlobalLex { name: n });
                } else {
                    let ic = self.new_ic();
                    self.emit(Insn::StaGlobal { name: n, ic });
                }
            }
            Loc::Dynamic => {
                let n = self.name_const(name);
                self.emit(Insn::StaName { name: n });
            }
        }
        Ok(())
    }

    /// Set while initializing a top-level lexical declaration of a script.
    fn is_top_lexical_init(&self) -> bool {
        self.lexical_init
    }

    /// Emits checks before assigning to a binding of kind `kind`. Returns
    /// false if the store must be skipped (sloppy assignment to an
    /// immutable function name).
    fn check_assignable(&mut self, name: BindName, kind: BindKind, loc: Loc) -> CResult<bool> {
        let tdz = matches!(
            kind,
            BindKind::Let
                | BindKind::Const
                | BindKind::Class
                | BindKind::ClassInner
                | BindKind::Import
        );
        if tdz || kind.is_immutable() {
            let tmp = self.alloc_reg()?;
            self.emit(Insn::Star(tmp));
            if tdz {
                match loc {
                    Loc::Reg(r, _) => self.emit(Insn::Ldar(r)),
                    Loc::Env { depth, slot, .. } => self.emit(Insn::LdaEnv { depth, slot }),
                    _ => {}
                }
                let n = self.name_const(name);
                self.emit(Insn::ThrowIfHole(n));
            }
            if kind.is_immutable() {
                if kind == BindKind::FuncName && !self.fs.strict {
                    self.emit(Insn::Ldar(tmp));
                    self.fs.next_reg -= 1;
                    return Ok(false);
                }
                let n = self.name_const(name);
                self.emit(Insn::ThrowConstAssign(n));
            }
            self.emit(Insn::Ldar(tmp));
            self.fs.next_reg -= 1;
        }
        Ok(true)
    }
}

fn needs_tdz_init(kind: BindKind) -> bool {
    matches!(
        kind,
        BindKind::Let | BindKind::Const | BindKind::Class | BindKind::ClassInner | BindKind::Import
    )
}

fn patch(insn: &mut Insn, target: u32) {
    match insn {
        Insn::Jump(t)
        | Insn::JumpIfTrue(t)
        | Insn::JumpIfFalse(t)
        | Insn::JumpIfNullish(t)
        | Insn::JumpIfNotNullish(t)
        | Insn::JumpIfUndefined(t)
        | Insn::JumpIfNotUndefined(t)
        | Insn::JumpIfObject(t)
        | Insn::JumpIfNotHole(t)
        | Insn::ResumeIsReturn(t)
        | Insn::IterStep { done: t, .. }
        | Insn::ForInNext { done: t, .. }
        | Insn::JumpIfIntEq { target: t, .. } => *t = target,
        _ => {}
    }
}
