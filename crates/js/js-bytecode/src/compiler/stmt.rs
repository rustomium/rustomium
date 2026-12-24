//! Statements ([§14](https://tc39.es/ecma262/#sec-ecmascript-language-statements-and-declarations)).

use oxide_js_parser::ast::{
    ExprId, ExprKind, ForHead, ForInit, PatKind, StmtId, StmtKind, VarDecl, VarKind,
};
use oxide_js_parser::atom::Atom;

use super::{
    COMPLETION_JUMP, COMPLETION_NORMAL, COMPLETION_RETURN, COMPLETION_THROW, CResult, Compiler,
    Control, JumpTarget,
};
use crate::code::{BinOp, DisposeOp, ErrorKind, Insn, Reg};
use crate::scope::{BindName, ScopeKey};

impl Compiler<'_> {
    pub(super) fn stmts(&mut self, list: &[StmtId]) -> CResult<()> {
        for &s in list {
            self.stmt(s)?;
        }
        Ok(())
    }

    /// Whether loop test `e` is a literal that is always truthy (`1`,
    /// `true`): the loop needs no test.
    fn always_true(&self, e: ExprId) -> bool {
        match self.ast[self.unparen(e)].kind {
            ExprKind::Bool(b) => b,
            ExprKind::Number(n) => n != 0.0 && !n.is_nan(),
            _ => false,
        }
    }

    fn reset_completion(&mut self) {
        if let Some(c) = self.fs.completion {
            self.emit(Insn::LdaUndefined);
            self.emit(Insn::Star(c));
        }
    }

    fn take_labels(&mut self) -> Vec<Atom> {
        std::mem::take(&mut self.fs.pending_labels)
    }

    pub(super) fn stmt(&mut self, s: StmtId) -> CResult<()> {
        let prev = self.set_pos(self.ast[s].span.start);
        let r = self.stmt_inner(s);
        self.set_pos(prev);
        r
    }

    fn stmt_inner(&mut self, s: StmtId) -> CResult<()> {
        self.check_stack()?;
        let ast = self.ast;
        let mark = self.reg_mark();
        match &ast[s].kind {
            StmtKind::Expr(e) => match self.fs.completion {
                Some(c) => {
                    self.expr(*e)?;
                    self.emit(Insn::Star(c));
                }
                None => self.expr_discard(*e)?,
            },
            StmtKind::Block(b) => {
                let labels = self.take_labels();
                let brk = if labels.is_empty() {
                    None
                } else {
                    Some(self.push_breakable(labels, false, false))
                };
                self.block(ScopeKey::Block(s), b)?;
                if let Some(l) = brk {
                    self.pop_breakable(l);
                }
            }
            StmtKind::Empty => {}
            StmtKind::Debugger => self.emit(Insn::Debugger),
            StmtKind::Var(d) => self.var_decl(d)?,
            StmtKind::Function(f) => {
                if self.res.annex_b.contains(f) {
                    self.annex_b_copy(*f)?;
                }
            }
            StmtKind::Class(c) => {
                self.class(*c, None)?;
                if let Some(n) = ast[*c].name {
                    let top = self.is_script_top();
                    self.lexical_init = top;
                    let r = self.store_binding(BindName::Atom(n.name), true);
                    self.lexical_init = false;
                    r?;
                }
            }
            StmtKind::If {
                test,
                consequent,
                alternate,
            } => {
                let labels = self.take_labels();
                let brk = (!labels.is_empty()).then(|| self.push_breakable(labels, false, false));
                self.reset_completion();
                let else_l = self.new_label();
                let end = self.new_label();
                self.expr(*test)?;
                self.emit_jump(Insn::JumpIfFalse(0), else_l);
                self.sub_stmt(*consequent)?;
                if let Some(a) = alternate {
                    self.jump(end);
                    self.bind(else_l);
                    self.sub_stmt(*a)?;
                } else {
                    self.bind(else_l);
                }
                self.bind(end);
                if let Some(l) = brk {
                    self.pop_breakable(l);
                }
            }
            StmtKind::While { test, body } => {
                let labels = self.take_labels();
                self.reset_completion();
                let idx = self.push_breakable(labels, true, true);
                let (brk, cont) = self.breakable_labels(idx);
                self.bind(cont);
                // `while (1)` / `while (true)` (compiled C loops): no test.
                if !self.always_true(*test) {
                    self.expr(*test)?;
                    self.emit_jump(Insn::JumpIfFalse(0), brk);
                }
                self.sub_stmt(*body)?;
                self.jump(cont);
                self.pop_breakable(idx);
            }
            StmtKind::DoWhile { body, test } => {
                let labels = self.take_labels();
                self.reset_completion();
                let idx = self.push_breakable(labels, true, true);
                let (_, cont) = self.breakable_labels(idx);
                let start = self.new_label();
                self.bind(start);
                self.sub_stmt(*body)?;
                self.bind(cont);
                self.expr(*test)?;
                self.emit_jump(Insn::JumpIfTrue(0), start);
                self.pop_breakable(idx);
            }
            StmtKind::For {
                init,
                test,
                update,
                body,
            } => self.for_stmt(s, init.as_ref(), *test, *update, *body)?,
            StmtKind::ForIn { left, right, body } => self.for_in(s, left, *right, *body)?,
            StmtKind::ForOf {
                left,
                right,
                body,
                is_await,
            } => self.for_of(s, left, *right, *body, *is_await)?,
            StmtKind::Continue(label) => {
                let target = self.find_target(label.map(|l| l.name), true);
                if let Some(t) = target {
                    self.jump_out(JumpTarget::Continue(t))?;
                }
            }
            StmtKind::Break(label) => {
                let target = self.find_target(label.map(|l| l.name), false);
                if let Some(t) = target {
                    self.jump_out(JumpTarget::Break(t))?;
                }
            }
            StmtKind::Return(e) => {
                match e {
                    Some(e) => self.expr(*e)?,
                    None => self.emit(Insn::LdaUndefined),
                }
                if self.fs.is_async && self.fs.is_generator && e.is_some() {
                    self.emit(Insn::Await);
                }
                self.emit_return()?;
            }
            StmtKind::With { object, body } => {
                let labels = self.take_labels();
                let brk = (!labels.is_empty()).then(|| self.push_breakable(labels, false, false));
                self.reset_completion();
                self.expr(*object)?;
                let outer = self.fs.scope;
                let ws = self
                    .res
                    .scope(ScopeKey::With(s))
                    .expect("with statements have a scope");
                self.emit(Insn::PushWith);
                self.fs.env_depth += 1;
                self.fs.scope = ws;
                self.sub_stmt(*body)?;
                self.emit(Insn::PopEnv);
                self.fs.env_depth -= 1;
                self.fs.scope = outer;
                if let Some(l) = brk {
                    self.pop_breakable(l);
                }
            }
            StmtKind::Switch {
                discriminant,
                cases,
            } => {
                let labels = self.take_labels();
                self.reset_completion();
                self.expr(*discriminant)?;
                let d = self.alloc_reg()?;
                self.emit(Insn::Star(d));
                let outer = self.fs.scope;
                let sc = self.res.scope(ScopeKey::Switch(s));
                if let Some(sc) = sc {
                    self.enter_scope(sc)?;
                    let all: Vec<StmtId> =
                        cases.iter().flat_map(|c| c.body.iter().copied()).collect();
                    self.hoist_block_functions(&all)?;
                }
                let idx = self.push_breakable(labels, false, true);
                let (brk, _) = self.breakable_labels(idx);
                let case_labels: Vec<_> = cases.iter().map(|_| self.new_label()).collect();
                let mut default = None;
                for (i, c) in cases.iter().enumerate() {
                    match c.test {
                        Some(t) => {
                            self.expr(t)?;
                            self.emit(Insn::Binary {
                                op: crate::code::BinOp::StrictEq,
                                lhs: d,
                            });
                            self.emit_jump(Insn::JumpIfTrue(0), case_labels[i]);
                        }
                        None => default = Some(case_labels[i]),
                    }
                }
                self.jump(default.unwrap_or(brk));
                for (i, c) in cases.iter().enumerate() {
                    self.bind(case_labels[i]);
                    self.stmts(&c.body)?;
                }
                self.pop_breakable(idx);
                if let Some(sc) = sc {
                    self.leave_scope(sc, outer);
                }
            }
            StmtKind::Labeled { label, body } => {
                self.fs.pending_labels.push(label.name);
                let b = *body;
                let is_loop = matches!(
                    ast[b].kind,
                    StmtKind::For { .. }
                        | StmtKind::ForIn { .. }
                        | StmtKind::ForOf { .. }
                        | StmtKind::While { .. }
                        | StmtKind::DoWhile { .. }
                        | StmtKind::Labeled { .. }
                );
                if is_loop {
                    self.stmt(b)?;
                } else {
                    let labels = self.take_labels();
                    let idx = self.push_breakable(labels, false, false);
                    self.stmt(b)?;
                    self.pop_breakable(idx);
                }
            }
            StmtKind::Throw(e) => {
                self.expr(*e)?;
                self.emit(Insn::Throw);
            }
            StmtKind::Try {
                block,
                handler,
                finalizer,
            } => {
                let labels = self.take_labels();
                let brk = (!labels.is_empty()).then(|| self.push_breakable(labels, false, false));
                self.reset_completion();
                self.try_stmt(s, *block, handler.as_ref(), *finalizer)?;
                if let Some(l) = brk {
                    self.pop_breakable(l);
                }
            }
            StmtKind::Import(_) => {}
            StmtKind::Export(e) => self.export_stmt(e)?,
        }
        self.reg_reset(mark);
        Ok(())
    }

    /// A statement in a position where labels do not carry over.
    fn sub_stmt(&mut self, s: StmtId) -> CResult<()> {
        // `if (x) function f(){}` (Annex B.3.3): treat as a block.
        if let StmtKind::Function(_) = &self.ast[s].kind {
            return self.block(ScopeKey::Block(s), &[s]);
        }
        self.stmt(s)
    }

    pub(super) fn is_script_top(&self) -> bool {
        self.fs.scope == 0 && self.fs.kind == crate::code::CodeKind::Script
    }

    pub(super) fn block(&mut self, key: ScopeKey, stmts: &[StmtId]) -> CResult<()> {
        let outer = self.fs.scope;
        let sc = self.res.scope(key);
        if let Some(sc) = sc {
            self.enter_scope(sc)?;
            self.hoist_block_functions(stmts)?;
        }
        self.scoped_stmts(stmts)?;
        if let Some(sc) = sc {
            self.leave_scope(sc, outer);
        }
        Ok(())
    }

    /// Whether `stmts` directly declare `using` bindings: `Some(true)` if
    /// one of them is an `await using`.
    pub(super) fn using_kind(&self, stmts: &[StmtId]) -> Option<bool> {
        let mut found = None;
        for &s in stmts {
            if let StmtKind::Var(d) = &self.ast[s].kind {
                match d.kind {
                    VarKind::AwaitUsing => return Some(true),
                    VarKind::Using => found = Some(false),
                    _ => {}
                }
            }
        }
        found
    }

    /// The statements of a scope that may declare `using` bindings
    /// (blocks, function bodies, modules, static blocks): disposes the
    /// resources when the list completes.
    pub(super) fn scoped_stmts(&mut self, stmts: &[StmtId]) -> CResult<()> {
        match self.using_kind(stmts) {
            Some(is_async) => self.with_using(is_async, false, |this| this.stmts(stmts)),
            None => self.stmts(stmts),
        }
    }

    /// Emits `body` with a fresh DisposeCapability for its `using`
    /// declarations, disposing the resources however `body` completes
    /// ([§9.1.1.1 DisposeResources](https://tc39.es/ecma262/#sec-disposeresources)).
    /// `keep_acc`: acc is an input of `body`.
    pub(super) fn with_using(
        &mut self,
        is_async: bool,
        keep_acc: bool,
        body: impl FnOnce(&mut Self) -> CResult<()>,
    ) -> CResult<()> {
        let stack = self.alloc_reg()?;
        let saved_acc = if keep_acc {
            let t = self.alloc_reg()?;
            self.emit(Insn::Star(t));
            Some(t)
        } else {
            None
        };
        self.emit(Insn::Dispose {
            stack,
            op: DisposeOp::Init,
        });
        self.emit(Insn::Star(stack));
        if let Some(t) = saved_acc {
            self.emit(Insn::Ldar(t));
        }
        let saved = self.fs.using_stack.replace(stack);
        let r = self.try_finally(
            |this| {
                let r = body(this);
                this.fs.using_stack = saved;
                r
            },
            |this, kind, value| this.dispose_resources(stack, kind, value, is_async),
        );
        self.fs.using_stack = saved;
        r
    }

    /// The finally part of a scope with `using` declarations.
    fn dispose_resources(
        &mut self,
        stack: Reg,
        kind: Reg,
        value: Reg,
        is_async: bool,
    ) -> CResult<()> {
        let top = self.new_label();
        let record = self.new_label();
        self.emit_jump(
            Insn::JumpIfIntEq {
                reg: kind,
                value: COMPLETION_THROW,
                target: 0,
            },
            record,
        );
        self.jump(top);
        self.bind(record);
        self.emit(Insn::Ldar(value));
        self.emit(Insn::Dispose {
            stack,
            op: DisposeOp::Error,
        });
        self.bind(top);
        let start = self.pc();
        self.emit(Insn::Dispose {
            stack,
            op: DisposeOp::Step,
        });
        let cont = self.new_label();
        let done = self.new_label();
        self.emit_jump(Insn::JumpIfNotHole(0), cont);
        self.jump(done);
        self.bind(cont);
        if is_async {
            // acc is the capability itself when nothing must be awaited.
            let t = self.alloc_reg()?;
            self.emit(Insn::Star(t));
            self.emit(Insn::Binary {
                op: BinOp::StrictEq,
                lhs: stack,
            });
            self.emit_jump(Insn::JumpIfTrue(0), top);
            self.emit(Insn::Ldar(t));
            self.emit(Insn::Await);
            self.fs.next_reg -= 1;
        }
        self.jump(top);
        let end = self.pc();
        let handler = self.new_label();
        self.add_handler(start, end, handler, self.fs.env_depth);
        self.bind(handler);
        self.emit(Insn::Dispose {
            stack,
            op: DisposeOp::Error,
        });
        self.jump(top);
        self.bind(done);
        self.emit(Insn::Dispose {
            stack,
            op: DisposeOp::Finish,
        });
        Ok(())
    }

    /// AddDisposableResource(acc) for a `using` binding of kind `kind`.
    fn add_disposable(&mut self, kind: VarKind) {
        let op = match kind {
            VarKind::Using => DisposeOp::AddSync,
            VarKind::AwaitUsing => DisposeOp::AddAsync,
            _ => return,
        };
        if let Some(stack) = self.fs.using_stack {
            self.emit(Insn::Dispose { stack, op });
        }
    }

    /// Instantiates block-level function declarations at block entry
    /// ([§14.2.3 BlockDeclarationInstantiation](https://tc39.es/ecma262/#sec-blockdeclarationinstantiation)).
    pub(super) fn hoist_block_functions(&mut self, stmts: &[StmtId]) -> CResult<()> {
        let mut decls = Vec::new();
        crate::scope::lexical_decls(self.ast, stmts, false, &mut decls);
        for d in decls {
            if let Some(f) = d.func {
                let code = self.compile_function(f, None)?;
                let c = self.add_const(crate::code::Constant::Function(code));
                self.emit(Insn::CreateClosure(c));
                self.store_binding(BindName::Atom(d.name), true)?;
            }
        }
        Ok(())
    }

    /// Annex B.3.2.1: when a hoisted block function declaration is
    /// evaluated, copy its value to the var-scoped binding.
    fn annex_b_copy(&mut self, f: oxide_js_parser::ast::FuncId) -> CResult<()> {
        let Some(n) = self.ast[f].name else {
            return Ok(());
        };
        self.load_binding(BindName::Atom(n.name));
        self.store_var_scope(n.name)
    }

    /// Stores acc into the var-scoped binding `name` (skipping block scopes).
    fn store_var_scope(&mut self, name: Atom) -> CResult<()> {
        // Find the nearest var scope.
        let mut s = self.fs.scope;
        loop {
            let scope = &self.res.scopes[s as usize];
            if scope.is_var_scope {
                break;
            }
            match scope.parent {
                Some(p) => s = p,
                None => break,
            }
        }
        let scope = &self.res.scopes[s as usize];
        match scope.ty {
            crate::scope::ScopeType::Script => {
                let n = self.atom_const(name);
                let ic = self.new_ic();
                self.emit(Insn::StaGlobal { name: n, ic });
            }
            crate::scope::ScopeType::Eval if !scope.is_var_scope => {
                let n = self.atom_const(name);
                self.emit(Insn::StaEvalVar { name: n });
            }
            _ => {
                let saved = self.fs.scope;
                self.fs.scope = s;
                let r = self.store_binding(BindName::Atom(name), true);
                self.fs.scope = saved;
                r?;
            }
        }
        Ok(())
    }

    fn var_decl(&mut self, d: &VarDecl) -> CResult<()> {
        let ast = self.ast;
        let is_var = d.kind == VarKind::Var;
        for decl in d.declarations.iter() {
            match decl.init {
                Some(init) => {
                    let name = match &ast[decl.target].kind {
                        PatKind::Ident(a) => Some(*a),
                        _ => None,
                    };
                    if let (Some(n), false) = (name, is_var) {
                        // Lexical: resolve first is not observable.
                        self.named_expr(init, Some(self.atom_str(n)))?;
                    } else if let Some(n) = name {
                        self.named_expr(init, Some(self.atom_str(n)))?;
                    } else {
                        self.expr(init)?;
                    }
                    self.add_disposable(d.kind);
                    self.bind_decl_pattern(decl.target, !is_var)?;
                }
                None => {
                    if !is_var {
                        self.emit(Insn::LdaUndefined);
                        self.bind_decl_pattern(decl.target, true)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Binds acc to a declaration pattern. `init` selects binding
    /// initialization (let/const) over assignment semantics (var).
    pub(super) fn bind_decl_pattern(
        &mut self,
        p: oxide_js_parser::ast::PatId,
        init: bool,
    ) -> CResult<()> {
        let top = init && self.is_script_top();
        self.lexical_init = top;
        let r = self.bind_pattern(p, init);
        self.lexical_init = false;
        r
    }

    // --------------------------------------------------------- control flow

    pub(super) fn push_breakable(
        &mut self,
        labels: Vec<Atom>,
        is_loop: bool,
        unlabeled_break: bool,
    ) -> usize {
        let break_label = self.new_label();
        let continue_label = self.new_label();
        self.fs.control.push(Control::Breakable {
            labels,
            is_loop,
            unlabeled_break,
            break_label,
            continue_label,
            env_depth: self.fs.env_depth,
            iter: None,
        });
        self.fs.control.len() - 1
    }

    pub(super) fn breakable_labels(&self, idx: usize) -> (super::Label, super::Label) {
        match &self.fs.control[idx] {
            Control::Breakable {
                break_label,
                continue_label,
                ..
            } => (*break_label, *continue_label),
            _ => unreachable!("not a breakable control"),
        }
    }

    pub(super) fn pop_breakable(&mut self, idx: usize) {
        let (brk, _) = self.breakable_labels(idx);
        self.fs.control.truncate(idx);
        self.bind(brk);
    }

    fn find_target(&self, label: Option<Atom>, is_continue: bool) -> Option<usize> {
        for (i, c) in self.fs.control.iter().enumerate().rev() {
            if let Control::Breakable {
                labels,
                is_loop,
                unlabeled_break,
                ..
            } = c
            {
                let ok = match label {
                    Some(l) => labels.contains(&l) && (!is_continue || *is_loop),
                    None => {
                        if is_continue {
                            *is_loop
                        } else {
                            *unlabeled_break
                        }
                    }
                };
                if ok {
                    return Some(i);
                }
            }
        }
        None
    }

    fn pop_envs_to(&mut self, depth: u32) {
        for _ in depth..self.fs.env_depth {
            self.emit(Insn::PopEnv);
        }
    }

    /// Closes an iterator on an outward jump.
    fn emit_iter_close(&mut self, iter: Reg, is_async: bool, preserve_acc: bool) -> CResult<()> {
        let tmp = if preserve_acc {
            let t = self.alloc_reg()?;
            self.emit(Insn::Star(t));
            Some(t)
        } else {
            None
        };
        if is_async {
            self.async_iter_close(iter)?;
        } else {
            self.emit(Insn::IterClose { iter });
        }
        if let Some(t) = tmp {
            self.emit(Insn::Ldar(t));
            self.fs.next_reg -= 1;
        }
        Ok(())
    }

    /// AsyncIteratorClose with a normal completion.
    pub(super) fn async_iter_close(&mut self, iter: Reg) -> CResult<()> {
        let skip = self.new_label();
        let name = self.str_const(crate::string::JsStr::from("return"));
        self.emit(Insn::GetMethod { obj: iter, name });
        self.emit_jump(Insn::JumpIfUndefined(0), skip);
        let m = self.alloc_reg()?;
        self.emit(Insn::Star(m));
        self.emit(Insn::Call {
            callee: m,
            this: iter,
            args: m,
            argc: 0,
        });
        self.emit(Insn::Await);
        let msg = self.str_const(crate::string::JsStr::from(
            "iterator return() result is not an object",
        ));
        self.emit(Insn::ThrowIfNotObject(msg));
        self.bind(skip);
        self.fs.next_reg -= 1;
        Ok(())
    }

    /// Emits a `break`/`continue` to `target`, running cleanup of every
    /// control region in between.
    pub(super) fn jump_out(&mut self, target: JumpTarget) -> CResult<()> {
        let idx = match target {
            JumpTarget::Break(i) | JumpTarget::Continue(i) => i,
        };
        let mut i = self.fs.control.len();
        while i > idx + 1 {
            i -= 1;
            match &self.fs.control[i] {
                Control::Finally {
                    kind_reg,
                    label,
                    env_depth,
                    ..
                } => {
                    let (kind_reg, label, env_depth) = (*kind_reg, *label, *env_depth);
                    let Control::Finally { jumps, .. } = &mut self.fs.control[i] else {
                        unreachable!()
                    };
                    let code = match jumps.iter().position(|j| *j == target) {
                        Some(p) => p,
                        None => {
                            jumps.push(target);
                            jumps.len() - 1
                        }
                    } as i32
                        + COMPLETION_JUMP;
                    self.pop_envs_to(env_depth);
                    self.emit(Insn::LdaInt(code));
                    self.emit(Insn::Star(kind_reg));
                    self.jump(label);
                    return Ok(());
                }
                Control::Breakable {
                    iter: Some((it, is_async)),
                    ..
                } => {
                    let (it, a) = (*it, *is_async);
                    self.emit_iter_close(it, a, false)?;
                }
                Control::IterClose {
                    iter,
                    done,
                    is_async,
                } => {
                    let (it, done, a) = (*iter, *done, *is_async);
                    let skip = self.new_label();
                    self.emit(Insn::Ldar(done));
                    self.emit_jump(Insn::JumpIfTrue(0), skip);
                    self.emit(Insn::LdaTrue);
                    self.emit(Insn::Star(done));
                    self.emit_iter_close(it, a, false)?;
                    self.bind(skip);
                }
                _ => {}
            }
        }
        let Control::Breakable {
            break_label,
            continue_label,
            env_depth,
            iter,
            ..
        } = &self.fs.control[idx]
        else {
            unreachable!("jump target is breakable")
        };
        let (brk, cont, depth, iter) = (*break_label, *continue_label, *env_depth, *iter);
        match target {
            JumpTarget::Break(_) => {
                if let Some((it, a)) = iter {
                    self.emit_iter_close(it, a, false)?;
                }
                self.pop_envs_to(depth);
                self.jump(brk);
            }
            JumpTarget::Continue(_) => {
                self.pop_envs_to(depth);
                self.jump(cont);
            }
        }
        Ok(())
    }

    /// Emits a return of acc, routing through enclosing finally blocks and
    /// closing active iterators.
    pub(super) fn emit_return(&mut self) -> CResult<()> {
        let mut i = self.fs.control.len();
        while i > 0 {
            i -= 1;
            match &self.fs.control[i] {
                Control::Finally {
                    kind_reg,
                    value_reg,
                    label,
                    env_depth,
                    ..
                } => {
                    let (k, v, l, d) = (*kind_reg, *value_reg, *label, *env_depth);
                    if let Control::Finally { has_return, .. } = &mut self.fs.control[i] {
                        *has_return = true;
                    }
                    self.emit(Insn::Star(v));
                    self.pop_envs_to(d);
                    self.emit(Insn::LdaInt(COMPLETION_RETURN));
                    self.emit(Insn::Star(k));
                    self.jump(l);
                    return Ok(());
                }
                Control::Breakable {
                    iter: Some((it, a)),
                    ..
                } => {
                    let (it, a) = (*it, *a);
                    self.emit_iter_close(it, a, true)?;
                }
                Control::IterClose {
                    iter,
                    done,
                    is_async,
                } => {
                    let (it, done, a) = (*iter, *done, *is_async);
                    let skip = self.new_label();
                    let t = self.alloc_reg()?;
                    self.emit(Insn::Star(t));
                    self.emit(Insn::Ldar(done));
                    self.emit_jump(Insn::JumpIfTrue(0), skip);
                    self.emit(Insn::LdaTrue);
                    self.emit(Insn::Star(done));
                    self.emit_iter_close(it, a, false)?;
                    self.bind(skip);
                    self.emit(Insn::Ldar(t));
                    self.fs.next_reg -= 1;
                }
                _ => {}
            }
        }
        self.final_return()
    }

    pub(super) fn final_return(&mut self) -> CResult<()> {
        if let Some((label, depth, _)) = self.fs.derived_ret {
            // The [[Construct]] result check happens after the body
            // completes, so it must not be catchable by the body's handlers.
            self.pop_envs_to(depth);
            self.jump(label);
            return Ok(());
        }
        self.emit(Insn::Return);
        Ok(())
    }

    /// Emits the derived-constructor return check block.
    pub(super) fn emit_derived_return_block(&mut self) {
        let Some((label, depth, scope)) = self.fs.derived_ret else {
            return;
        };
        self.bind(label);
        let (saved_scope, saved_depth) = (self.fs.scope, self.fs.env_depth);
        self.fs.scope = scope;
        self.fs.env_depth = depth;
        let ret = self.new_label();
        let load_this = self.new_label();
        self.emit_jump(Insn::JumpIfObject(0), ret);
        self.emit_jump(Insn::JumpIfUndefined(0), load_this);
        self.throw_error(
            ErrorKind::Type,
            "derived class constructor returned a non-object",
        );
        self.bind(load_this);
        self.load_binding(BindName::This);
        self.bind(ret);
        self.emit(Insn::Return);
        self.fs.scope = saved_scope;
        self.fs.env_depth = saved_depth;
    }

    // ---------------------------------------------------------------- loops

    fn for_stmt(
        &mut self,
        s: StmtId,
        init: Option<&ForInit>,
        test: Option<oxide_js_parser::ast::ExprId>,
        update: Option<oxide_js_parser::ast::ExprId>,
        body: StmtId,
    ) -> CResult<()> {
        let labels = self.take_labels();
        self.reset_completion();
        let outer = self.fs.scope;
        let head = self.res.scope(ScopeKey::ForHead(s));
        let mut per_iteration = false;
        if let Some(h) = head {
            self.enter_scope(h)?;
            per_iteration = self.scope_has_env(h)
                && matches!(init, Some(ForInit::Var(d)) if d.kind == VarKind::Let);
        }
        let using = match init {
            Some(ForInit::Var(d)) if matches!(d.kind, VarKind::Using | VarKind::AwaitUsing) => {
                Some(d.kind == VarKind::AwaitUsing)
            }
            _ => None,
        };
        let rest = |this: &mut Self| this.for_loop(labels, init, test, update, body, per_iteration);
        match using {
            Some(is_async) => self.with_using(is_async, false, rest)?,
            None => rest(self)?,
        }
        if let Some(h) = head {
            self.leave_scope(h, outer);
        }
        Ok(())
    }

    /// The part of a `for` statement after entering its head scope.
    fn for_loop(
        &mut self,
        labels: Vec<Atom>,
        init: Option<&ForInit>,
        test: Option<oxide_js_parser::ast::ExprId>,
        update: Option<oxide_js_parser::ast::ExprId>,
        body: StmtId,
        per_iteration: bool,
    ) -> CResult<()> {
        match init {
            Some(ForInit::Var(d)) => self.var_decl(d)?,
            Some(ForInit::Expr(e)) => self.expr(*e)?,
            None => {}
        }
        if per_iteration {
            self.emit(Insn::CopyEnv);
        }
        let idx = self.push_breakable(labels, true, true);
        let (brk, cont) = self.breakable_labels(idx);
        let top = self.new_label();
        self.bind(top);
        if let Some(t) = test
            && !self.always_true(t)
        {
            self.expr(t)?;
            self.emit_jump(Insn::JumpIfFalse(0), brk);
        }
        self.sub_stmt(body)?;
        self.bind(cont);
        if per_iteration {
            self.emit(Insn::CopyEnv);
        }
        if let Some(u) = update {
            self.expr_discard(u)?;
        }
        self.jump(top);
        self.pop_breakable(idx);
        Ok(())
    }

    /// Evaluates the right-hand side of for-in/of with the lexical head
    /// bindings in the TDZ.
    fn for_rhs(&mut self, s: StmtId, right: oxide_js_parser::ast::ExprId) -> CResult<()> {
        let outer = self.fs.scope;
        match self.res.scope(ScopeKey::ForHead(s)) {
            Some(h) => {
                let mark = self.reg_mark();
                self.enter_scope(h)?;
                self.expr(right)?;
                self.leave_scope(h, outer);
                self.reg_reset(mark);
                // Drop the register mapping so the per-iteration scope
                // allocates fresh ones.
                self.fs.binding_regs.retain(|(sc, _), _| *sc != h);
            }
            None => self.expr(right)?,
        }
        Ok(())
    }

    /// Binds acc to the head of a for-in/of iteration.
    fn for_bind(&mut self, s: StmtId, left: &ForHead) -> CResult<Option<u32>> {
        let outer = self.fs.scope;
        match left {
            ForHead::Var(d) => {
                let target = d.declarations[0].target;
                let head = self.res.scope(ScopeKey::ForHead(s));
                if let Some(h) = head {
                    let tmp = self.alloc_reg()?;
                    self.emit(Insn::Star(tmp));
                    self.enter_scope(h)?;
                    self.emit(Insn::Ldar(tmp));
                    self.add_disposable(d.kind);
                    self.bind_pattern(target, true)?;
                    let _ = outer;
                    Ok(Some(h))
                } else {
                    self.bind_pattern(target, d.kind != VarKind::Var)?;
                    Ok(None)
                }
            }
            ForHead::Pat(p) => {
                self.assign_pattern(*p)?;
                Ok(None)
            }
        }
    }

    fn for_in(
        &mut self,
        s: StmtId,
        left: &ForHead,
        right: oxide_js_parser::ast::ExprId,
        body: StmtId,
    ) -> CResult<()> {
        let labels = self.take_labels();
        self.reset_completion();
        // Annex B.3.5: `for (var x = init in o)`.
        if let ForHead::Var(d) = left
            && let Some(init) = d.declarations[0].init
        {
            let name = match &self.ast[d.declarations[0].target].kind {
                PatKind::Ident(a) => Some(self.atom_str(*a)),
                _ => None,
            };
            self.named_expr(init, name)?;
            self.bind_pattern(d.declarations[0].target, false)?;
        }
        self.for_rhs(s, right)?;
        let it = self.alloc_regs(2)?;
        self.emit(Insn::ForInPrepare { dst: it });
        let idx = self.push_breakable(labels, true, true);
        let (brk, cont) = self.breakable_labels(idx);
        self.bind(cont);
        self.emit_jump(Insn::ForInNext { iter: it, done: 0 }, brk);
        let mark = self.reg_mark();
        let outer = self.fs.scope;
        let entered = self.for_bind(s, left)?;
        self.sub_stmt(body)?;
        if let Some(h) = entered {
            self.leave_scope(h, outer);
            self.fs.binding_regs.retain(|(sc, _), _| *sc != h);
        }
        self.reg_reset(mark);
        self.jump(cont);
        self.pop_breakable(idx);
        Ok(())
    }

    fn for_of(
        &mut self,
        s: StmtId,
        left: &ForHead,
        right: oxide_js_parser::ast::ExprId,
        body: StmtId,
        is_await: bool,
    ) -> CResult<()> {
        let labels = self.take_labels();
        self.reset_completion();
        self.for_rhs(s, right)?;
        let it = self.alloc_regs(2)?;
        self.emit(Insn::GetIterator {
            dst: it,
            is_async: is_await,
            lazy: !is_await,
        });
        let idx = self.push_breakable(labels, true, true);
        let (brk, cont) = self.breakable_labels(idx);
        self.bind(cont);
        if is_await {
            self.emit(Insn::LdaUndefined);
            self.emit(Insn::IterNext { iter: it });
            self.emit(Insn::Await);
            let msg = self.str_const(crate::string::JsStr::from(
                "iterator result is not an object",
            ));
            self.emit(Insn::ThrowIfNotObject(msg));
            let r = self.alloc_reg()?;
            self.emit(Insn::Star(r));
            let done = self.str_const(crate::string::JsStr::from("done"));
            let ic = self.new_ic();
            self.emit(Insn::GetNamed {
                obj: r,
                name: done,
                ic,
            });
            self.emit_jump(Insn::JumpIfTrue(0), brk);
            let value = self.str_const(crate::string::JsStr::from("value"));
            let ic = self.new_ic();
            self.emit(Insn::GetNamed {
                obj: r,
                name: value,
                ic,
            });
            self.fs.next_reg -= 1;
        } else {
            self.emit_jump(Insn::IterStep { iter: it, done: 0 }, brk);
        }
        // From here on, abrupt exits close the iterator.
        if let Control::Breakable { iter, .. } = &mut self.fs.control[idx] {
            *iter = Some((it, is_await));
        }
        let region_start = self.pc();
        let mark = self.reg_mark();
        let outer = self.fs.scope;
        let depth = self.fs.env_depth;
        let iteration = |this: &mut Self| -> CResult<()> {
            let entered = this.for_bind(s, left)?;
            this.sub_stmt(body)?;
            if let Some(h) = entered {
                this.leave_scope(h, outer);
                this.fs.binding_regs.retain(|(sc, _), _| *sc != h);
            }
            Ok(())
        };
        match left {
            ForHead::Var(d) if matches!(d.kind, VarKind::Using | VarKind::AwaitUsing) => {
                self.with_using(d.kind == VarKind::AwaitUsing, true, iteration)?;
            }
            _ => iteration(self)?,
        }
        self.reg_reset(mark);
        let region_end = self.pc();
        if let Control::Breakable { iter, .. } = &mut self.fs.control[idx] {
            *iter = None;
        }
        self.jump(cont);
        // Throw inside the body: close the iterator, then rethrow.
        let handler = self.new_label();
        self.add_handler(region_start, region_end, handler, depth);
        self.bind(handler);
        let exc = self.alloc_reg()?;
        self.emit(Insn::Star(exc));
        if is_await {
            // AsyncIteratorClose with a throw completion: errors from
            // `return` are ignored, but the call is awaited.
            let name = self.str_const(crate::string::JsStr::from("return"));
            let done = self.new_label();
            let try_start = self.pc();
            self.emit(Insn::GetMethod { obj: it, name });
            self.emit_jump(Insn::JumpIfUndefined(0), done);
            let m = self.alloc_reg()?;
            self.emit(Insn::Star(m));
            self.emit(Insn::Call {
                callee: m,
                this: it,
                args: m,
                argc: 0,
            });
            self.emit(Insn::Await);
            let try_end = self.pc();
            self.jump(done);
            let ignore = self.new_label();
            self.add_handler(try_start, try_end, ignore, depth);
            self.bind(ignore);
            self.bind(done);
            self.fs.next_reg -= 1;
        } else {
            self.emit(Insn::IterCloseQuiet { iter: it });
        }
        self.emit(Insn::Ldar(exc));
        self.emit(Insn::Throw);
        self.fs.next_reg -= 1;
        self.pop_breakable(idx);
        Ok(())
    }

    // ------------------------------------------------------------------ try

    fn try_stmt(
        &mut self,
        s: StmtId,
        block: StmtId,
        handler: Option<&oxide_js_parser::ast::CatchClause>,
        finalizer: Option<StmtId>,
    ) -> CResult<()> {
        match finalizer {
            Some(f) => self.try_finally(
                |this| this.try_catch(s, block, handler),
                |this, _, _| this.stmt(f),
            ),
            None => self.try_catch(s, block, handler),
        }
    }

    /// The `try` block and `catch` clause of a try statement.
    fn try_catch(
        &mut self,
        s: StmtId,
        block: StmtId,
        handler: Option<&oxide_js_parser::ast::CatchClause>,
    ) -> CResult<()> {
        let depth = self.fs.env_depth;
        let after = self.new_label();
        let start = self.pc();
        self.stmt(block)?;
        let end = self.pc();
        if let Some(h) = handler {
            self.jump(after);
            let catch_l = self.new_label();
            self.add_handler(start, end, catch_l, depth);
            self.bind(catch_l);
            let outer = self.fs.scope;
            let mark = self.reg_mark();
            match (h.param, self.res.scope(ScopeKey::Catch(s))) {
                (Some(p), Some(cs)) => {
                    let tmp = self.alloc_reg()?;
                    self.emit(Insn::Star(tmp));
                    self.enter_scope(cs)?;
                    self.emit(Insn::Ldar(tmp));
                    self.bind_pattern(p, true)?;
                    self.stmt(h.body)?;
                    self.leave_scope(cs, outer);
                }
                _ => self.stmt(h.body)?,
            }
            self.reg_reset(mark);
        }
        self.bind(after);
        Ok(())
    }

    /// Emits `body` protected by a finally part emitted by `fin` (given the
    /// completion kind and value registers), then resumes the completion
    /// of `body` (normal, throw, return or an outward jump).
    pub(super) fn try_finally(
        &mut self,
        body: impl FnOnce(&mut Self) -> CResult<()>,
        fin: impl FnOnce(&mut Self, Reg, Reg) -> CResult<()>,
    ) -> CResult<()> {
        let depth = self.fs.env_depth;
        let kind_reg = self.alloc_reg()?;
        let value_reg = self.alloc_reg()?;
        let label = self.new_label();
        self.fs.control.push(Control::Finally {
            kind_reg,
            value_reg,
            label,
            env_depth: depth,
            jumps: Vec::new(),
            has_return: false,
        });
        let idx = self.fs.control.len() - 1;
        let outer_start = self.pc();
        body(self)?;
        let outer_end = self.pc();
        self.emit(Insn::LdaInt(COMPLETION_NORMAL));
        self.emit(Insn::Star(kind_reg));
        self.jump(label);
        let throw_l = self.new_label();
        self.add_handler(outer_start, outer_end, throw_l, depth);
        self.bind(throw_l);
        self.emit(Insn::Star(value_reg));
        self.emit(Insn::LdaInt(COMPLETION_THROW));
        self.emit(Insn::Star(kind_reg));
        self.bind(label);
        let Control::Finally {
            jumps, has_return, ..
        } = self.fs.control.remove(idx)
        else {
            unreachable!()
        };
        self.fs.control.truncate(idx);
        // The finally block's own completion value is discarded.
        let saved = match self.fs.completion {
            Some(c) => {
                let r = self.alloc_reg()?;
                self.emit(Insn::Ldar(c));
                self.emit(Insn::Star(r));
                Some((c, r))
            }
            None => None,
        };
        fin(self, kind_reg, value_reg)?;
        if let Some((c, r)) = saved {
            self.emit(Insn::Ldar(r));
            self.emit(Insn::Star(c));
        }
        let done = self.new_label();
        self.emit_jump(
            Insn::JumpIfIntEq {
                reg: kind_reg,
                value: COMPLETION_NORMAL,
                target: 0,
            },
            done,
        );
        let not_throw = self.new_label();
        self.emit_jump(
            Insn::JumpIfIntEq {
                reg: kind_reg,
                value: COMPLETION_THROW,
                target: 0,
            },
            not_throw,
        );
        // Fallthrough here means kind is RETURN or a jump; reorder:
        let rest = self.new_label();
        self.jump(rest);
        self.bind(not_throw);
        self.emit(Insn::Ldar(value_reg));
        self.emit(Insn::Throw);
        self.bind(rest);
        if has_return {
            let next = self.new_label();
            self.emit_jump(
                Insn::JumpIfIntEq {
                    reg: kind_reg,
                    value: COMPLETION_RETURN,
                    target: 0,
                },
                next,
            );
            let skip = self.new_label();
            self.jump(skip);
            self.bind(next);
            self.emit(Insn::Ldar(value_reg));
            self.emit_return()?;
            self.bind(skip);
        }
        for (i, target) in jumps.into_iter().enumerate() {
            let next = self.new_label();
            let skip = self.new_label();
            self.emit_jump(
                Insn::JumpIfIntEq {
                    reg: kind_reg,
                    value: COMPLETION_JUMP + i as i32,
                    target: 0,
                },
                next,
            );
            self.jump(skip);
            self.bind(next);
            self.jump_out(target)?;
            self.bind(skip);
        }
        self.bind(done);
        Ok(())
    }
}
