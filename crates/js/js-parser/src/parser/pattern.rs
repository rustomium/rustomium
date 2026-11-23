//! Binding patterns ([§14.3.3](https://tc39.es/ecma262/#sec-destructuring-binding-patterns))
//! and the reinterpretation of expressions as assignment patterns
//! ([§13.15.5](https://tc39.es/ecma262/#sec-destructuring-assignment)) or arrow
//! parameters ([§15.3](https://tc39.es/ecma262/#sec-arrow-function-definitions)).

use super::{BindKind, PResult, Parser};
use crate::ast::{
    ArrayElement, AssignOp, ExprId, ExprKind, ObjectMember, PatId, PatKind, PatProp, PropKind,
};
use crate::atom::Atom;
use crate::lexer::T;
use crate::span::Span;

impl Parser<'_> {
    // ------------------------------------------------- assignment targets

    /// Checks `IsValidSimpleAssignmentTarget` / `AssignmentTargetType` is simple.
    /// `allow_call`: sloppy-mode call expressions (web-compat).
    pub(crate) fn check_simple_target(&self, e: ExprId, allow_call: bool) -> PResult<()> {
        let span = self.ast[e].span;
        match &self.ast[e].kind {
            ExprKind::Ident(name) => {
                if self.ctx.strict && (*name == Atom::EVAL || *name == Atom::ARGUMENTS) {
                    let n = self.lx.atoms.to_string_lossy(*name);
                    return self.error(format!("cannot assign to '{n}' in strict mode"), span);
                }
                Ok(())
            }
            ExprKind::Member { .. } | ExprKind::SuperMember(_) => Ok(()),
            ExprKind::Paren(inner) => self.check_simple_target(*inner, allow_call),
            ExprKind::Call { .. } if allow_call && !self.ctx.strict => Ok(()),
            _ => self.error("invalid assignment target", span),
        }
    }

    /// Converts a simple assignment target to a pattern.
    pub(crate) fn simple_target_pat(&mut self, e: ExprId, allow_call: bool) -> PResult<PatId> {
        self.check_simple_target(e, allow_call)?;
        let span = self.ast[e].span;
        let mut inner = e;
        while let ExprKind::Paren(i) = self.ast[inner].kind {
            inner = i;
        }
        let kind = match self.ast[inner].kind {
            ExprKind::Ident(name) => PatKind::Ident(name),
            _ => PatKind::Expr(inner),
        };
        Ok(self.ast.pat(span, kind))
    }

    /// Converts the left side of `=` (or a `for-in/of` head) to an
    /// assignment pattern. `top`: not nested in a destructuring pattern.
    pub(crate) fn assign_target_pat(&mut self, e: ExprId, top: bool) -> PResult<PatId> {
        let span = self.ast[e].span;
        match &self.ast[e].kind {
            ExprKind::Array(elems) => {
                if self.spread_trailing.contains(&e) {
                    return self.error("rest element may not have a trailing comma", span);
                }
                let elems = elems.clone();
                let mut out = Vec::with_capacity(elems.len());
                let mut rest = None;
                for (i, el) in elems.iter().enumerate() {
                    match *el {
                        ArrayElement::Hole => out.push(None),
                        ArrayElement::Expr(x) => out.push(Some(self.assign_elem_pat(x)?)),
                        ArrayElement::Spread(x) => {
                            if i + 1 != elems.len() {
                                return self
                                    .error("rest element must be last element", self.ast[x].span);
                            }
                            if matches!(self.ast[x].kind, ExprKind::Assign { .. }) {
                                return self.error(
                                    "rest element may not have a default initializer",
                                    self.ast[x].span,
                                );
                            }
                            rest = Some(self.assign_target_pat(x, false)?);
                        }
                    }
                }
                Ok(self.ast.pat(
                    span,
                    PatKind::Array {
                        elements: out.into_boxed_slice(),
                        rest,
                    },
                ))
            }
            ExprKind::Object(members) => {
                if self.spread_trailing.contains(&e) {
                    return self.error("rest element may not have a trailing comma", span);
                }
                let members = members.clone();
                let mut props = Vec::with_capacity(members.len());
                let mut rest = None;
                for (i, m) in members.iter().enumerate() {
                    match m {
                        ObjectMember::Property(p) => {
                            let (value, shorthand) = match p.kind {
                                PropKind::Init => (self.assign_elem_pat(p.value)?, false),
                                PropKind::Shorthand => (self.assign_elem_pat(p.value)?, true),
                                _ => {
                                    return self
                                        .error("invalid destructuring assignment target", p.span);
                                }
                            };
                            props.push(PatProp {
                                span: p.span,
                                key: p.key,
                                key_span: p.key_span,
                                value,
                                shorthand,
                            });
                        }
                        ObjectMember::Spread(x) => {
                            if i + 1 != members.len() {
                                return self
                                    .error("rest element must be last element", self.ast[*x].span);
                            }
                            rest = Some(self.simple_target_pat(*x, false)?);
                        }
                    }
                }
                Ok(self.ast.pat(
                    span,
                    PatKind::Object {
                        properties: props.into_boxed_slice(),
                        rest,
                    },
                ))
            }
            ExprKind::Paren(_) => {
                let mut inner = e;
                while let ExprKind::Paren(i) = self.ast[inner].kind {
                    inner = i;
                }
                if !matches!(
                    self.ast[inner].kind,
                    ExprKind::Ident(_) | ExprKind::Member { .. } | ExprKind::SuperMember(_)
                ) {
                    if top && matches!(self.ast[inner].kind, ExprKind::Call { .. }) {
                        return self.simple_target_pat(e, true);
                    }
                    return self.error("invalid assignment target", span);
                }
                self.simple_target_pat(e, false)
            }
            _ => self.simple_target_pat(e, top),
        }
    }

    /// An element of an array/object assignment pattern (may have a default).
    fn assign_elem_pat(&mut self, e: ExprId) -> PResult<PatId> {
        if let ExprKind::Assign {
            op: AssignOp::Assign,
            target,
            value,
        } = self.ast[e].kind
        {
            let span = self.ast[e].span;
            if let PatKind::Ident(name) = self.ast[target].kind
                && self.ctx.strict
                && (name == Atom::EVAL || name == Atom::ARGUMENTS)
            {
                return self.error(
                    "invalid assignment target in strict mode",
                    self.ast[target].span,
                );
            }
            return Ok(self.ast.pat(
                span,
                PatKind::Assign {
                    target,
                    default: value,
                },
            ));
        }
        self.assign_target_pat(e, false)
    }

    // ------------------------------------------------- arrow parameters

    /// Converts an arrow parameter expression (possibly `x = default`) to a binding element.
    pub(crate) fn binding_param_pat(&mut self, e: ExprId) -> PResult<PatId> {
        if let ExprKind::Assign {
            op: AssignOp::Assign,
            target,
            value,
        } = self.ast[e].kind
        {
            self.check_binding_pat(target)?;
            let span = self.ast[e].span;
            return Ok(self.ast.pat(
                span,
                PatKind::Assign {
                    target,
                    default: value,
                },
            ));
        }
        if matches!(self.ast[e].kind, ExprKind::Assign { .. }) {
            return self.error("invalid destructuring target", self.ast[e].span);
        }
        self.binding_target_pat(e)
    }

    /// Converts an expression to a binding pattern (no defaults at the top).
    pub(crate) fn binding_target_pat(&mut self, e: ExprId) -> PResult<PatId> {
        let span = self.ast[e].span;
        match &self.ast[e].kind {
            ExprKind::Ident(name) => {
                let name = *name;
                self.check_identifier(name, span, true)?;
                Ok(self.ast.pat(span, PatKind::Ident(name)))
            }
            ExprKind::Array(elems) => {
                if self.spread_trailing.contains(&e) {
                    return self.error("rest element may not have a trailing comma", span);
                }
                let elems = elems.clone();
                let mut out = Vec::with_capacity(elems.len());
                let mut rest = None;
                for (i, el) in elems.iter().enumerate() {
                    match *el {
                        ArrayElement::Hole => out.push(None),
                        ArrayElement::Expr(x) => out.push(Some(self.binding_param_pat(x)?)),
                        ArrayElement::Spread(x) => {
                            if i + 1 != elems.len() {
                                return self
                                    .error("rest element must be last element", self.ast[x].span);
                            }
                            rest = Some(self.binding_target_pat(x)?);
                        }
                    }
                }
                Ok(self.ast.pat(
                    span,
                    PatKind::Array {
                        elements: out.into_boxed_slice(),
                        rest,
                    },
                ))
            }
            ExprKind::Object(members) => {
                if self.spread_trailing.contains(&e) {
                    return self.error("rest element may not have a trailing comma", span);
                }
                let members = members.clone();
                let mut props = Vec::with_capacity(members.len());
                let mut rest = None;
                for (i, m) in members.iter().enumerate() {
                    match m {
                        ObjectMember::Property(p) => {
                            let (value, shorthand) = match p.kind {
                                PropKind::Init => (self.binding_param_pat(p.value)?, false),
                                PropKind::Shorthand => (self.binding_param_pat(p.value)?, true),
                                _ => return self.error("invalid destructuring target", p.span),
                            };
                            props.push(PatProp {
                                span: p.span,
                                key: p.key,
                                key_span: p.key_span,
                                value,
                                shorthand,
                            });
                        }
                        ObjectMember::Spread(x) => {
                            if i + 1 != members.len() {
                                return self
                                    .error("rest element must be last element", self.ast[*x].span);
                            }
                            if !matches!(self.ast[*x].kind, ExprKind::Ident(_)) {
                                return self.error("invalid rest element", self.ast[*x].span);
                            }
                            rest = Some(self.binding_target_pat(*x)?);
                        }
                    }
                }
                Ok(self.ast.pat(
                    span,
                    PatKind::Object {
                        properties: props.into_boxed_slice(),
                        rest,
                    },
                ))
            }
            _ => self.error("invalid destructuring target", span),
        }
    }

    /// Re-validates an already converted pattern as a binding pattern.
    pub(crate) fn check_binding_pat(&mut self, p: PatId) -> PResult<()> {
        let span = self.ast[p].span;
        match &self.ast[p].kind {
            PatKind::Ident(name) => {
                let name = *name;
                self.check_identifier(name, span, true)
            }
            PatKind::Expr(_) => self.error("invalid destructuring target", span),
            PatKind::Array { elements, rest } => {
                let elements: Vec<PatId> = elements.iter().flatten().copied().collect();
                let rest = *rest;
                for el in elements {
                    self.check_binding_pat(el)?;
                }
                if let Some(r) = rest {
                    self.check_binding_pat(r)?;
                }
                Ok(())
            }
            PatKind::Object { properties, rest } => {
                let values: Vec<PatId> = properties.iter().map(|p| p.value).collect();
                let rest = *rest;
                for v in values {
                    self.check_binding_pat(v)?;
                }
                if let Some(r) = rest {
                    if !matches!(self.ast[r].kind, PatKind::Ident(_)) {
                        return self.error("invalid rest element", self.ast[r].span);
                    }
                    self.check_binding_pat(r)?;
                }
                Ok(())
            }
            PatKind::Assign { target, .. } => {
                let t = *target;
                self.check_binding_pat(t)
            }
        }
    }

    // ------------------------------------------------- binding patterns

    /// `BindingIdentifier` or `BindingPattern`.
    pub(crate) fn parse_binding_target(&mut self) -> PResult<PatId> {
        self.enter()?;
        let start = self.tok.start;
        let r = match self.tok.kind {
            T::LBracket => self.parse_array_binding(start),
            T::LBrace => self.parse_object_binding(start),
            _ => {
                let id = self.binding_identifier()?;
                Ok(self.ast.pat(id.span, PatKind::Ident(id.name)))
            }
        };
        self.leave();
        r
    }

    /// `BindingElement`: a target with an optional initializer.
    pub(crate) fn parse_binding_element(&mut self) -> PResult<PatId> {
        let start = self.tok.start;
        let target = self.parse_binding_target()?;
        if self.eat(T::Eq)? {
            let default = self.with_in(|p| p.parse_assign())?;
            let span = self.span_from(start);
            return Ok(self.ast.pat(span, PatKind::Assign { target, default }));
        }
        Ok(target)
    }

    fn parse_array_binding(&mut self, start: u32) -> PResult<PatId> {
        self.next()?;
        let mut elements = Vec::new();
        let mut rest = None;
        while self.tok.kind != T::RBracket {
            if self.tok.kind == T::Comma {
                self.next()?;
                elements.push(None);
                continue;
            }
            if self.eat(T::Ellipsis)? {
                rest = Some(self.parse_binding_target()?);
                if self.tok.kind != T::RBracket {
                    return self.error("rest element must be last element", self.tok.span());
                }
                break;
            }
            elements.push(Some(self.parse_binding_element()?));
            if self.tok.kind != T::RBracket {
                self.expect(T::Comma)?;
            }
        }
        self.next()?;
        let span = self.span_from(start);
        Ok(self.ast.pat(
            span,
            PatKind::Array {
                elements: elements.into_boxed_slice(),
                rest,
            },
        ))
    }

    fn parse_object_binding(&mut self, start: u32) -> PResult<PatId> {
        self.next()?;
        let mut props = Vec::new();
        let mut rest = None;
        while self.tok.kind != T::RBrace {
            if self.eat(T::Ellipsis)? {
                let id = self.binding_identifier()?;
                rest = Some(self.ast.pat(id.span, PatKind::Ident(id.name)));
                if self.tok.kind != T::RBrace {
                    return self.error("rest element must be last element", self.tok.span());
                }
                break;
            }
            let pstart = self.tok.start;
            let key_tok = self.tok;
            let (key, key_span) = self.parse_property_key(false)?;
            let (value, shorthand) = if self.eat(T::Colon)? {
                (self.parse_binding_element()?, false)
            } else {
                if key_tok.kind != T::Ident {
                    if key_tok.kind.is_keyword() {
                        let n = self.lx.atoms.to_string_lossy(key_tok.atom);
                        return self.error(format!("unexpected reserved word '{n}'"), key_span);
                    }
                    return self.error("invalid shorthand property in pattern", key_span);
                }
                self.check_identifier(key_tok.atom, key_span, true)?;
                let target = self.ast.pat(key_span, PatKind::Ident(key_tok.atom));
                let v = if self.eat(T::Eq)? {
                    let default = self.with_in(|p| p.parse_assign())?;
                    let span = self.span_from(pstart);
                    self.ast.pat(span, PatKind::Assign { target, default })
                } else {
                    target
                };
                (v, true)
            };
            props.push(PatProp {
                span: self.span_from(pstart),
                key,
                key_span,
                value,
                shorthand,
            });
            if self.tok.kind != T::RBrace {
                self.expect(T::Comma)?;
            }
        }
        self.next()?;
        let span = self.span_from(start);
        Ok(self.ast.pat(
            span,
            PatKind::Object {
                properties: props.into_boxed_slice(),
                rest,
            },
        ))
    }

    /// Collects `BoundNames` of a binding pattern.
    pub(crate) fn bound_names(&self, p: PatId, out: &mut Vec<(Atom, Span)>) {
        let pat = &self.ast[p];
        match &pat.kind {
            PatKind::Ident(name) => out.push((*name, pat.span)),
            PatKind::Expr(_) => {}
            PatKind::Array { elements, rest } => {
                for el in elements.iter().flatten() {
                    self.bound_names(*el, out);
                }
                if let Some(r) = rest {
                    self.bound_names(*r, out);
                }
            }
            PatKind::Object { properties, rest } => {
                for prop in properties.iter() {
                    self.bound_names(prop.value, out);
                }
                if let Some(r) = rest {
                    self.bound_names(*r, out);
                }
            }
            PatKind::Assign { target, .. } => self.bound_names(*target, out),
        }
    }

    /// Declares all names bound by `p`.
    pub(crate) fn declare_pattern(
        &mut self,
        p: PatId,
        kind: BindKind,
        for_of_var: bool,
    ) -> PResult<()> {
        if let PatKind::Ident(name) = self.ast[p].kind {
            let span = self.ast[p].span;
            if kind == BindKind::Lexical && name == Atom::LET {
                return self.error("'let' cannot be used as a lexically bound name", span);
            }
            return self.declare(name, span, kind, for_of_var);
        }
        let mut names = Vec::new();
        self.bound_names(p, &mut names);
        for (name, span) in names {
            if kind == BindKind::Lexical && name == Atom::LET {
                return self.error("'let' cannot be used as a lexically bound name", span);
            }
            self.declare(name, span, kind, for_of_var)?;
        }
        Ok(())
    }
}
