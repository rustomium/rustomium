//! Functions, arrows, methods and classes
//! ([§15](https://tc39.es/ecma262/#sec-ecmascript-language-functions-and-classes)).

use super::{BindKind, Ctx, PResult, Parser, PrivateKind, PrivateScope, ScopeKind};
use crate::Goal;
use crate::ast::{
    Class, ClassElement, ClassId, ExprId, ExprKind, Function, FunctionBody, FunctionKind, Ident,
    MethodKind, PatId, PatKind, PropKey, StmtId, StmtKind,
};
use crate::atom::Atom;
use crate::lexer::T;
use crate::span::Span;

/// Parsed formal parameters.
struct Params {
    params: Vec<PatId>,
    rest: Option<PatId>,
    /// `IsSimpleParameterList`.
    simple: bool,
    /// `BoundNames` with locations.
    names: Vec<(Atom, Span)>,
}

/// Saved per-function parser state.
struct Saved {
    ctx: Ctx,
    labels: Vec<super::Label>,
    positions: (Option<u32>, Option<u32>, Option<u32>),
    no_in: bool,
    in_case_clause: bool,
}

impl Parser<'_> {
    fn enter_function(&mut self, ctx: Ctx) -> Saved {
        let saved = Saved {
            ctx: self.ctx,
            labels: std::mem::take(&mut self.labels),
            positions: (
                self.yield_pos.take(),
                self.await_pos.take(),
                self.await_ident_pos.take(),
            ),
            no_in: self.no_in,
            in_case_clause: std::mem::replace(&mut self.in_case_clause, false),
        };
        self.ctx = ctx;
        saved
    }

    fn leave_function(&mut self, saved: Saved) {
        self.ctx = saved.ctx;
        self.labels = saved.labels;
        self.yield_pos = saved.positions.0;
        self.await_pos = saved.positions.1;
        self.await_ident_pos = saved.positions.2;
        self.no_in = saved.no_in;
        self.in_case_clause = saved.in_case_clause;
    }

    fn function_ctx(&self, kind: FunctionKind, is_async: bool, is_generator: bool) -> Ctx {
        let outer = self.ctx;
        let module = self.goal == Goal::Module;
        if kind == FunctionKind::Arrow {
            return Ctx {
                strict: outer.strict,
                in_function: true,
                is_async,
                is_generator: false,
                await_reserved: module || is_async,
                in_params: false,
                super_prop: outer.super_prop,
                super_call: outer.super_call,
                new_target: outer.new_target,
                no_arguments: outer.no_arguments,
                in_static_block: false,
                in_field_init: false,
            };
        }
        Ctx {
            strict: outer.strict,
            in_function: true,
            is_async,
            is_generator,
            await_reserved: module || is_async,
            in_params: false,
            super_prop: kind != FunctionKind::Normal,
            super_call: kind == FunctionKind::DerivedConstructor,
            new_target: true,
            no_arguments: false,
            in_static_block: false,
            in_field_init: false,
        }
    }

    /// Validates parameter names once the function's strictness is known
    /// ([§15.2.1](https://tc39.es/ecma262/#sec-function-definitions-static-semantics-early-errors)).
    fn check_params(
        &self,
        names: &[(Atom, Span)],
        simple: bool,
        kind: FunctionKind,
        became_strict: bool,
    ) -> PResult<()> {
        let strict = self.ctx.strict;
        let allow_dups = !strict && simple && kind == FunctionKind::Normal;
        if !allow_dups {
            for (i, (a, span)) in names.iter().enumerate() {
                if names[..i].iter().any(|(b, _)| b == a) {
                    let n = self.lx.atoms.to_string_lossy(*a);
                    return self.error(format!("duplicate parameter name '{n}'"), *span);
                }
            }
        }
        if became_strict {
            for &(a, span) in names {
                self.check_strict_binding_name(a, span)?;
            }
        }
        Ok(())
    }

    /// Strict-mode restrictions on a binding name (applied retroactively
    /// when a `"use strict"` directive makes a function strict).
    fn check_strict_binding_name(&self, a: Atom, span: Span) -> PResult<()> {
        if a == Atom::EVAL || a == Atom::ARGUMENTS || a.is_strict_reserved_word() {
            let n = self.lx.atoms.to_string_lossy(a);
            return self.error(
                format!("'{n}' is not a valid binding name in strict mode"),
                span,
            );
        }
        Ok(())
    }

    /// `FormalParameters`; declares the names in the current (function) scope.
    fn parse_formal_params(&mut self, kind: FunctionKind) -> PResult<Params> {
        let open = self.tok.span();
        self.expect(T::LParen)?;
        let mut params = Vec::new();
        let mut rest = None;
        self.with_in(|p| {
            while p.tok.kind != T::RParen {
                if p.eat(T::Ellipsis)? {
                    rest = Some(p.parse_binding_target()?);
                    if p.tok.kind != T::RParen {
                        return p
                            .error("rest parameter must be last formal parameter", p.tok.span());
                    }
                    break;
                }
                params.push(p.parse_binding_element()?);
                if p.tok.kind != T::RParen {
                    p.expect(T::Comma)?;
                }
            }
            p.next()
        })?;
        match kind {
            FunctionKind::Getter if !params.is_empty() || rest.is_some() => {
                return self.error("getter must not have any formal parameters", open);
            }
            FunctionKind::Setter if params.len() != 1 || rest.is_some() => {
                return self.error("setter must have exactly one formal parameter", open);
            }
            _ => {}
        }
        let simple = rest.is_none()
            && params
                .iter()
                .all(|&p| matches!(self.ast[p].kind, PatKind::Ident(_)));
        let mut names = Vec::new();
        for &p in params.iter().chain(rest.iter()) {
            self.bound_names(p, &mut names);
        }
        for &(n, s) in &names {
            self.declare(n, s, BindKind::Var, false)?;
        }
        Ok(Params {
            params,
            rest,
            simple,
            names,
        })
    }

    /// Parameters and body of a non-arrow function; `start` is the function's start.
    pub(crate) fn parse_function_rest(
        &mut self,
        start: u32,
        name: Option<Ident>,
        kind: FunctionKind,
        is_async: bool,
        is_generator: bool,
    ) -> PResult<crate::ast::FuncId> {
        self.enter()?;
        let ctx = self.function_ctx(kind, is_async, is_generator);
        let saved = self.enter_function(ctx);
        self.push_scope(ScopeKind::Function);
        self.ctx.in_params = true;
        let Params {
            params,
            rest,
            simple,
            names,
        } = self.parse_formal_params(kind)?;
        self.ctx.in_params = false;
        let was_strict = self.ctx.strict;
        self.no_in = false;
        self.expect(T::LBrace)?;
        let body = self.parse_directives_and_statements(T::RBrace, Some(simple))?;
        self.next()?; // }
        let strict = self.ctx.strict;
        let became_strict = strict && !was_strict;
        self.check_params(&names, simple, kind, became_strict)?;
        if became_strict && let Some(n) = name {
            self.check_strict_binding_name(n.name, n.span)?;
        }
        self.pop_scope();
        self.leave_function(saved);
        self.leave();
        let span = self.span_from(start);
        Ok(self.ast.function(Function {
            span,
            name,
            kind,
            is_async,
            is_generator,
            params: params.into_boxed_slice(),
            rest,
            body: FunctionBody::Block(body.into_boxed_slice()),
            strict,
            simple_params: simple,
        }))
    }

    /// Arrow function body; the current token is `=>`.
    pub(crate) fn parse_arrow_body(
        &mut self,
        start: u32,
        params: Vec<PatId>,
        rest: Option<PatId>,
        is_async: bool,
    ) -> PResult<ExprId> {
        if self.tok.kind != T::Arrow || self.tok.nl_before {
            return self.unexpected();
        }
        self.enter()?;
        self.next()?;
        let ctx = self.function_ctx(FunctionKind::Arrow, is_async, false);
        let no_in = self.no_in;
        let saved = self.enter_function(ctx);
        self.push_scope(ScopeKind::Function);
        let simple = rest.is_none()
            && params
                .iter()
                .all(|&p| matches!(self.ast[p].kind, PatKind::Ident(_)));
        let mut names = Vec::new();
        for &p in params.iter().chain(rest.iter()) {
            self.bound_names(p, &mut names);
        }
        for &(n, s) in &names {
            if is_async && n == Atom::AWAIT {
                return self.error(
                    "'await' is not a valid parameter name in async functions",
                    s,
                );
            }
            self.declare(n, s, BindKind::Var, false)?;
        }
        let was_strict = self.ctx.strict;
        let body = if self.tok.kind == T::LBrace {
            self.no_in = false;
            self.next()?;
            let body = self.parse_directives_and_statements(T::RBrace, Some(simple))?;
            // Do not consume the token after `}` here: the caller decides
            // whether `/` starts a regular expression.
            self.next()?;
            FunctionBody::Block(body.into_boxed_slice())
        } else {
            self.no_in = no_in;
            FunctionBody::Expr(self.parse_assign()?)
        };
        let strict = self.ctx.strict;
        self.check_params(&names, simple, FunctionKind::Arrow, strict && !was_strict)?;
        self.pop_scope();
        self.leave_function(saved);
        self.leave();
        let span = self.span_from(start);
        let f = self.ast.function(Function {
            span,
            name: None,
            kind: FunctionKind::Arrow,
            is_async,
            is_generator: false,
            params: params.into_boxed_slice(),
            rest,
            body,
            strict,
            simple_params: simple,
        });
        Ok(self.ast.expr(span, ExprKind::Arrow(f)))
    }

    /// A method, getter, setter or constructor; the current token is `(`.
    pub(crate) fn parse_method(
        &mut self,
        start: u32,
        kind: FunctionKind,
        is_async: bool,
        is_generator: bool,
    ) -> PResult<crate::ast::FuncId> {
        if self.tok.kind != T::LParen {
            return self.unexpected();
        }
        self.parse_function_rest(start, None, kind, is_async, is_generator)
    }

    /// Function expression; the current token is `function` (after `async`, if any).
    pub(crate) fn parse_function_expression(
        &mut self,
        start: u32,
        is_async: bool,
    ) -> PResult<ExprId> {
        self.expect(T::Function)?;
        let is_generator = self.eat(T::Star)?;
        let name = if self.tok.kind != T::LParen {
            // The name is bound with the expression's own [Yield]/[Await].
            let outer = self.ctx;
            self.ctx.is_generator = is_generator;
            self.ctx.is_async = is_async;
            self.ctx.await_reserved = self.goal == Goal::Module || is_async;
            self.ctx.in_static_block = false;
            let r = self.binding_identifier();
            self.ctx = outer;
            Some(r?)
        } else {
            None
        };
        let f =
            self.parse_function_rest(start, name, FunctionKind::Normal, is_async, is_generator)?;
        let span = self.ast[f].span;
        Ok(self.ast.expr(span, ExprKind::Function(f)))
    }

    /// Function declaration; the current token is `function` (after `async`).
    /// `bind`: how the name is declared in the enclosing scope (`None` for
    /// anonymous `export default function`).
    pub(crate) fn parse_function_declaration(
        &mut self,
        start: u32,
        is_async: bool,
        default_export: bool,
    ) -> PResult<StmtId> {
        self.expect(T::Function)?;
        let is_generator = self.eat(T::Star)?;
        let name = if default_export && self.tok.kind == T::LParen {
            None
        } else {
            Some(self.binding_identifier()?)
        };
        if let Some(n) = name {
            let in_var_scope = matches!(
                self.current_scope_kind(),
                ScopeKind::Function | ScopeKind::Top
            );
            let kind = if in_var_scope {
                if self.goal == Goal::Module && self.current_scope_kind() == ScopeKind::Top {
                    BindKind::Lexical
                } else {
                    BindKind::Function
                }
            } else if self.ctx.strict || is_async || is_generator {
                BindKind::Lexical
            } else {
                BindKind::Function
            };
            self.declare(n.name, n.span, kind, false)?;
        }
        let f =
            self.parse_function_rest(start, name, FunctionKind::Normal, is_async, is_generator)?;
        let span = self.ast[f].span;
        Ok(self.ast.stmt(span, StmtKind::Function(f)))
    }

    // ------------------------------------------------------------- classes

    /// Class declaration or expression; the current token is `class`.
    pub(crate) fn parse_class(&mut self, is_decl: bool, default_export: bool) -> PResult<ClassId> {
        let start = self.tok.start;
        self.enter()?;
        self.next()?;
        let outer_strict = self.ctx.strict;
        self.ctx.strict = true;
        let name = if self.tok.kind == T::Ident {
            Some(self.binding_identifier()?)
        } else if self.tok.kind.is_keyword() && self.tok.kind != T::Extends {
            let n = self.lx.atoms.to_string_lossy(self.tok.atom);
            return self.error(format!("unexpected reserved word '{n}'"), self.tok.span());
        } else {
            None
        };
        if is_decl {
            match name {
                Some(n) => self.declare(n.name, n.span, BindKind::Lexical, false)?,
                None if !default_export => {
                    return self.error("class name required", self.tok.span());
                }
                None => {}
            }
        }
        let super_class = if self.eat(T::Extends)? {
            let mut cover = super::Cover::default();
            let s = self.tok.start;
            let e = self.parse_lhs(&mut cover)?;
            cover.check_from(s)?;
            if self.is_arrow(e) {
                return self.error(
                    "arrow function cannot be a class heritage",
                    self.ast[e].span,
                );
            }
            Some(e)
        } else {
            None
        };
        self.expect(T::LBrace)?;
        self.private.push(PrivateScope::default());
        let mut body = Vec::new();
        let mut has_ctor = false;
        while self.tok.kind != T::RBrace {
            if self.eat(T::Semi)? {
                continue;
            }
            if self.tok.kind == T::Eof {
                return self.unexpected();
            }
            body.push(self.parse_class_element(super_class.is_some(), &mut has_ctor)?);
        }
        self.next()?;
        self.pop_private()?;
        self.ctx.strict = outer_strict;
        self.leave();
        let span = self.span_from(start);
        Ok(self.ast.class(Class {
            span,
            name,
            super_class,
            body: body.into_boxed_slice(),
        }))
    }

    fn parse_class_element(&mut self, derived: bool, has_ctor: &mut bool) -> PResult<ClassElement> {
        let start = self.tok.start;
        // `static` / `async` / `get` / `set` are modifiers unless followed by
        // something that makes them the element name.
        let name_follows = |p: &mut Self| {
            let n = p.peek();
            !matches!(n.kind, T::LParen | T::Eq | T::Semi | T::RBrace | T::Eof)
                && !(n.nl_before && !p.modifier_continues(n.kind))
        };
        let mut is_static = false;
        if self.at_contextual(Atom::STATIC) && name_follows(self) {
            is_static = true;
            self.next()?;
            if self.tok.kind == T::LBrace {
                return self.parse_static_block(start);
            }
        }
        let mut is_async = false;
        let mut is_gen = false;
        let mut accessor = None;
        if self.at_contextual(Atom::ASYNC) && !self.peek().nl_before && name_follows(self) {
            is_async = true;
            self.next()?;
        }
        if self.tok.kind == T::Star {
            is_gen = true;
            self.next()?;
        }
        if !is_async
            && !is_gen
            && (self.at_contextual(Atom::GET) || self.at_contextual(Atom::SET))
            && name_follows(self)
            && self.peek().kind != T::Star
        {
            accessor = Some(self.tok.atom == Atom::GET);
            self.next()?;
        }
        let (key, key_span) = self.parse_property_key(true)?;
        let key_name = match key {
            PropKey::Ident(a) | PropKey::String(a) => Some(a),
            _ => None,
        };
        if is_async || is_gen || accessor.is_some() || self.tok.kind == T::LParen {
            let mut mkind = match accessor {
                Some(true) => MethodKind::Get,
                Some(false) => MethodKind::Set,
                None => MethodKind::Method,
            };
            let mut fkind = match accessor {
                Some(true) => FunctionKind::Getter,
                Some(false) => FunctionKind::Setter,
                None => FunctionKind::Method,
            };
            if !is_static && key_name == Some(Atom::CONSTRUCTOR) {
                if mkind != MethodKind::Method || is_async || is_gen {
                    return self.error(
                        "class constructor may not be an accessor, generator or async",
                        key_span,
                    );
                }
                if *has_ctor {
                    return self.error("a class may only have one constructor", key_span);
                }
                *has_ctor = true;
                mkind = MethodKind::Constructor;
                fkind = if derived {
                    FunctionKind::DerivedConstructor
                } else {
                    FunctionKind::ClassConstructor
                };
            }
            if is_static && key_name == Some(Atom::PROTOTYPE) {
                return self.error(
                    "classes may not have a static property named 'prototype'",
                    key_span,
                );
            }
            if let PropKey::Private(n) = key {
                let pk = match mkind {
                    MethodKind::Get => PrivateKind::Getter,
                    MethodKind::Set => PrivateKind::Setter,
                    _ => PrivateKind::Method,
                };
                self.declare_private(n, pk, is_static, key_span)?;
            }
            let value = self.parse_method(start, fkind, is_async, is_gen)?;
            return Ok(ClassElement::Method {
                span: self.span_from(start),
                key,
                key_span,
                is_static,
                kind: mkind,
                value,
            });
        }
        // Field definition.
        if key_name == Some(Atom::CONSTRUCTOR) {
            return self.error("classes may not have a field named 'constructor'", key_span);
        }
        if is_static && key_name == Some(Atom::PROTOTYPE) {
            return self.error(
                "classes may not have a static property named 'prototype'",
                key_span,
            );
        }
        if let PropKey::Private(n) = key {
            self.declare_private(n, PrivateKind::Field, is_static, key_span)?;
        }
        let value = if self.eat(T::Eq)? {
            let outer = self.ctx;
            let ctx = Ctx {
                strict: true,
                in_function: false,
                is_async: false,
                is_generator: false,
                await_reserved: outer.is_async || outer.await_reserved,
                in_params: false,
                super_prop: true,
                super_call: false,
                new_target: true,
                no_arguments: true,
                in_static_block: false,
                in_field_init: true,
            };
            let saved = self.enter_function(ctx);
            let v = self.with_in(|p| p.parse_assign());
            self.leave_function(saved);
            Some(v?)
        } else {
            None
        };
        self.semicolon()?;
        Ok(ClassElement::Field {
            span: self.span_from(start),
            key,
            key_span,
            is_static,
            value,
        })
    }

    /// Whether a modifier followed by a line break and then `kind` still acts
    /// as a modifier (no ASI between `static`/`get`/`set` and a name).
    fn modifier_continues(&self, kind: T) -> bool {
        matches!(
            kind,
            T::Ident | T::String | T::Number | T::BigInt | T::LBracket | T::PrivateName | T::Star
        ) || kind.is_keyword()
    }

    /// `static { … }` ([§15.7](https://tc39.es/ecma262/#prod-ClassStaticBlock)).
    fn parse_static_block(&mut self, start: u32) -> PResult<ClassElement> {
        self.next()?; // {
        let ctx = Ctx {
            strict: true,
            in_function: false,
            is_async: false,
            is_generator: false,
            await_reserved: true,
            in_params: false,
            super_prop: true,
            super_call: false,
            new_target: true,
            no_arguments: true,
            in_static_block: true,
            in_field_init: false,
        };
        let saved = self.enter_function(ctx);
        self.push_scope(ScopeKind::Function);
        let mut body = Vec::new();
        let r = (|| {
            while self.tok.kind != T::RBrace {
                if self.tok.kind == T::Eof {
                    return self.unexpected();
                }
                body.push(self.parse_statement_list_item()?);
            }
            self.next()
        })();
        self.pop_scope();
        self.leave_function(saved);
        r?;
        Ok(ClassElement::StaticBlock {
            span: self.span_from(start),
            body: body.into_boxed_slice(),
        })
    }
}
