//! Expressions ([§13](https://tc39.es/ecma262/#sec-ecmascript-language-expressions)).

use oxide_js_regexp::Flags;

use super::{Cover, PResult, Parser};
use crate::ast::{
    Argument, ArrayElement, AssignOp, BinaryOp, ExprId, ExprKind, FunctionKind, Ident, ImportPhase,
    LogicalOp, MemberProp, ObjectMember, PatKind, PropKey, PropKind, Property, Template,
    TemplateElement, UnaryOp, UpdateOp,
};
use crate::atom::Atom;
use crate::lexer::{FLAG_BAD_ESCAPE, FLAG_OCTAL, T};
use crate::span::Span;

/// Binary operator precedence (higher binds tighter); 0 if not a binary operator.
fn binary_prec(k: T, no_in: bool) -> u8 {
    match k {
        T::QQ => 1,
        T::PipePipe => 2,
        T::AmpAmp => 3,
        T::Pipe => 4,
        T::Caret => 5,
        T::Amp => 6,
        T::EqEq | T::NotEq | T::EqEqEq | T::NotEqEq => 7,
        T::Lt | T::Gt | T::LtEq | T::GtEq | T::Instanceof => 8,
        T::In if !no_in => 8,
        T::Shl | T::Shr | T::UShr => 9,
        T::Plus | T::Minus => 10,
        T::Star | T::Slash | T::Percent => 11,
        T::StarStar => 12,
        _ => 0,
    }
}

const RELATIONAL_PREC: u8 = 8;

fn assign_op(k: T) -> Option<AssignOp> {
    Some(match k {
        T::Eq => AssignOp::Assign,
        T::PlusEq => AssignOp::Add,
        T::MinusEq => AssignOp::Sub,
        T::StarEq => AssignOp::Mul,
        T::SlashEq => AssignOp::Div,
        T::PercentEq => AssignOp::Rem,
        T::StarStarEq => AssignOp::Exp,
        T::ShlEq => AssignOp::Shl,
        T::ShrEq => AssignOp::Shr,
        T::UShrEq => AssignOp::UShr,
        T::PipeEq => AssignOp::BitOr,
        T::CaretEq => AssignOp::BitXor,
        T::AmpEq => AssignOp::BitAnd,
        T::AmpAmpEq => AssignOp::And,
        T::PipePipeEq => AssignOp::Or,
        T::QQEq => AssignOp::Coalesce,
        _ => return None,
    })
}

/// Tokens that can start an expression (for `yield` without operand).
pub(crate) fn starts_expr(k: T) -> bool {
    matches!(
        k,
        T::Ident
            | T::PrivateName
            | T::String
            | T::Number
            | T::BigInt
            | T::Template
            | T::TemplateHead
            | T::LParen
            | T::LBracket
            | T::LBrace
            | T::Plus
            | T::Minus
            | T::Bang
            | T::Tilde
            | T::PlusPlus
            | T::MinusMinus
            | T::Slash
            | T::SlashEq
            | T::Lt
            | T::Class
            | T::Delete
            | T::False
            | T::Function
            | T::Import
            | T::New
            | T::Null
            | T::Super
            | T::This
            | T::True
            | T::Typeof
            | T::Void
    )
}

impl Parser<'_> {
    /// `Expression` ([§13.16](https://tc39.es/ecma262/#sec-comma-operator)).
    pub(crate) fn parse_expression(&mut self) -> PResult<ExprId> {
        let start = self.tok.start;
        let first = self.parse_assign()?;
        if self.tok.kind != T::Comma {
            return Ok(first);
        }
        let mark = self.bufs.exprs.len();
        self.bufs.exprs.push(first);
        while self.eat(T::Comma)? {
            let e = self.parse_assign()?;
            self.bufs.exprs.push(e);
        }
        let span = self.span_from(start);
        let items = super::take_from(&mut self.bufs.exprs, mark);
        Ok(self.ast.expr(span, ExprKind::Sequence(items)))
    }

    /// `AssignmentExpression` with cover errors reported immediately.
    pub(crate) fn parse_assign(&mut self) -> PResult<ExprId> {
        let mut cover = Cover::default();
        let e = self.parse_assign_cover(&mut cover)?;
        cover.check()?;
        Ok(e)
    }

    /// `AssignmentExpression` ([§13.15](https://tc39.es/ecma262/#sec-assignment-operators)).
    /// Cover errors inside an unparenthesized array/object literal result are
    /// left in `cover` for the caller.
    pub(crate) fn parse_assign_cover(&mut self, cover: &mut Cover) -> PResult<ExprId> {
        self.enter()?;
        let r = self.parse_assign_inner(cover);
        self.leave();
        r
    }

    fn parse_assign_inner(&mut self, cover: &mut Cover) -> PResult<ExprId> {
        if self.ctx.is_generator && self.at_contextual(Atom::YIELD) {
            return self.parse_yield();
        }
        let start = self.tok.start;
        if self.tok.kind == T::Ident {
            let next = self.peek();
            // `x => …`
            if next.kind == T::Arrow && !next.nl_before {
                return self.parse_single_param_arrow(start, false);
            }
            // `async x => …`
            if self.at_contextual(Atom::ASYNC) && next.kind == T::Ident && !next.nl_before {
                self.next()?;
                if self.tok.kind == T::Ident {
                    // Distinguish `async x =>` from e.g. `for (async of …)`.
                    let n2 = self.peek();
                    if n2.kind == T::Arrow && !n2.nl_before {
                        return self.parse_single_param_arrow(start, true);
                    }
                }
                return self.error("expected '=>' after async arrow parameter", self.tok.span());
            }
        }
        let left = self.parse_conditional(cover)?;
        let Some(op) = assign_op(self.tok.kind) else {
            if !matches!(
                self.ast[left].kind,
                ExprKind::Array(_) | ExprKind::Object(_)
            ) {
                cover.check_from(start)?;
            }
            return Ok(left);
        };
        let target = if op == AssignOp::Assign {
            let t = self.assign_target_pat(left, true)?;
            cover.clear_from(start);
            t
        } else {
            cover.check_from(start)?;
            self.simple_target_pat(
                left,
                !matches!(op, AssignOp::And | AssignOp::Or | AssignOp::Coalesce),
            )?
        };
        self.next()?;
        let value = self.parse_assign()?;
        let span = self.span_from(start);
        Ok(self.ast.expr(span, ExprKind::Assign { op, target, value }))
    }

    /// `YieldExpression` ([§15.5](https://tc39.es/ecma262/#sec-generator-function-definitions)).
    fn parse_yield(&mut self) -> PResult<ExprId> {
        let start = self.tok.start;
        if self.ctx.in_params {
            return self.error(
                "yield expression not allowed in formal parameters",
                self.tok.span(),
            );
        }
        if self.yield_pos.is_none() {
            self.yield_pos = Some(start);
        }
        self.next()?;
        let mut delegate = false;
        let argument = if self.tok.nl_before {
            None
        } else if self.tok.kind == T::Star {
            delegate = true;
            self.next()?;
            Some(self.parse_assign()?)
        } else if starts_expr(self.tok.kind) {
            Some(self.parse_assign()?)
        } else {
            None
        };
        let span = self.span_from(start);
        Ok(self.ast.expr(span, ExprKind::Yield { argument, delegate }))
    }

    /// `ConditionalExpression` ([§13.14](https://tc39.es/ecma262/#sec-conditional-operator)).
    fn parse_conditional(&mut self, cover: &mut Cover) -> PResult<ExprId> {
        let start = self.tok.start;
        let test = self.parse_binary(0, cover)?;
        if self.tok.kind != T::Question || self.is_arrow(test) {
            return Ok(test);
        }
        cover.check_from(start)?;
        self.next()?;
        let consequent = self.with_in(|p| p.parse_assign())?;
        self.expect(T::Colon)?;
        let alternate = self.parse_assign()?;
        let span = self.span_from(start);
        Ok(self.ast.expr(
            span,
            ExprKind::Conditional {
                test,
                consequent,
                alternate,
            },
        ))
    }

    pub(crate) fn is_arrow(&self, e: ExprId) -> bool {
        matches!(self.ast[e].kind, ExprKind::Arrow(_))
    }

    /// Binary operators by precedence climbing
    /// ([§13.6–13.13](https://tc39.es/ecma262/#sec-exp-operator)).
    fn parse_binary(&mut self, min_prec: u8, cover: &mut Cover) -> PResult<ExprId> {
        let start = self.tok.start;
        let mut left = if self.tok.kind == T::PrivateName {
            // `#x in obj` ([§13.10](https://tc39.es/ecma262/#sec-relational-operators)).
            let name = Ident {
                name: self.tok.atom,
                span: self.tok.span(),
            };
            if min_prec > RELATIONAL_PREC || self.no_in || self.peek().kind != T::In {
                return self.unexpected();
            }
            self.use_private(name.name, name.span)?;
            self.next()?;
            self.next()?; // in
            let right = self.parse_binary(RELATIONAL_PREC + 1, &mut Cover::default())?;
            if self.is_arrow(right) {
                return self.error(
                    "arrow function cannot be an operand here",
                    self.ast[right].span,
                );
            }
            let span = self.span_from(start);
            self.ast.expr(span, ExprKind::PrivateIn { name, right })
        } else {
            self.parse_unary(cover)?
        };
        loop {
            let kind = self.tok.kind;
            let prec = binary_prec(kind, self.no_in);
            if prec == 0
                || prec <= min_prec && !(kind == T::StarStar && prec == min_prec && min_prec == 12)
            {
                break;
            }
            if prec <= min_prec {
                break;
            }
            if self.is_arrow(left) {
                // An arrow function is a complete AssignmentExpression.
                break;
            }
            cover.check_from(start)?;
            if kind == T::StarStar
                && matches!(
                    self.ast[left].kind,
                    ExprKind::Unary { .. } | ExprKind::Await(_)
                )
            {
                return self.error(
                    "unary operator used immediately before exponentiation expression; parentheses required",
                    self.tok.span(),
                );
            }
            self.next()?;
            // `**` is right-associative.
            let right_min = if kind == T::StarStar { prec - 1 } else { prec };
            self.enter()?;
            let right = self.parse_binary(right_min, &mut Cover::default())?;
            self.leave();
            if self.is_arrow(right) {
                return self.error(
                    "arrow function cannot be an operand here",
                    self.ast[right].span,
                );
            }
            let span = self.span_from(start);
            let kind_node = match kind {
                T::QQ | T::PipePipe | T::AmpAmp => {
                    let op = match kind {
                        T::QQ => LogicalOp::Coalesce,
                        T::PipePipe => LogicalOp::Or,
                        _ => LogicalOp::And,
                    };
                    // `??` cannot be mixed with `&&`/`||` without parentheses.
                    let mixes = |p: &Self, e: ExprId| match p.ast[e].kind {
                        ExprKind::Logical { op: o, .. } => {
                            (o == LogicalOp::Coalesce) != (op == LogicalOp::Coalesce)
                        }
                        _ => false,
                    };
                    if mixes(self, left) || mixes(self, right) {
                        return self.error(
                            "cannot mix '??' with '&&' or '||' without parentheses",
                            span,
                        );
                    }
                    ExprKind::Logical { op, left, right }
                }
                _ => {
                    let op = match kind {
                        T::Pipe => BinaryOp::BitOr,
                        T::Caret => BinaryOp::BitXor,
                        T::Amp => BinaryOp::BitAnd,
                        T::EqEq => BinaryOp::Eq,
                        T::NotEq => BinaryOp::NotEq,
                        T::EqEqEq => BinaryOp::StrictEq,
                        T::NotEqEq => BinaryOp::StrictNotEq,
                        T::Lt => BinaryOp::Lt,
                        T::Gt => BinaryOp::Gt,
                        T::LtEq => BinaryOp::LtEq,
                        T::GtEq => BinaryOp::GtEq,
                        T::Instanceof => BinaryOp::Instanceof,
                        T::In => BinaryOp::In,
                        T::Shl => BinaryOp::Shl,
                        T::Shr => BinaryOp::Shr,
                        T::UShr => BinaryOp::UShr,
                        T::Plus => BinaryOp::Add,
                        T::Minus => BinaryOp::Sub,
                        T::Star => BinaryOp::Mul,
                        T::Slash => BinaryOp::Div,
                        T::Percent => BinaryOp::Rem,
                        _ => BinaryOp::Exp,
                    };
                    ExprKind::Binary { op, left, right }
                }
            };
            left = self.ast.expr(span, kind_node);
        }
        Ok(left)
    }

    /// `UnaryExpression` / `UpdateExpression` ([§13.4–13.5](https://tc39.es/ecma262/#sec-unary-operators)).
    fn parse_unary(&mut self, cover: &mut Cover) -> PResult<ExprId> {
        let start = self.tok.start;
        let op = match self.tok.kind {
            T::Minus => Some(UnaryOp::Minus),
            T::Plus => Some(UnaryOp::Plus),
            T::Bang => Some(UnaryOp::Not),
            T::Tilde => Some(UnaryOp::BitNot),
            T::Typeof => Some(UnaryOp::Typeof),
            T::Void => Some(UnaryOp::Void),
            T::Delete => Some(UnaryOp::Delete),
            _ => None,
        };
        if let Some(op) = op {
            self.enter()?;
            self.next()?;
            let argument = self.parse_unary(&mut Cover::default())?;
            self.leave();
            if self.is_arrow(argument) {
                return self.error(
                    "arrow function cannot be an operand here",
                    self.ast[argument].span,
                );
            }
            if op == UnaryOp::Delete {
                self.check_delete(argument)?;
            }
            let span = self.span_from(start);
            return Ok(self.ast.expr(span, ExprKind::Unary { op, argument }));
        }
        if matches!(self.tok.kind, T::PlusPlus | T::MinusMinus) {
            let op = if self.tok.kind == T::PlusPlus {
                UpdateOp::Increment
            } else {
                UpdateOp::Decrement
            };
            self.enter()?;
            self.next()?;
            let argument = self.parse_unary(&mut Cover::default())?;
            self.leave();
            if self.is_arrow(argument) {
                return self.error(
                    "arrow function cannot be an operand here",
                    self.ast[argument].span,
                );
            }
            self.check_simple_target(argument, true)?;
            let span = self.span_from(start);
            return Ok(self.ast.expr(
                span,
                ExprKind::Update {
                    op,
                    prefix: true,
                    argument,
                },
            ));
        }
        if self.at_contextual(Atom::AWAIT) && self.ctx.is_async {
            return self.parse_await();
        }
        if self.at_contextual(Atom::AWAIT)
            && (self.ctx.in_static_block || self.ctx.in_field_init)
            && self.ctx.await_reserved
        {
            return self.error("'await' is not allowed here", self.tok.span());
        }
        let expr = self.parse_lhs(cover)?;
        if matches!(self.tok.kind, T::PlusPlus | T::MinusMinus) && !self.tok.nl_before {
            if self.is_arrow(expr) {
                return self.unexpected();
            }
            cover.check_from(start)?;
            self.check_simple_target(expr, true)?;
            let op = if self.tok.kind == T::PlusPlus {
                UpdateOp::Increment
            } else {
                UpdateOp::Decrement
            };
            self.next()?;
            let span = self.span_from(start);
            return Ok(self.ast.expr(
                span,
                ExprKind::Update {
                    op,
                    prefix: false,
                    argument: expr,
                },
            ));
        }
        Ok(expr)
    }

    fn parse_await(&mut self) -> PResult<ExprId> {
        let start = self.tok.start;
        if self.ctx.in_params {
            return self.error(
                "await expression not allowed in formal parameters",
                self.tok.span(),
            );
        }
        if self.tok.escaped {
            return self.error(
                "keyword must not contain escaped characters",
                self.tok.span(),
            );
        }
        if self.await_pos.is_none() {
            self.await_pos = Some(start);
        }
        self.enter()?;
        self.next()?;
        let argument = self.parse_unary(&mut Cover::default())?;
        self.leave();
        if self.is_arrow(argument) {
            return self.error(
                "arrow function cannot be an operand here",
                self.ast[argument].span,
            );
        }
        let span = self.span_from(start);
        Ok(self.ast.expr(span, ExprKind::Await(argument)))
    }

    fn check_delete(&self, mut e: ExprId) -> PResult<()> {
        let span = self.ast[e].span;
        if self.ctx.strict && matches!(self.ast[e].kind, ExprKind::Ident(_)) {
            return self.error("delete of an unqualified identifier in strict mode", span);
        }
        loop {
            match &self.ast[e].kind {
                ExprKind::Paren(inner) => e = *inner,
                ExprKind::OptionalChain(inner) => e = *inner,
                ExprKind::Member {
                    property: MemberProp::Private(_),
                    ..
                } => return self.error("private fields cannot be deleted", span),
                ExprKind::Ident(_) if self.ctx.strict => {
                    return self.error("delete of an unqualified identifier in strict mode", span);
                }
                _ => return Ok(()),
            }
        }
    }

    /// `LeftHandSideExpression` ([§13.3](https://tc39.es/ecma262/#sec-left-hand-side-expressions)).
    pub(crate) fn parse_lhs(&mut self, cover: &mut Cover) -> PResult<ExprId> {
        let start = self.tok.start;
        let expr = match self.tok.kind {
            T::New => self.parse_new()?,
            T::Super => self.parse_super()?,
            T::Import => self.parse_import_expr()?,
            _ => {
                // `async (…) =>` (CoverCallExpressionAndAsyncArrowHead).
                if self.at_contextual(Atom::ASYNC) {
                    let next = self.peek();
                    if next.kind == T::LParen && !next.nl_before {
                        return self.parse_async_call_or_arrow();
                    }
                }
                self.parse_primary(cover)?
            }
        };
        if self.is_arrow(expr) {
            return Ok(expr);
        }
        // A literal followed by a subscript can no longer become a pattern.
        if matches!(
            self.tok.kind,
            T::Dot | T::QDot | T::LBracket | T::LParen | T::Template | T::TemplateHead
        ) {
            cover.check_from(start)?;
        }
        self.parse_subscripts(expr, start, false)
    }

    /// Member accesses, calls, tagged templates and optional chains.
    pub(crate) fn parse_subscripts(
        &mut self,
        mut expr: ExprId,
        start: u32,
        no_call: bool,
    ) -> PResult<ExprId> {
        let mut optional_chain = false;
        loop {
            match self.tok.kind {
                T::Dot => {
                    self.next()?;
                    let property = self.member_name()?;
                    let span = self.span_from(start);
                    expr = self.ast.expr(
                        span,
                        ExprKind::Member {
                            object: expr,
                            property,
                            optional: false,
                        },
                    );
                }
                T::QDot => {
                    if no_call {
                        return self.error(
                            "invalid optional chain from new expression",
                            self.tok.span(),
                        );
                    }
                    self.next()?;
                    optional_chain = true;
                    match self.tok.kind {
                        T::LParen => {
                            let arguments = self.parse_arguments()?;
                            let span = self.span_from(start);
                            expr = self.ast.expr(
                                span,
                                ExprKind::Call {
                                    callee: expr,
                                    arguments,
                                    optional: true,
                                },
                            );
                        }
                        T::LBracket => {
                            self.next()?;
                            let p = self.with_in(|p| p.parse_expression())?;
                            self.expect(T::RBracket)?;
                            let span = self.span_from(start);
                            let property = self.computed_member(p);
                            expr = self.ast.expr(
                                span,
                                ExprKind::Member {
                                    object: expr,
                                    property,
                                    optional: true,
                                },
                            );
                        }
                        T::Template | T::TemplateHead => {
                            return self.error(
                                "tagged template cannot be used in optional chain",
                                self.tok.span(),
                            );
                        }
                        _ => {
                            let property = self.member_name()?;
                            let span = self.span_from(start);
                            expr = self.ast.expr(
                                span,
                                ExprKind::Member {
                                    object: expr,
                                    property,
                                    optional: true,
                                },
                            );
                        }
                    }
                }
                T::LBracket => {
                    self.next()?;
                    let p = self.with_in(|p| p.parse_expression())?;
                    self.expect(T::RBracket)?;
                    let span = self.span_from(start);
                    let property = self.computed_member(p);
                    expr = self.ast.expr(
                        span,
                        ExprKind::Member {
                            object: expr,
                            property,
                            optional: false,
                        },
                    );
                }
                T::Template | T::TemplateHead => {
                    if optional_chain {
                        return self.error(
                            "tagged template cannot be used in optional chain",
                            self.tok.span(),
                        );
                    }
                    let quasi = self.parse_template(true)?;
                    let span = self.span_from(start);
                    expr = self
                        .ast
                        .expr(span, ExprKind::TaggedTemplate { tag: expr, quasi });
                }
                T::LParen if !no_call => {
                    let arguments = self.parse_arguments()?;
                    let span = self.span_from(start);
                    expr = self.ast.expr(
                        span,
                        ExprKind::Call {
                            callee: expr,
                            arguments,
                            optional: false,
                        },
                    );
                }
                _ => break,
            }
        }
        if optional_chain {
            let span = self.span_from(start);
            expr = self.ast.expr(span, ExprKind::OptionalChain(expr));
        }
        Ok(expr)
    }

    /// The property of `o[p]`: a name when `p` is a string literal that
    /// spells an identifier (ASCII letters, digits, `_` and `$`, not
    /// starting with a digit) other than `Infinity` and `NaN`, so `o["x"]`
    /// compiles as `o.x` (the key is the same string and converting it runs
    /// no code; such a string is never an array index or a canonical
    /// numeric string). Anything else stays computed.
    fn computed_member(&self, p: ExprId) -> MemberProp {
        let e = &self.ast[p];
        if let ExprKind::String(a) = e.kind {
            let s = self.lx.atoms.get(a);
            let ident = |c: u16, first: bool| {
                matches!(c, 0x24 | 0x5f | 0x41..=0x5a | 0x61..=0x7a)
                    || !first && (0x30..=0x39).contains(&c)
            };
            let is = |t: &str| s.iter().copied().eq(t.encode_utf16());
            let numeric = is("Infinity") || is("NaN");
            if !s.is_empty() && !numeric && s.iter().enumerate().all(|(i, &c)| ident(c, i == 0)) {
                return MemberProp::Name(Ident {
                    name: a,
                    span: e.span,
                });
            }
        }
        MemberProp::Computed(p)
    }

    /// The name after `.` or `?.`.
    fn member_name(&mut self) -> PResult<MemberProp> {
        let span = self.tok.span();
        if self.tok.kind == T::PrivateName {
            let name = self.tok.atom;
            self.use_private(name, span)?;
            self.next()?;
            return Ok(MemberProp::Private(Ident { name, span }));
        }
        if !self.tok.kind.is_identifier_name() {
            return self.unexpected();
        }
        let name = self.tok.atom;
        self.next()?;
        Ok(MemberProp::Name(Ident { name, span }))
    }

    /// `Arguments` ([§13.3.8](https://tc39.es/ecma262/#sec-argument-lists)).
    pub(crate) fn parse_arguments(&mut self) -> PResult<Box<[Argument]>> {
        self.expect(T::LParen)?;
        self.with_in(|p| {
            let mark = p.bufs.args.len();
            while p.tok.kind != T::RParen {
                let a = if p.eat(T::Ellipsis)? {
                    Argument::Spread(p.parse_assign()?)
                } else {
                    Argument::Expr(p.parse_assign()?)
                };
                p.bufs.args.push(a);
                if p.tok.kind != T::RParen {
                    p.expect(T::Comma)?;
                }
            }
            p.next()?;
            Ok(super::take_from(&mut p.bufs.args, mark))
        })
    }

    /// `new` expressions and `new.target` ([§13.3.5](https://tc39.es/ecma262/#sec-new-operator)).
    fn parse_new(&mut self) -> PResult<ExprId> {
        let start = self.tok.start;
        self.enter()?;
        self.next()?;
        if self.tok.kind == T::Dot {
            self.next()?;
            if !self.at_contextual(Atom::TARGET) {
                return self.error("expected 'target' after 'new.'", self.tok.span());
            }
            self.next()?;
            let span = self.span_from(start);
            if !self.ctx.new_target {
                return self.error("new.target expression is not allowed here", span);
            }
            self.leave();
            return Ok(self.ast.expr(span, ExprKind::NewTarget));
        }
        let callee_start = self.tok.start;
        let callee = match self.tok.kind {
            T::New => self.parse_new()?,
            T::Super => self.parse_super()?,
            T::Import => {
                let e = self.parse_import_expr()?;
                if matches!(self.ast[e].kind, ExprKind::ImportCall { .. }) {
                    return self.error("cannot use new with import()", self.ast[e].span);
                }
                e
            }
            _ => {
                let mut cover = Cover::default();
                let e = self.parse_primary(&mut cover)?;
                cover.check()?;
                e
            }
        };
        if self.is_arrow(callee) {
            return self.error(
                "invalid use of arrow function with new",
                self.ast[callee].span,
            );
        }
        if matches!(self.ast[callee].kind, ExprKind::SuperCall(_)) {
            return self.error("invalid use of super with new", self.ast[callee].span);
        }
        let callee = self.parse_subscripts(callee, callee_start, true)?;
        let arguments = if self.tok.kind == T::LParen {
            self.parse_arguments()?
        } else {
            Box::new([])
        };
        self.leave();
        let span = self.span_from(start);
        Ok(self.ast.expr(span, ExprKind::New { callee, arguments }))
    }

    /// `super.x`, `super[x]`, `super(…)` ([§13.3.7](https://tc39.es/ecma262/#sec-super-keyword)).
    fn parse_super(&mut self) -> PResult<ExprId> {
        let start = self.tok.start;
        let span = self.tok.span();
        self.next()?;
        match self.tok.kind {
            T::LParen => {
                if !self.ctx.super_call {
                    return self.error("'super' keyword unexpected here", span);
                }
                let args = self.parse_arguments()?;
                let span = self.span_from(start);
                Ok(self.ast.expr(span, ExprKind::SuperCall(args)))
            }
            T::Dot | T::LBracket => {
                if !self.ctx.super_prop {
                    return self.error("'super' keyword unexpected here", span);
                }
                let prop = if self.eat(T::Dot)? {
                    if self.tok.kind == T::PrivateName {
                        return self.error("unexpected private name after super", self.tok.span());
                    }
                    self.member_name()?
                } else {
                    self.next()?;
                    let p = self.with_in(|p| p.parse_expression())?;
                    self.expect(T::RBracket)?;
                    MemberProp::Computed(p)
                };
                let span = self.span_from(start);
                Ok(self.ast.expr(span, ExprKind::SuperMember(prop)))
            }
            _ => self.error("'super' keyword unexpected here", span),
        }
    }

    /// `import(…)` and `import.meta` ([§13.3.10](https://tc39.es/ecma262/#sec-import-calls)).
    pub(crate) fn parse_import_expr(&mut self) -> PResult<ExprId> {
        let start = self.tok.start;
        self.next()?;
        let mut phase = ImportPhase::Evaluation;
        if self.eat(T::Dot)? {
            if self.at_contextual(Atom::SOURCE) || self.at_contextual(Atom::DEFER) {
                // `import.source(…)` / `import.defer(…)`: always called.
                phase = if self.tok.atom == Atom::SOURCE {
                    ImportPhase::Source
                } else {
                    ImportPhase::Defer
                };
                self.next()?;
                if self.tok.kind != T::LParen {
                    return self.unexpected();
                }
            } else if !self.at_contextual(Atom::META) {
                return self.error("expected 'meta' after 'import.'", self.tok.span());
            } else {
                self.next()?;
                let span = self.span_from(start);
                if self.goal != crate::Goal::Module {
                    return self.error("import.meta is only valid in module code", span);
                }
                return Ok(self.ast.expr(span, ExprKind::ImportMeta));
            }
        }
        if self.tok.kind != T::LParen {
            return self.unexpected();
        }
        self.next()?;
        let (source, options) = self.with_in(|p| {
            let source = p.parse_assign()?;
            let mut options = None;
            if p.eat(T::Comma)? && p.tok.kind != T::RParen {
                options = Some(p.parse_assign()?);
                p.eat(T::Comma)?;
            }
            p.expect(T::RParen)?;
            Ok((source, options))
        })?;
        let span = self.span_from(start);
        Ok(self.ast.expr(
            span,
            ExprKind::ImportCall {
                source,
                options,
                phase,
            },
        ))
    }

    /// `async(…)` call or `async (…) =>` arrow.
    fn parse_async_call_or_arrow(&mut self) -> PResult<ExprId> {
        let start = self.tok.start;
        let async_span = self.tok.span();
        self.check_identifier(Atom::ASYNC, async_span, false)?;
        self.next()?; // async
        let saved = (
            self.yield_pos.take(),
            self.await_pos.take(),
            self.await_ident_pos.take(),
        );
        self.next()?; // (
        let mut inner = Cover::default();
        let mut args = Vec::new();
        let mut trailing_comma = false;
        self.with_in(|p| {
            while p.tok.kind != T::RParen {
                if p.tok.kind == T::Ellipsis {
                    p.next()?;
                    let e = p.parse_assign_cover(&mut inner)?;
                    args.push(Argument::Spread(e));
                } else {
                    args.push(Argument::Expr(p.parse_assign_cover(&mut inner)?));
                }
                if p.tok.kind != T::RParen {
                    p.expect(T::Comma)?;
                    if p.tok.kind == T::RParen {
                        trailing_comma = true;
                    }
                }
            }
            p.next()
        })?;
        if self.tok.kind == T::Arrow && !self.tok.nl_before {
            if let Some(y) = self.yield_pos {
                return self.error(
                    "yield expression not allowed in arrow parameters",
                    Span::new(y, y + 5),
                );
            }
            if let Some(a) = self.await_pos.or(self.await_ident_pos) {
                return self.error(
                    "'await' not allowed in async arrow parameters",
                    Span::new(a, a + 5),
                );
            }
            let mut params = Vec::new();
            let mut rest_pat = None;
            let n = args.len();
            for (i, a) in args.into_iter().enumerate() {
                match a {
                    Argument::Expr(e) => params.push(self.binding_param_pat(e)?),
                    Argument::Spread(e) => {
                        if i + 1 != n || trailing_comma {
                            return self.error(
                                "rest parameter must be last formal parameter",
                                self.ast[e].span,
                            );
                        }
                        rest_pat = Some(self.binding_target_pat(e)?);
                    }
                }
            }
            self.yield_pos = saved.0;
            self.await_pos = saved.1;
            self.await_ident_pos = saved.2;
            return self.parse_arrow_body(start, params, rest_pat, true);
        }
        inner.check()?;
        self.yield_pos = saved.0.or(self.yield_pos);
        self.await_pos = saved.1.or(self.await_pos);
        self.await_ident_pos = saved.2.or(self.await_ident_pos);
        let callee = self.ast.expr(async_span, ExprKind::Ident(Atom::ASYNC));
        let span = self.span_from(start);
        let call = self.ast.expr(
            span,
            ExprKind::Call {
                callee,
                arguments: args.into_boxed_slice(),
                optional: false,
            },
        );
        self.parse_subscripts(call, start, false)
    }

    /// `PrimaryExpression` ([§13.2](https://tc39.es/ecma262/#sec-primary-expression)).
    pub(crate) fn parse_primary(&mut self, cover: &mut Cover) -> PResult<ExprId> {
        let t = self.tok;
        let span = t.span();
        let kind = match t.kind {
            T::This => ExprKind::This,
            T::Null => ExprKind::Null,
            T::True => ExprKind::Bool(true),
            T::False => ExprKind::Bool(false),
            T::Number => {
                if t.flags & FLAG_OCTAL != 0 && self.ctx.strict {
                    return self.error("octal literals are not allowed in strict mode", span);
                }
                ExprKind::Number(t.num)
            }
            T::BigInt => ExprKind::BigInt(t.atom),
            T::String => {
                self.check_string_token()?;
                ExprKind::String(t.atom)
            }
            T::Slash | T::SlashEq => {
                self.tok = self.lx.rescan_regex(t.start, t.nl_before)?;
                self.validate_regex()?;
                let t = self.tok;
                self.next()?;
                return Ok(self.ast.expr(
                    t.span(),
                    ExprKind::RegExp {
                        pattern: t.atom,
                        flags: t.atom2,
                    },
                ));
            }
            T::Template | T::TemplateHead => {
                let start = t.start;
                let tpl = self.parse_template(false)?;
                let span = self.span_from(start);
                return Ok(self.ast.expr(span, ExprKind::Template(tpl)));
            }
            T::LParen => return self.parse_paren_or_arrow(),
            T::LBracket => return self.parse_array(cover),
            T::LBrace => return self.parse_object(cover),
            T::Function => {
                let f = self.parse_function_expression(t.start, false)?;
                return Ok(f);
            }
            T::Class => {
                let c = self.parse_class(false, false)?;
                let span = self.ast[c].span;
                return Ok(self.ast.expr(span, ExprKind::Class(c)));
            }
            T::Ident => {
                if self.at_contextual(Atom::ASYNC) {
                    let next = self.peek();
                    if next.kind == T::Function && !next.nl_before {
                        self.next()?;
                        return self.parse_function_expression(t.start, true);
                    }
                }
                if t.atom == Atom::YIELD && self.ctx.is_generator {
                    return self.error("yield expression not allowed here", span);
                }
                self.check_identifier(t.atom, span, false)?;
                ExprKind::Ident(t.atom)
            }
            _ => {
                if t.kind.is_keyword() {
                    let n = self.lx.atoms.to_string_lossy(t.atom);
                    return self.error(format!("unexpected reserved word '{n}'"), span);
                }
                return self.unexpected();
            }
        };
        self.next()?;
        Ok(self.ast.expr(span, kind))
    }

    pub(crate) fn check_string_token(&self) -> PResult<()> {
        if self.tok.flags & FLAG_OCTAL != 0 && self.ctx.strict {
            return self.error(
                "octal escape sequences are not allowed in strict mode",
                self.tok.span(),
            );
        }
        Ok(())
    }

    /// Validates the current regular expression token ([§13.2.7.2](https://tc39.es/ecma262/#sec-primary-expression-regular-expression-literals-static-semantics-early-errors)).
    fn validate_regex(&self) -> PResult<()> {
        let t = self.tok;
        let src = self.lx.source();
        let body = &src[t.start as usize + 1..t.aux as usize];
        let flags_text = &src[t.aux as usize + 1..t.end as usize];
        let flags = Flags::parse(flags_text).map_err(|e| {
            let at = t.aux + 1 + e.offset as u32;
            self.err_at(e.message, Span::new(at, at + 1))
        })?;
        oxide_js_regexp::validate(body, flags).map_err(|e| {
            let at = (t.start + 1 + e.offset as u32).min(t.aux);
            self.err_at(e.message, Span::new(at, t.aux))
        })
    }

    /// Template literal; the current token is a `Template` or `TemplateHead`.
    pub(crate) fn parse_template(&mut self, tagged: bool) -> PResult<Template> {
        let mut quasis = Vec::new();
        let mut exprs = Vec::new();
        loop {
            let t = self.tok;
            if t.flags & FLAG_BAD_ESCAPE != 0 && !tagged {
                return self.error("invalid escape sequence in template", t.span());
            }
            let cooked = if t.flags & FLAG_BAD_ESCAPE != 0 {
                None
            } else {
                Some(t.atom)
            };
            quasis.push(TemplateElement {
                span: t.span(),
                cooked,
                raw: t.atom2,
            });
            match t.kind {
                T::Template | T::TemplateTail => {
                    self.next()?;
                    break;
                }
                _ => {
                    self.next()?;
                    let e = self.with_in(|p| p.parse_expression())?;
                    exprs.push(e);
                    if self.tok.kind != T::RBrace {
                        return self
                            .error("expected '}' after template substitution", self.tok.span());
                    }
                    self.tok = self
                        .lx
                        .rescan_template_continuation(self.tok.start, self.tok.nl_before)?;
                }
            }
        }
        Ok(Template {
            quasis: quasis.into_boxed_slice(),
            expressions: exprs.into_boxed_slice(),
        })
    }

    /// `( … )`: a parenthesized expression or arrow parameters
    /// ([§13.2.9](https://tc39.es/ecma262/#sec-grouping-operator)).
    fn parse_paren_or_arrow(&mut self) -> PResult<ExprId> {
        let start = self.tok.start;
        self.next()?;
        let saved = (
            self.yield_pos.take(),
            self.await_pos.take(),
            self.await_ident_pos.take(),
        );
        let mut inner = Cover::default();
        let mark = self.bufs.exprs.len();
        let mut rest = None;
        let mut trailing_comma = None;
        self.with_in(|p| {
            while p.tok.kind != T::RParen {
                if p.tok.kind == T::Ellipsis {
                    p.next()?;
                    rest = Some(p.parse_binding_target()?);
                    if p.tok.kind == T::Comma {
                        return p
                            .error("rest parameter must be last formal parameter", p.tok.span());
                    }
                    break;
                }
                let e = p.parse_assign_cover(&mut inner)?;
                p.bufs.exprs.push(e);
                if p.tok.kind != T::RParen {
                    let comma = p.tok.span();
                    p.expect(T::Comma)?;
                    if p.tok.kind == T::RParen {
                        trailing_comma = Some(comma);
                    }
                }
            }
            p.expect(T::RParen)
        })?;
        let n = self.bufs.exprs.len() - mark;
        if self.tok.kind == T::Arrow && !self.tok.nl_before {
            if let Some(y) = self.yield_pos {
                return self.error(
                    "yield expression not allowed in arrow parameters",
                    Span::new(y, y + 5),
                );
            }
            if let Some(a) = self.await_pos {
                return self.error(
                    "await expression not allowed in arrow parameters",
                    Span::new(a, a + 5),
                );
            }
            let mut params = Vec::with_capacity(n);
            for i in mark..mark + n {
                let e = self.bufs.exprs[i];
                params.push(self.binding_param_pat(e)?);
            }
            self.bufs.exprs.truncate(mark);
            self.yield_pos = saved.0;
            self.await_pos = saved.1;
            self.await_ident_pos = saved.2.or(self.await_ident_pos);
            return self.parse_arrow_body(start, params, rest, false);
        }
        if n == 0 || rest.is_some() {
            return self.unexpected();
        }
        if let Some(c) = trailing_comma {
            return self.error("unexpected trailing comma", c);
        }
        inner.check()?;
        self.yield_pos = saved.0.or(self.yield_pos);
        self.await_pos = saved.1.or(self.await_pos);
        self.await_ident_pos = saved.2.or(self.await_ident_pos);
        let expr = if n == 1 {
            let e = self.bufs.exprs[mark];
            self.bufs.exprs.truncate(mark);
            e
        } else {
            let items = super::take_from(&mut self.bufs.exprs, mark);
            let s = self.ast[items[0]]
                .span
                .to(self.ast[items[items.len() - 1]].span);
            self.ast.expr(s, ExprKind::Sequence(items))
        };
        let span = self.span_from(start);
        Ok(self.ast.expr(span, ExprKind::Paren(expr)))
    }

    /// `x => …` / `async x => …`; the current token is the parameter
    /// (after `async`, if any).
    fn parse_single_param_arrow(&mut self, start: u32, is_async: bool) -> PResult<ExprId> {
        let name = self.tok.atom;
        let span = self.tok.span();
        if is_async && name == Atom::AWAIT {
            return self.error("'await' is not a valid identifier here", span);
        }
        if self.tok.kind != T::Ident {
            return self.unexpected();
        }
        self.check_identifier(name, span, true)?;
        self.next()?;
        let p = self.ast.pat(span, PatKind::Ident(name));
        self.parse_arrow_body(start, vec![p], None, is_async)
    }

    /// `ArrayLiteral` ([§13.2.4](https://tc39.es/ecma262/#sec-array-initializer)).
    fn parse_array(&mut self, cover: &mut Cover) -> PResult<ExprId> {
        let start = self.tok.start;
        self.next()?;
        let mark = self.bufs.elems.len();
        let mut spread_trailing = false;
        self.with_in(|p| {
            while p.tok.kind != T::RBracket {
                if p.tok.kind == T::Comma {
                    p.next()?;
                    p.bufs.elems.push(ArrayElement::Hole);
                    continue;
                }
                let el = if p.eat(T::Ellipsis)? {
                    ArrayElement::Spread(p.parse_assign_cover(cover)?)
                } else {
                    ArrayElement::Expr(p.parse_assign_cover(cover)?)
                };
                p.bufs.elems.push(el);
                if p.tok.kind != T::RBracket {
                    p.expect(T::Comma)?;
                    if matches!(el, ArrayElement::Spread(_)) && p.tok.kind == T::RBracket {
                        spread_trailing = true;
                    }
                }
            }
            p.next()
        })?;
        let span = self.span_from(start);
        let elements = super::take_from(&mut self.bufs.elems, mark);
        let e = self.ast.expr(span, ExprKind::Array(elements));
        if spread_trailing {
            self.spread_trailing.push(e);
        }
        Ok(e)
    }

    /// `PropertyName` ([§13.2.5](https://tc39.es/ecma262/#prod-PropertyName));
    /// `allow_private` for class element names.
    pub(crate) fn parse_property_key(&mut self, allow_private: bool) -> PResult<(PropKey, Span)> {
        let t = self.tok;
        let span = t.span();
        let key = match t.kind {
            T::String => {
                self.check_string_token()?;
                PropKey::String(t.atom)
            }
            T::Number => {
                if t.flags & FLAG_OCTAL != 0 && self.ctx.strict {
                    return self.error("octal literals are not allowed in strict mode", span);
                }
                PropKey::Number(t.num)
            }
            T::BigInt => PropKey::BigInt(t.atom),
            T::LBracket => {
                self.next()?;
                let e = self.with_in(|p| p.parse_assign())?;
                self.expect(T::RBracket)?;
                return Ok((PropKey::Computed(e), self.span_from(span.start)));
            }
            T::PrivateName if allow_private => {
                if t.atom == Atom::CONSTRUCTOR {
                    return self.error(
                        "classes may not have a private field named '#constructor'",
                        span,
                    );
                }
                PropKey::Private(t.atom)
            }
            k if k.is_identifier_name() => PropKey::Ident(t.atom),
            _ => return self.unexpected(),
        };
        self.next()?;
        Ok((key, span))
    }

    /// `ObjectLiteral` ([§13.2.5](https://tc39.es/ecma262/#sec-object-initializer)).
    fn parse_object(&mut self, cover: &mut Cover) -> PResult<ExprId> {
        let start = self.tok.start;
        self.next()?;
        let mark = self.bufs.members.len();
        let mut has_proto = false;
        let mut spread_trailing = false;
        self.with_in(|p| {
            while p.tok.kind != T::RBrace {
                let is_spread = p.tok.kind == T::Ellipsis;
                if is_spread {
                    p.next()?;
                    let m = ObjectMember::Spread(p.parse_assign_cover(cover)?);
                    p.bufs.members.push(m);
                } else {
                    let prop = p.parse_object_property(cover, &mut has_proto)?;
                    p.bufs.members.push(ObjectMember::Property(prop));
                }
                if p.tok.kind != T::RBrace {
                    p.expect(T::Comma)?;
                    if is_spread && p.tok.kind == T::RBrace {
                        spread_trailing = true;
                    }
                }
            }
            p.next()
        })?;
        let span = self.span_from(start);
        let members = super::take_from(&mut self.bufs.members, mark);
        let e = self.ast.expr(span, ExprKind::Object(members));
        if spread_trailing {
            self.spread_trailing.push(e);
        }
        Ok(e)
    }

    fn parse_object_property(
        &mut self,
        cover: &mut Cover,
        has_proto: &mut bool,
    ) -> PResult<Property> {
        let start = self.tok.start;
        let mut is_async = false;
        let mut is_gen = false;
        let mut accessor = None;
        let is_modifier = |p: &mut Self| {
            let n = p.peek();
            !matches!(
                n.kind,
                T::LParen | T::Colon | T::Comma | T::RBrace | T::Eq | T::Eof
            )
        };
        if self.at_contextual(Atom::ASYNC) && is_modifier(self) && !self.peek().nl_before {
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
            && is_modifier(self)
        {
            accessor = Some(self.tok.atom == Atom::GET);
            self.next()?;
        }
        let key_tok = self.tok;
        let (key, key_span) = self.parse_property_key(false)?;
        if is_async || is_gen || accessor.is_some() || self.tok.kind == T::LParen {
            let (fkind, pkind) = match accessor {
                Some(true) => (FunctionKind::Getter, PropKind::Get),
                Some(false) => (FunctionKind::Setter, PropKind::Set),
                None => (FunctionKind::Method, PropKind::Method),
            };
            let f = self.parse_method(start, fkind, is_async, is_gen)?;
            let fspan = self.ast[f].span;
            let value = self.ast.expr(fspan, ExprKind::Function(f));
            return Ok(Property {
                span: self.span_from(start),
                key,
                key_span,
                kind: pkind,
                value,
            });
        }
        if self.eat(T::Colon)? {
            let is_proto =
                matches!(key, PropKey::Ident(a) | PropKey::String(a) if a == Atom::PROTO);
            if is_proto {
                if *has_proto && cover.double_proto.is_none() {
                    cover.double_proto = Some(key_span);
                }
                *has_proto = true;
            }
            let value = self.parse_assign_cover(cover)?;
            return Ok(Property {
                span: self.span_from(start),
                key,
                key_span,
                kind: PropKind::Init,
                value,
            });
        }
        // Shorthand: must be an IdentifierReference.
        if key_tok.kind != T::Ident {
            if key_tok.kind.is_keyword() {
                let n = self.lx.atoms.to_string_lossy(key_tok.atom);
                return self.error(format!("unexpected reserved word '{n}'"), key_span);
            }
            return self.error("invalid shorthand property", key_span);
        }
        let name = key_tok.atom;
        if name == Atom::YIELD && self.ctx.is_generator && self.ctx.in_params {
            return self.error(
                "yield expression not allowed in formal parameters",
                key_span,
            );
        }
        self.check_identifier(name, key_span, false)?;
        let ident = self.ast.expr(key_span, ExprKind::Ident(name));
        let value = if self.tok.kind == T::Eq {
            // CoverInitializedName.
            if cover.shorthand_assign.is_none() {
                cover.shorthand_assign = Some(self.tok.span());
            }
            self.next()?;
            let default = self.parse_assign()?;
            let target = self.ast.pat(key_span, PatKind::Ident(name));
            let span = self.span_from(start);
            self.ast.expr(
                span,
                ExprKind::Assign {
                    op: AssignOp::Assign,
                    target,
                    value: default,
                },
            )
        } else {
            ident
        };
        Ok(Property {
            span: self.span_from(start),
            key,
            key_span,
            kind: PropKind::Shorthand,
            value,
        })
    }
}
