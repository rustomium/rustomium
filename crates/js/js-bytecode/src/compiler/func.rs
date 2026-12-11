//! Functions, scripts and eval code
//! ([§10.2.11 FunctionDeclarationInstantiation](https://tc39.es/ecma262/#sec-functiondeclarationinstantiation),
//! [§16.1.7 GlobalDeclarationInstantiation](https://tc39.es/ecma262/#sec-globaldeclarationinstantiation),
//! [§19.2.1.3 EvalDeclarationInstantiation](https://tc39.es/ecma262/#sec-evaldeclarationinstantiation)).

use std::rc::Rc;

use oxide_js_parser::ast::{FuncId, FunctionBody, FunctionKind, PatKind, StmtId};
use oxide_js_parser::atom::Atom;

use super::{CResult, Compiler, FuncState, err};
use crate::code::{BindKind, CodeBlock, CodeKind, Constant, GlobalDecls, Insn};
use crate::scope::{ArgumentsKind, BindName, ScopeKey};
use crate::string::JsStr;

impl Compiler<'_> {
    /// Compiles a function and returns its code block.
    pub(super) fn compile_function(
        &mut self,
        fid: FuncId,
        name: Option<JsStr>,
    ) -> CResult<Rc<CodeBlock>> {
        self.compile_function_span(fid, name, None)
    }

    /// Compiles a function, or makes a stub that compiles it on its first
    /// call when this compiler keeps its program (see [`super::lazy`]).
    pub(super) fn compile_function_span(
        &mut self,
        fid: FuncId,
        name: Option<JsStr>,
        span_override: Option<(u32, u32)>,
    ) -> CResult<Rc<CodeBlock>> {
        match &self.unit {
            Some(unit) => {
                let lazy = super::LazyCode::new(unit.clone(), fid, name.clone(), span_override);
                Ok(self.function_stub(fid, name, span_override, lazy))
            }
            None => self.compile_function_now(fid, name, span_override),
        }
    }

    /// The name, `length`, kind and `[[Construct]]`-ness of function `fid`.
    fn function_header(&self, fid: FuncId, name: Option<JsStr>) -> (JsStr, u32, CodeKind, bool) {
        let ast = self.ast;
        let f = &ast[fid];
        let kind = match f.kind {
            FunctionKind::Normal => CodeKind::Normal,
            FunctionKind::Arrow => CodeKind::Arrow,
            FunctionKind::Method => CodeKind::Method,
            FunctionKind::Getter => CodeKind::Getter,
            FunctionKind::Setter => CodeKind::Setter,
            FunctionKind::ClassConstructor => CodeKind::ClassConstructor,
            FunctionKind::DerivedConstructor => CodeKind::DerivedConstructor,
        };
        let name = name
            .or_else(|| f.name.map(|n| self.atom_str(n.name)))
            .unwrap_or_else(JsStr::empty);
        let length = f
            .params
            .iter()
            .take_while(|&&p| !matches!(ast[p].kind, PatKind::Assign { .. }))
            .count() as u32;
        let is_constructor = match f.kind {
            FunctionKind::Normal => !f.is_async && !f.is_generator,
            FunctionKind::ClassConstructor | FunctionKind::DerivedConstructor => true,
            _ => false,
        };
        (name, length, kind, is_constructor)
    }

    /// A code block without instructions for function `fid`, compiled by
    /// the VM through `lazy` on its first call.
    fn function_stub(
        &self,
        fid: FuncId,
        name: Option<JsStr>,
        span_override: Option<(u32, u32)>,
        lazy: super::LazyCode,
    ) -> Rc<CodeBlock> {
        let f = &self.ast[fid];
        let (name, length, kind, is_constructor) = self.function_header(fid, name);
        let jit = crate::code::JitInfo::default();
        jit.state.set(crate::code::JitInfo::FAILED);
        Rc::new(CodeBlock {
            name,
            kind,
            strict: f.strict,
            is_async: f.is_async,
            is_generator: f.is_generator,
            length,
            insns: Vec::new(),
            consts: Vec::new(),
            handlers: Vec::new(),
            num_regs: 0,
            ics: Box::default(),
            keyed: Box::default(),
            alloc: Box::default(),
            source: self.source.clone(),
            span: span_override.unwrap_or((f.span.start, f.span.end)),
            positions: Box::default(),
            is_constructor,
            has_fields: false,
            jit,
            lazy: Some(Box::new(lazy)),
        })
    }

    /// Compiles function `fid` now.
    pub(super) fn compile_function_now(
        &mut self,
        fid: FuncId,
        name: Option<JsStr>,
        span_override: Option<(u32, u32)>,
    ) -> CResult<Rc<CodeBlock>> {
        self.check_stack()?;
        let ast = self.ast;
        let f = &ast[fid];
        let kind = match f.kind {
            FunctionKind::Normal => CodeKind::Normal,
            FunctionKind::Arrow => CodeKind::Arrow,
            FunctionKind::Method => CodeKind::Method,
            FunctionKind::Getter => CodeKind::Getter,
            FunctionKind::Setter => CodeKind::Setter,
            FunctionKind::ClassConstructor => CodeKind::ClassConstructor,
            FunctionKind::DerivedConstructor => CodeKind::DerivedConstructor,
        };
        let ps = self
            .res
            .scope(ScopeKey::FuncParams(fid))
            .ok_or_else(|| err("function without scope"))?;
        let saved = std::mem::replace(&mut self.fs, FuncState::new(kind, f.strict, ps));
        self.fs.is_async = f.is_async;
        self.fs.is_generator = f.is_generator;
        self.fs.func = Some(fid);
        let result = self.function_body(fid, ps);
        let (name, length, _, is_constructor) = self.function_header(fid, name);
        let span = span_override.unwrap_or((f.span.start, f.span.end));
        let code = match result {
            Ok(()) => Ok(self.finish_function(name, length, span, is_constructor)),
            Err(e) => Err(e),
        };
        self.fs = saved;
        code
    }

    fn function_body(&mut self, fid: FuncId, ps: u32) -> CResult<()> {
        let ast = self.ast;
        let f = &ast[fid];
        self.enter_scope_fresh(ps)?;
        let derived = f.kind == FunctionKind::DerivedConstructor;
        let scope = self.res.scopes[ps as usize].clone();
        // Special bindings.
        if scope.find(BindName::This).is_some() {
            if derived {
                self.emit(Insn::LdaHole);
            } else {
                self.emit(Insn::LdaThisArg);
            }
            self.store_binding(BindName::This, true)?;
        }
        if scope.find(BindName::NewTarget).is_some() {
            self.emit(Insn::LdaNewTarget);
            self.store_binding(BindName::NewTarget, true)?;
        }
        if scope.find(BindName::Func).is_some() {
            self.emit(Insn::LdaFunc);
            self.store_binding(BindName::Func, true)?;
        }
        if let Some(n) = f.name
            && let Some(i) = scope.find(BindName::Atom(n.name))
            && scope.bindings[i].kind == BindKind::FuncName
        {
            self.emit(Insn::LdaFunc);
            self.store_binding(BindName::Atom(n.name), true)?;
        }
        if f.kind == FunctionKind::ClassConstructor {
            let fr = self.alloc_reg()?;
            self.emit(Insn::LdaFunc);
            self.emit(Insn::Star(fr));
            self.emit(Insn::LdaThisArg);
            self.emit(Insn::InitFields { func: fr });
            self.fs.next_reg -= 1;
        }
        // `arguments`.
        match scope.arguments {
            ArgumentsKind::None => {}
            ArgumentsKind::Unmapped => {
                self.emit(Insn::CreateUnmappedArguments);
                self.store_binding(BindName::Atom(Atom::ARGUMENTS), true)?;
            }
            ArgumentsKind::Mapped => {
                let mut names = Vec::new();
                for &p in f.params.iter() {
                    if let PatKind::Ident(a) = ast[p].kind {
                        names.push(a);
                    }
                }
                let mut slots = vec![u32::MAX; names.len()];
                let mut seen = Vec::new();
                for i in (0..names.len()).rev() {
                    if seen.contains(&names[i]) {
                        continue;
                    }
                    seen.push(names[i]);
                    if let Some(b) = scope.find(BindName::Atom(names[i])) {
                        slots[i] = scope.bindings[b].slot;
                    }
                }
                let c = self.add_const(Constant::ArgMap(slots.into()));
                self.emit(Insn::CreateMappedArguments(c));
                self.store_binding(BindName::Atom(Atom::ARGUMENTS), true)?;
            }
        }
        // Parameters.
        for (i, &p) in f.params.iter().enumerate() {
            self.emit(Insn::LdaArg(i as u32));
            self.bind_pattern(p, true)?;
        }
        if let Some(r) = f.rest {
            self.emit(Insn::CreateRest(f.params.len() as u32));
            self.bind_pattern(r, true)?;
        }
        // Separate var environment when parameters have expressions.
        if let Some(bs) = self.res.scope(ScopeKey::FuncBody(fid)) {
            self.enter_scope_fresh(bs)?;
            let body_scope = self.res.scopes[bs as usize].clone();
            for b in &body_scope.bindings {
                if let (BindName::Atom(a), BindKind::Var) = (b.name, b.kind)
                    && scope.find(BindName::Atom(a)).is_some()
                {
                    self.fs.scope = ps;
                    self.load_binding(BindName::Atom(a));
                    self.fs.scope = bs;
                    self.store_binding(BindName::Atom(a), true)?;
                }
            }
        }
        let stmts: &[StmtId] = match &f.body {
            FunctionBody::Block(b) => b,
            FunctionBody::Expr(_) => &[],
        };
        self.hoist_functions(stmts)?;
        if derived {
            let l = self.new_label();
            self.fs.derived_ret = Some((l, self.fs.env_depth, self.fs.scope));
        }
        if f.is_generator {
            self.emit(Insn::GeneratorStart);
        }
        match &f.body {
            FunctionBody::Block(b) => {
                self.scoped_stmts(b)?;
                self.emit(Insn::LdaUndefined);
                self.emit_return()?;
            }
            FunctionBody::Expr(e) => {
                self.expr(*e)?;
                self.emit_return()?;
            }
        }
        self.emit_derived_return_block();
        Ok(())
    }

    /// Instantiates top-level function declarations of a function body.
    fn hoist_functions(&mut self, stmts: &[StmtId]) -> CResult<()> {
        let mut funcs = Vec::new();
        crate::scope::top_level_functions(self.ast, stmts, &mut funcs);
        for f in funcs {
            let Some(n) = self.ast[f].name else { continue };
            self.closure(f, None)?;
            self.store_binding(BindName::Atom(n.name), true)?;
        }
        Ok(())
    }

    fn decls_of(&self, body: &[StmtId]) -> (GlobalDecls, Vec<FuncId>) {
        let ast = self.ast;
        let mut vars = Vec::new();
        for &s in body {
            crate::scope::var_names(ast, s, &mut vars);
        }
        let mut funcs = Vec::new();
        crate::scope::top_level_functions(ast, body, &mut funcs);
        // functionsToInitialize: the last declaration of each name wins.
        let mut seen: Vec<Atom> = Vec::new();
        let mut to_init = Vec::new();
        for &f in funcs.iter().rev() {
            if let Some(n) = ast[f].name
                && !seen.contains(&n.name)
            {
                seen.push(n.name);
                to_init.push(f);
            }
        }
        to_init.reverse();
        let mut lex = Vec::new();
        crate::scope::lexical_decls(ast, body, true, &mut lex);
        let mut decls = GlobalDecls::default();
        for f in &to_init {
            if let Some(n) = ast[*f].name {
                decls.functions.push(self.atom_str(n.name));
            }
        }
        for v in vars {
            let s = self.atom_str(v);
            if !decls.functions.contains(&s) && !decls.vars.contains(&s) {
                decls.vars.push(s);
            }
        }
        for d in lex {
            decls
                .lexicals
                .push((self.atom_str(d.name), d.kind == BindKind::Const));
        }
        for &a in &self.res.annex_b_names {
            let s = self.atom_str(a);
            if !decls.annex_b_functions.contains(&s) {
                decls.annex_b_functions.push(s);
            }
        }
        (decls, to_init)
    }

    pub(super) fn script_body(&mut self, body: &[StmtId]) -> CResult<()> {
        let c = self.alloc_reg()?;
        self.emit(Insn::LdaUndefined);
        self.emit(Insn::Star(c));
        self.fs.completion = Some(c);
        self.fs.scope = 0;
        let (decls, funcs) = self.decls_of(body);
        let k = self.add_const(Constant::GlobalDecls(Rc::new(decls)));
        self.emit(Insn::DeclareGlobals(k));
        for f in funcs {
            let n = self.ast[f].name.map(|n| n.name).unwrap_or(Atom::EMPTY);
            self.closure(f, None)?;
            let name = self.atom_const(n);
            self.emit(Insn::DeclareGlobalFunc { name });
        }
        self.stmts(body)?;
        self.emit(Insn::Ldar(c));
        self.emit(Insn::Return);
        Ok(())
    }

    pub(super) fn eval_body(&mut self, body: &[StmtId], strict: bool) -> CResult<()> {
        let c = self.alloc_reg()?;
        self.emit(Insn::LdaUndefined);
        self.emit(Insn::Star(c));
        self.fs.completion = Some(c);
        let (decls, funcs) = self.decls_of(body);
        if !strict {
            let k = self.add_const(Constant::GlobalDecls(Rc::new(decls)));
            self.emit(Insn::DeclareEvalVars(k));
        }
        self.enter_scope(0)?;
        for f in funcs {
            let n = self.ast[f].name.map(|n| n.name).unwrap_or(Atom::EMPTY);
            self.closure(f, None)?;
            if strict {
                self.store_binding(BindName::Atom(n), true)?;
            } else {
                let name = self.atom_const(n);
                self.emit(Insn::DeclareEvalFunc { name });
            }
        }
        self.stmts(body)?;
        self.emit(Insn::Ldar(c));
        self.emit(Insn::Return);
        Ok(())
    }
}
