//! Statements and declarations
//! ([§14](https://tc39.es/ecma262/#sec-ecmascript-language-statements-and-declarations)).

use super::{BindKind, Cover, LabelKind, PResult, Parser, ScopeKind};
use crate::Goal;
use crate::ast::{
    CatchClause, Declarator, ExprKind, ForHead, ForInit, Ident, PatKind, StmtId, StmtKind,
    SwitchCase, VarDecl, VarKind,
};
use crate::atom::Atom;
use crate::lexer::{T, Token};

impl Parser<'_> {
    /// Looks two tokens ahead.
    pub(crate) fn peek2(&mut self) -> (Token, Token) {
        let save = self.lx.pos;
        let eof = Token {
            kind: T::Eof,
            ..self.tok
        };
        let a = self.lx.next_token().unwrap_or(eof);
        let b = self.lx.next_token().unwrap_or(eof);
        self.lx.pos = save;
        (a, b)
    }

    /// Looks `n` tokens ahead (`n >= 1`).
    pub(crate) fn peek_nth(&mut self, n: usize) -> Token {
        let save = self.lx.pos;
        let mut t = Token {
            kind: T::Eof,
            ..self.tok
        };
        for _ in 0..n {
            match self.lx.next_token() {
                Ok(x) => t = x,
                Err(_) => {
                    t.kind = T::Eof;
                    break;
                }
            }
        }
        self.lx.pos = save;
        t
    }

    /// Whether `let` at the current token starts a `LexicalDeclaration`.
    pub(crate) fn is_let_declaration(&mut self) -> bool {
        if !self.at_contextual(Atom::LET) {
            return false;
        }
        let n = self.peek();
        match n.kind {
            T::LBracket | T::LBrace | T::Ident => true,
            T::In | T::Instanceof => false,
            k => k.is_keyword(),
        }
    }

    /// Whether the current token starts a `using` declaration
    /// (`using x` / `await using x`); returns the number of keyword tokens.
    fn using_declaration_start(&mut self, in_for: bool) -> Option<usize> {
        if self.at_contextual(Atom::USING) {
            let (a, b) = self.peek2();
            if a.kind == T::Ident && !a.nl_before {
                if a.atom == Atom::OF && !a.escaped && in_for {
                    // `for (using of …)`: a declaration only for `using of =` and
                    // `using of ;` (ForInOfStatement's `[lookahead ≠ using of]`
                    // makes `for (using of of …)` an expression head).
                    let decl = matches!(b.kind, T::Eq | T::Semi);
                    return decl.then_some(1);
                }
                return Some(1);
            }
            return None;
        }
        if self.at_contextual(Atom::AWAIT) && self.ctx.is_async {
            let (a, b) = self.peek2();
            if a.kind == T::Ident
                && a.atom == Atom::USING
                && !a.escaped
                && !a.nl_before
                && b.kind == T::Ident
                && !b.nl_before
            {
                if in_for && b.atom == Atom::OF && !b.escaped {
                    // `for (await using of of …)` declares `of`.
                    let c = self.peek_nth(3);
                    let decl = (c.kind == T::Ident && c.atom == Atom::OF && !c.escaped)
                        || matches!(c.kind, T::Eq | T::Semi);
                    return decl.then_some(2);
                }
                return Some(2);
            }
        }
        None
    }

    /// `StatementListItem` ([§14.2](https://tc39.es/ecma262/#prod-StatementListItem)).
    pub(crate) fn parse_statement_list_item(&mut self) -> PResult<StmtId> {
        let start = self.tok.start;
        match self.tok.kind {
            T::Function => {
                self.enter()?;
                let s = self.parse_function_declaration(start, false, false);
                self.leave();
                s
            }
            T::Class => {
                let c = self.parse_class(true, false)?;
                let span = self.ast[c].span;
                Ok(self.ast.stmt(span, StmtKind::Class(c)))
            }
            T::Const => self.parse_lexical_statement(VarKind::Const),
            T::Ident => {
                if self.is_let_declaration() {
                    return self.parse_lexical_statement(VarKind::Let);
                }
                if self.at_contextual(Atom::ASYNC) {
                    let n = self.peek();
                    if n.kind == T::Function && !n.nl_before {
                        self.next()?;
                        self.enter()?;
                        let s = self.parse_function_declaration(start, true, false);
                        self.leave();
                        return s;
                    }
                }
                if let Some(n) = self.using_declaration_start(false) {
                    let kind = if n == 2 {
                        VarKind::AwaitUsing
                    } else {
                        VarKind::Using
                    };
                    return self.parse_lexical_statement(kind);
                }
                self.parse_statement(false, true)
            }
            _ => self.parse_statement(false, true),
        }
    }

    fn parse_lexical_statement(&mut self, kind: VarKind) -> PResult<StmtId> {
        let start = self.tok.start;
        if matches!(kind, VarKind::Using | VarKind::AwaitUsing) {
            if self.goal == Goal::Script && self.current_scope_kind() == ScopeKind::Top {
                return self.error(
                    "using declarations are not allowed at the top level of scripts",
                    self.tok.span(),
                );
            }
            if self.in_case_clause {
                return self.error(
                    "using declarations are not allowed directly in switch cases",
                    self.tok.span(),
                );
            }
        }
        let decl = self.parse_var_list(kind, false)?;
        self.semicolon()?;
        let span = self.span_from(start);
        Ok(self.ast.stmt(span, StmtKind::Var(decl)))
    }

    /// Parses `var`/`let`/`const`/`using` declarators (the current token is
    /// the keyword). In `for` heads initializers are checked by the caller.
    pub(crate) fn parse_var_list(&mut self, kind: VarKind, in_for: bool) -> PResult<VarDecl> {
        let start = self.tok.start;
        self.next()?;
        if kind == VarKind::AwaitUsing {
            self.next()?; // using
        }
        let bind = if kind == VarKind::Var {
            BindKind::Var
        } else {
            BindKind::Lexical
        };
        let mark = self.bufs.decls.len();
        loop {
            let dstart = self.tok.start;
            let target = if matches!(kind, VarKind::Using | VarKind::AwaitUsing) {
                let id = self.binding_identifier()?;
                self.ast.pat(id.span, PatKind::Ident(id.name))
            } else {
                self.parse_binding_target()?
            };
            self.declare_pattern(target, bind, false)?;
            let init = if self.eat(T::Eq)? {
                Some(self.parse_assign()?)
            } else {
                if !in_for {
                    self.check_initializer_present(kind, target)?;
                }
                None
            };
            let d = Declarator {
                span: self.span_from(dstart),
                target,
                init,
            };
            self.bufs.decls.push(d);
            if !self.eat(T::Comma)? {
                break;
            }
        }
        Ok(VarDecl {
            span: self.span_from(start),
            kind,
            declarations: super::take_from(&mut self.bufs.decls, mark),
        })
    }

    fn check_initializer_present(&self, kind: VarKind, target: crate::ast::PatId) -> PResult<()> {
        let span = self.ast[target].span;
        if kind != VarKind::Var && kind != VarKind::Let {
            return self.error("missing initializer in declaration", span);
        }
        if !matches!(self.ast[target].kind, PatKind::Ident(_)) {
            return self.error("missing initializer in destructuring declaration", span);
        }
        Ok(())
    }

    /// `Statement` ([§14](https://tc39.es/ecma262/#prod-Statement)).
    /// `fn_ok`: Annex B.3.3 function declaration as `if` body;
    /// `labelled_fn_ok`: labelled function declarations allowed (B.3.1).
    pub(crate) fn parse_statement(&mut self, fn_ok: bool, labelled_fn_ok: bool) -> PResult<StmtId> {
        self.enter()?;
        let r = self.parse_statement_inner(fn_ok, labelled_fn_ok);
        self.leave();
        r
    }

    fn parse_statement_inner(&mut self, fn_ok: bool, labelled_fn_ok: bool) -> PResult<StmtId> {
        let start = self.tok.start;
        match self.tok.kind {
            T::LBrace => self.parse_block(),
            T::Var => {
                let decl = self.parse_var_list(VarKind::Var, false)?;
                self.semicolon()?;
                let span = self.span_from(start);
                Ok(self.ast.stmt(span, StmtKind::Var(decl)))
            }
            T::Semi => {
                self.next()?;
                Ok(self.ast.stmt(self.span_from(start), StmtKind::Empty))
            }
            T::If => self.parse_if(),
            T::For => self.parse_for(),
            T::While => {
                self.next()?;
                self.expect(T::LParen)?;
                let test = self.with_in(|p| p.parse_expression())?;
                self.expect(T::RParen)?;
                let body = self.parse_loop_body(start)?;
                Ok(self
                    .ast
                    .stmt(self.span_from(start), StmtKind::While { test, body }))
            }
            T::Do => {
                self.next()?;
                let body = self.parse_loop_body(start)?;
                self.expect(T::While)?;
                self.expect(T::LParen)?;
                let test = self.with_in(|p| p.parse_expression())?;
                self.expect(T::RParen)?;
                // §12.10.1: a semicolon is inserted after do-while if missing.
                self.eat(T::Semi)?;
                Ok(self
                    .ast
                    .stmt(self.span_from(start), StmtKind::DoWhile { body, test }))
            }
            T::Continue | T::Break => self.parse_break_continue(),
            T::Return => {
                if !self.ctx.in_function {
                    return self.error(
                        "return statement is only valid inside functions",
                        self.tok.span(),
                    );
                }
                self.next()?;
                let arg = if self.can_insert_semicolon() {
                    None
                } else {
                    Some(self.with_in(|p| p.parse_expression())?)
                };
                self.semicolon()?;
                Ok(self.ast.stmt(self.span_from(start), StmtKind::Return(arg)))
            }
            T::With => {
                if self.ctx.strict {
                    return self.error(
                        "strict mode code may not include a with statement",
                        self.tok.span(),
                    );
                }
                self.next()?;
                self.expect(T::LParen)?;
                let object = self.with_in(|p| p.parse_expression())?;
                self.expect(T::RParen)?;
                let body = self.parse_statement(false, false)?;
                Ok(self
                    .ast
                    .stmt(self.span_from(start), StmtKind::With { object, body }))
            }
            T::Switch => self.parse_switch(),
            T::Throw => {
                self.next()?;
                if self.tok.nl_before {
                    return self.error("illegal newline after throw", self.tok.span());
                }
                let e = self.with_in(|p| p.parse_expression())?;
                self.semicolon()?;
                Ok(self.ast.stmt(self.span_from(start), StmtKind::Throw(e)))
            }
            T::Try => self.parse_try(),
            T::Debugger => {
                self.next()?;
                self.semicolon()?;
                Ok(self.ast.stmt(self.span_from(start), StmtKind::Debugger))
            }
            T::Function => {
                if fn_ok && !self.ctx.strict {
                    // Annex B.3.3: `if (x) function f() {}` behaves like a block.
                    self.push_scope(ScopeKind::Block);
                    let s = self.parse_plain_function_declaration(start);
                    self.pop_scope();
                    return s;
                }
                self.error(
                    "function declarations are not allowed in this context (wrap in a block)",
                    self.tok.span(),
                )
            }
            T::Class | T::Const => self.error(
                "lexical declaration cannot appear in a single-statement context",
                self.tok.span(),
            ),
            T::Import => {
                let n = self.peek();
                if matches!(n.kind, T::LParen | T::Dot) {
                    return self.parse_expression_statement();
                }
                self.error(
                    "import declarations may only appear at the top level of a module",
                    self.tok.span(),
                )
            }
            T::Export => self.error(
                "export declarations may only appear at the top level of a module",
                self.tok.span(),
            ),
            T::Ident => {
                let n = self.peek();
                if self.at_contextual(Atom::LET) && n.kind == T::LBracket {
                    return self.error(
                        "lexical declaration cannot appear in a single-statement context",
                        self.tok.span(),
                    );
                }
                if self.at_contextual(Atom::ASYNC) && n.kind == T::Function && !n.nl_before {
                    return self.error(
                        "async functions can only be declared at the top level or inside a block",
                        self.tok.span(),
                    );
                }
                if n.kind == T::Colon {
                    return self.parse_labeled(labelled_fn_ok);
                }
                self.parse_expression_statement()
            }
            _ => self.parse_expression_statement(),
        }
    }

    fn parse_expression_statement(&mut self) -> PResult<StmtId> {
        let start = self.tok.start;
        let e = self.with_in(|p| p.parse_expression())?;
        self.semicolon()?;
        Ok(self.ast.stmt(self.span_from(start), StmtKind::Expr(e)))
    }

    /// A plain (non-generator, non-async) function declaration in an
    /// Annex B position.
    fn parse_plain_function_declaration(&mut self, start: u32) -> PResult<StmtId> {
        let n = self.peek();
        if n.kind == T::Star {
            return self.error(
                "generator declarations are not allowed in this context",
                n.span(),
            );
        }
        self.parse_function_declaration(start, false, false)
    }

    pub(crate) fn parse_block(&mut self) -> PResult<StmtId> {
        let start = self.tok.start;
        self.expect(T::LBrace)?;
        self.push_scope(ScopeKind::Block);
        let body = self.parse_block_items()?;
        self.pop_scope();
        Ok(self.ast.stmt(self.span_from(start), StmtKind::Block(body)))
    }

    /// Statement list items up to and including `}`.
    fn parse_block_items(&mut self) -> PResult<Box<[StmtId]>> {
        let outer_case = std::mem::replace(&mut self.in_case_clause, false);
        let mark = self.bufs.stmts.len();
        while self.tok.kind != T::RBrace {
            if self.tok.kind == T::Eof {
                return self.unexpected();
            }
            let stmt = self.parse_statement_list_item()?;
            self.bufs.stmts.push(stmt);
        }
        self.in_case_clause = outer_case;
        self.next()?;
        Ok(super::take_from(&mut self.bufs.stmts, mark))
    }

    fn parse_if(&mut self) -> PResult<StmtId> {
        let start = self.tok.start;
        self.next()?;
        self.expect(T::LParen)?;
        let test = self.with_in(|p| p.parse_expression())?;
        self.expect(T::RParen)?;
        let consequent = self.parse_statement(true, false)?;
        let alternate = if self.eat(T::Else)? {
            Some(self.parse_statement(true, false)?)
        } else {
            None
        };
        Ok(self.ast.stmt(
            self.span_from(start),
            StmtKind::If {
                test,
                consequent,
                alternate,
            },
        ))
    }

    fn parse_loop_body(&mut self, start: u32) -> PResult<StmtId> {
        self.push_label(None, LabelKind::Loop, start);
        let body = self.parse_statement(false, false);
        self.pop_label();
        body
    }

    fn parse_labeled(&mut self, labelled_fn_ok: bool) -> PResult<StmtId> {
        let start = self.tok.start;
        let label = Ident {
            name: self.tok.atom,
            span: self.tok.span(),
        };
        self.check_label(label.name, label.span)?;
        self.next()?;
        self.next()?; // :
        if self.labels.iter().any(|l| l.name == Some(label.name)) {
            let n = self.lx.atoms.to_string_lossy(label.name);
            return self.error(format!("label '{n}' has already been declared"), label.span);
        }
        let kind = if matches!(self.tok.kind, T::For | T::While | T::Do) {
            LabelKind::Loop
        } else {
            LabelKind::Plain
        };
        let body_start = self.tok.start;
        for l in self.labels.iter_mut().rev() {
            if l.stmt_start == start {
                l.stmt_start = body_start;
                l.kind = kind;
            } else {
                break;
            }
        }
        self.push_label(Some(label.name), kind, body_start);
        let body = if self.tok.kind == T::Function {
            if self.ctx.strict || !labelled_fn_ok {
                return self.error(
                    "labelled function declarations are not allowed here",
                    self.tok.span(),
                );
            }
            self.parse_plain_function_declaration(body_start)
        } else {
            self.parse_statement(false, labelled_fn_ok)
        };
        self.pop_label();
        let body = body?;
        Ok(self
            .ast
            .stmt(self.span_from(start), StmtKind::Labeled { label, body }))
    }

    fn parse_break_continue(&mut self) -> PResult<StmtId> {
        let start = self.tok.start;
        let is_break = self.tok.kind == T::Break;
        let kw = self.tok.span();
        self.next()?;
        let label = if self.tok.kind == T::Ident && !self.tok.nl_before {
            let l = Ident {
                name: self.tok.atom,
                span: self.tok.span(),
            };
            self.check_label(l.name, l.span)?;
            self.next()?;
            Some(l)
        } else {
            None
        };
        match label {
            Some(l) => {
                let found = self.labels.iter().rev().find(|x| x.name == Some(l.name));
                match found {
                    None => {
                        let n = self.lx.atoms.to_string_lossy(l.name);
                        return self.error(format!("undefined label '{n}'"), l.span);
                    }
                    Some(x) if !is_break && x.kind != LabelKind::Loop => {
                        let n = self.lx.atoms.to_string_lossy(l.name);
                        return self.error(
                            format!("label '{n}' does not denote an iteration statement"),
                            l.span,
                        );
                    }
                    _ => {}
                }
            }
            None => {
                let ok = self.labels.iter().any(|x| {
                    x.kind == LabelKind::Loop || (is_break && x.kind == LabelKind::Switch)
                });
                if !ok {
                    let msg = if is_break {
                        "illegal break statement"
                    } else {
                        "illegal continue statement: no surrounding iteration statement"
                    };
                    return self.error(msg, kw);
                }
            }
        }
        self.semicolon()?;
        let span = self.span_from(start);
        Ok(self.ast.stmt(
            span,
            if is_break {
                StmtKind::Break(label)
            } else {
                StmtKind::Continue(label)
            },
        ))
    }

    fn parse_switch(&mut self) -> PResult<StmtId> {
        let start = self.tok.start;
        self.next()?;
        self.expect(T::LParen)?;
        let discriminant = self.with_in(|p| p.parse_expression())?;
        self.expect(T::RParen)?;
        self.expect(T::LBrace)?;
        self.push_scope(ScopeKind::Block);
        self.push_label(None, LabelKind::Switch, start);
        let outer_case = std::mem::replace(&mut self.in_case_clause, true);
        let mut cases = Vec::new();
        let mut has_default = false;
        let r = (|| {
            while self.tok.kind != T::RBrace {
                let cstart = self.tok.start;
                let test = match self.tok.kind {
                    T::Case => {
                        self.next()?;
                        Some(self.with_in(|p| p.parse_expression())?)
                    }
                    T::Default => {
                        if has_default {
                            return self.error(
                                "more than one default clause in switch statement",
                                self.tok.span(),
                            );
                        }
                        has_default = true;
                        self.next()?;
                        None
                    }
                    _ => return self.unexpected(),
                };
                self.expect(T::Colon)?;
                let mut body = Vec::new();
                while !matches!(self.tok.kind, T::Case | T::Default | T::RBrace) {
                    if self.tok.kind == T::Eof {
                        return self.unexpected();
                    }
                    body.push(self.parse_statement_list_item()?);
                }
                cases.push(SwitchCase {
                    span: self.span_from(cstart),
                    test,
                    body: body.into_boxed_slice(),
                });
            }
            self.next()
        })();
        self.in_case_clause = outer_case;
        self.pop_label();
        self.pop_scope();
        r?;
        Ok(self.ast.stmt(
            self.span_from(start),
            StmtKind::Switch {
                discriminant,
                cases: cases.into_boxed_slice(),
            },
        ))
    }

    fn parse_try(&mut self) -> PResult<StmtId> {
        let start = self.tok.start;
        self.next()?;
        let block = self.parse_block()?;
        let handler = if self.tok.kind == T::Catch {
            let cstart = self.tok.start;
            self.next()?;
            if self.eat(T::LParen)? {
                let simple = self.tok.kind == T::Ident;
                self.push_scope(ScopeKind::Catch { simple });
                let param = self.parse_binding_target()?;
                self.declare_pattern(param, BindKind::Lexical, false)?;
                if let PatKind::Ident(n) = self.ast[param].kind {
                    self.set_catch_param(n);
                }
                self.expect(T::RParen)?;
                let bstart = self.tok.start;
                self.expect(T::LBrace)?;
                let items = self.parse_block_items()?;
                self.pop_scope();
                let body = self
                    .ast
                    .stmt(self.span_from(bstart), StmtKind::Block(items));
                Some(CatchClause {
                    span: self.span_from(cstart),
                    param: Some(param),
                    body,
                })
            } else {
                let body = self.parse_block()?;
                Some(CatchClause {
                    span: self.span_from(cstart),
                    param: None,
                    body,
                })
            }
        } else {
            None
        };
        let finalizer = if self.eat(T::Finally)? {
            Some(self.parse_block()?)
        } else {
            None
        };
        if handler.is_none() && finalizer.is_none() {
            return self.error("missing catch or finally after try", self.tok.span());
        }
        Ok(self.ast.stmt(
            self.span_from(start),
            StmtKind::Try {
                block,
                handler,
                finalizer,
            },
        ))
    }

    /// `for`, `for-in`, `for-of`, `for await` ([§14.7.4–14.7.5](https://tc39.es/ecma262/#sec-for-statement)).
    fn parse_for(&mut self) -> PResult<StmtId> {
        let start = self.tok.start;
        self.next()?;
        let mut is_await = false;
        if self.at_contextual(Atom::AWAIT) {
            if !self.ctx.is_async {
                return self.error(
                    "for await is only valid in async functions and modules",
                    self.tok.span(),
                );
            }
            is_await = true;
            self.next()?;
        }
        self.expect(T::LParen)?;
        self.push_scope(ScopeKind::Block);
        let r = self.parse_for_rest(start, is_await);
        self.pop_scope();
        r
    }

    fn parse_for_rest(&mut self, start: u32, is_await: bool) -> PResult<StmtId> {
        let kind = self.tok.kind;
        let is_let = kind == T::Ident && self.is_let_declaration();
        let decl_kind = match kind {
            T::Var => Some(VarKind::Var),
            T::Const => Some(VarKind::Const),
            T::Ident if is_let => Some(VarKind::Let),
            T::Ident => match self.using_declaration_start(true) {
                Some(2) => Some(VarKind::AwaitUsing),
                Some(_) => Some(VarKind::Using),
                None => None,
            },
            _ => None,
        };
        if let Some(kind) = decl_kind {
            self.no_in = true;
            let decl = self.parse_var_list(kind, true);
            self.no_in = false;
            let decl = decl?;
            let is_of = self.at_contextual(Atom::OF);
            if is_of || self.tok.kind == T::In {
                let span = decl.span;
                if decl.declarations.len() != 1 {
                    return self.error(
                        "only one variable may be declared in a for-in/of head",
                        span,
                    );
                }
                let d = decl.declarations[0];
                if let Some(init) = d.init {
                    let annex_b = !is_of
                        && !self.ctx.strict
                        && kind == VarKind::Var
                        && matches!(self.ast[d.target].kind, PatKind::Ident(_));
                    if !annex_b {
                        return self.error(
                            "for-in/of loop variable declaration may not have an initializer",
                            self.ast[init].span,
                        );
                    }
                }
                if !is_of && matches!(kind, VarKind::Using | VarKind::AwaitUsing) {
                    return self.error("using declarations are not allowed in for-in heads", span);
                }
                return self.parse_for_in_of(start, ForHead::Var(decl), is_of, is_await);
            }
            for d in decl.declarations.iter() {
                if d.init.is_none() {
                    self.check_initializer_present(kind, d.target)?;
                }
            }
            return self.parse_for_classic(start, Some(ForInit::Var(decl)), is_await);
        }
        if self.tok.kind == T::Semi {
            return self.parse_for_classic(start, None, is_await);
        }
        let init_start = self.tok.start;
        let starts_with_let = self.at_contextual(Atom::LET);
        let starts_with_async = self.at_contextual(Atom::ASYNC);
        let mut cover = Cover::default();
        self.no_in = true;
        let e = if is_await && starts_with_async && {
            let n = self.peek();
            n.kind == T::Ident && n.atom == Atom::OF && !n.escaped
        } {
            // `for await (async of …)`.
            let span = self.tok.span();
            self.next()?;
            Ok(self.ast.expr(span, ExprKind::Ident(Atom::ASYNC)))
        } else {
            self.parse_assign_cover(&mut cover)
        };
        self.no_in = false;
        let e = e?;
        let is_of = self.at_contextual(Atom::OF);
        if is_of || self.tok.kind == T::In {
            if is_of && starts_with_let {
                return self.error(
                    "the left-hand side of a for-of loop may not start with 'let'",
                    self.ast[e].span,
                );
            }
            if is_of
                && starts_with_async
                && !is_await
                && matches!(self.ast[e].kind, ExprKind::Ident(Atom::ASYNC))
            {
                return self.error(
                    "the left-hand side of a for-of loop may not be 'async'",
                    self.ast[e].span,
                );
            }
            let target = self.assign_target_pat(e, true)?;
            cover.clear_from(init_start);
            return self.parse_for_in_of(start, ForHead::Pat(target), is_of, is_await);
        }
        cover.check()?;
        let init = if self.tok.kind == T::Comma {
            let mut items = vec![e];
            self.no_in = true;
            let r: super::PResult<()> = (|| {
                while self.eat(T::Comma)? {
                    items.push(self.parse_assign()?);
                }
                Ok(())
            })();
            self.no_in = false;
            r?;
            let span = self.span_from(init_start);
            self.ast
                .expr(span, ExprKind::Sequence(items.into_boxed_slice()))
        } else {
            e
        };
        self.parse_for_classic(start, Some(ForInit::Expr(init)), is_await)
    }

    fn parse_for_classic(
        &mut self,
        start: u32,
        init: Option<ForInit>,
        is_await: bool,
    ) -> PResult<StmtId> {
        if is_await {
            return self.error("for await requires an of clause", self.tok.span());
        }
        self.expect(T::Semi)?;
        let test = if self.tok.kind == T::Semi {
            None
        } else {
            Some(self.with_in(|p| p.parse_expression())?)
        };
        self.expect(T::Semi)?;
        let update = if self.tok.kind == T::RParen {
            None
        } else {
            Some(self.with_in(|p| p.parse_expression())?)
        };
        self.expect(T::RParen)?;
        let body = self.parse_loop_body(start)?;
        Ok(self.ast.stmt(
            self.span_from(start),
            StmtKind::For {
                init,
                test,
                update,
                body,
            },
        ))
    }

    fn parse_for_in_of(
        &mut self,
        start: u32,
        left: ForHead,
        is_of: bool,
        is_await: bool,
    ) -> PResult<StmtId> {
        if is_await && !is_of {
            return self.error("for await requires an of clause", self.tok.span());
        }
        self.next()?; // in / of
        let right = if is_of {
            self.with_in(|p| p.parse_assign())?
        } else {
            self.with_in(|p| p.parse_expression())?
        };
        self.expect(T::RParen)?;
        let body = self.parse_loop_body(start)?;
        let span = self.span_from(start);
        Ok(self.ast.stmt(
            span,
            if is_of {
                StmtKind::ForOf {
                    left,
                    right,
                    body,
                    is_await,
                }
            } else {
                StmtKind::ForIn { left, right, body }
            },
        ))
    }
}
