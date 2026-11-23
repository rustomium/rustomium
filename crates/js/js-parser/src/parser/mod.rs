//! Recursive-descent parser with early errors.
//!
//! The parser follows the syntactic grammar of
//! [ECMA-262](https://tc39.es/ecma262/#sec-syntactic-grammar) and checks the
//! early errors as it goes, using:
//!
//! - a context ([`Ctx`]) carrying the grammar parameters (`[Yield]`,
//!   `[Await]`, `[Return]`, `[In]`) and the strictness/`super`/`new.target`
//!   permissions of the enclosing function;
//! - a scope stack ([`Scope`]) for redeclaration errors
//!   ([§8.2](https://tc39.es/ecma262/#sec-static-semantics-lexicallydeclarednames));
//! - a label stack for `break`/`continue` targets;
//! - private-name scopes for `#x` resolution
//!   ([§15.7.1](https://tc39.es/ecma262/#sec-class-definitions-static-semantics-early-errors));
//! - cover-grammar bookkeeping ([`Cover`] and the `yield`/`await` positions)
//!   for `CoverParenthesizedExpressionAndArrowParameterList`,
//!   `CoverCallExpressionAndAsyncArrowHead` and `CoverInitializedName`.

mod expr;
mod func;
mod module;
mod pattern;
mod stmt;

use std::collections::HashSet;
use std::hash::BuildHasherDefault;

use crate::ast::{Argument, ArrayElement, Ast, Declarator, ExprId, ObjectMember, StmtId};
use crate::atom::Atom;
use crate::lexer::{Lexer, T, Token};
use crate::span::Span;
use crate::{Goal, ParseError, ParseOptions, Program};

/// An approximation of the current native stack pointer: the address of a
/// local. Comparing such addresses is safe and portable enough to bound
/// stack use (frame sizes differ widely between debug and release builds).
#[inline(never)]
pub(crate) fn stack_position() -> usize {
    let probe = 0u8;
    std::hint::black_box(&probe) as *const u8 as usize
}

pub(crate) type PResult<T> = Result<T, Box<ParseError>>;

/// Grammar parameters and permissions of the innermost function-like context.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Ctx {
    pub(crate) strict: bool,
    /// `[Return]`.
    pub(crate) in_function: bool,
    /// `[Await]`: `await` is an operator (async functions, module top level).
    pub(crate) is_async: bool,
    /// `[Yield]`: `yield` is an operator (generators).
    pub(crate) is_generator: bool,
    /// `await` may not be used as an identifier (modules, async code, static blocks).
    pub(crate) await_reserved: bool,
    /// Parsing the formal parameters of the current function.
    pub(crate) in_params: bool,
    pub(crate) super_prop: bool,
    pub(crate) super_call: bool,
    pub(crate) new_target: bool,
    /// Class field initializers and static blocks (`ContainsArguments`).
    pub(crate) no_arguments: bool,
    /// Directly inside a class static block (not crossing function boundaries).
    pub(crate) in_static_block: bool,
    /// Inside a class field initializer.
    pub(crate) in_field_init: bool,
}

/// Pending errors of a possible cover grammar: they are errors if the
/// expression is not reinterpreted as a pattern.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Cover {
    /// `CoverInitializedName` (`{ a = 1 }`).
    pub(crate) shorthand_assign: Option<Span>,
    /// Duplicate `__proto__` in an object literal.
    pub(crate) double_proto: Option<Span>,
}

impl Cover {
    pub(crate) fn check(&self) -> PResult<()> {
        if let Some(s) = self.shorthand_assign {
            return Err(Box::new(ParseError::new(
                "invalid shorthand property initializer",
                s,
            )));
        }
        if let Some(s) = self.double_proto {
            return Err(Box::new(ParseError::new(
                "duplicate __proto__ fields are not allowed in object literals",
                s,
            )));
        }
        Ok(())
    }

    /// Reports errors recorded at or after `start`.
    pub(crate) fn check_from(&self, start: u32) -> PResult<()> {
        let pick = |s: Option<Span>| s.filter(|s| s.start >= start);
        Cover {
            shorthand_assign: pick(self.shorthand_assign),
            double_proto: pick(self.double_proto),
        }
        .check()
    }

    /// Forgets errors recorded at or after `start` (the expression became a pattern).
    pub(crate) fn clear_from(&mut self, start: u32) {
        if self.shorthand_assign.is_some_and(|s| s.start >= start) {
            self.shorthand_assign = None;
        }
        if self.double_proto.is_some_and(|s| s.start >= start) {
            self.double_proto = None;
        }
    }
}

/// Names a [`NameSet`] holds inline before it allocates a hash set.
const NAMESET_INLINE: usize = 8;

/// A set of names; inline and linear for small sets (most scopes declare
/// a few names), hashed for large ones.
#[derive(Debug, Default)]
pub(crate) struct NameSet {
    small: [Option<Atom>; NAMESET_INLINE],
    h: Option<HashSet<Atom, BuildHasherDefault<crate::atom::FxHasher>>>,
}

impl NameSet {
    pub(crate) fn contains(&self, a: Atom) -> bool {
        match &self.h {
            Some(h) => h.contains(&a),
            None => self.small.contains(&Some(a)),
        }
    }

    pub(crate) fn insert(&mut self, a: Atom) {
        if let Some(h) = &mut self.h {
            h.insert(a);
            return;
        }
        for slot in &mut self.small {
            match slot {
                Some(x) if *x == a => return,
                Some(_) => {}
                None => {
                    *slot = Some(a);
                    return;
                }
            }
        }
        let mut h: HashSet<Atom, _> = self.small.iter().flatten().copied().collect();
        h.insert(a);
        self.h = Some(h);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScopeKind {
    /// Function body (parameters and top-level declarations).
    Function,
    /// Script or module top level.
    Top,
    /// Block, `for` head, `switch` body, class static block body.
    Block,
    /// `catch (param) { … }`; `simple` if the parameter is an identifier.
    Catch { simple: bool },
}

#[derive(Debug)]
pub(crate) struct Scope {
    kind: ScopeKind,
    lexical: NameSet,
    var: NameSet,
    functions: NameSet,
    /// The parameter name of a simple catch clause.
    catch_param: Option<Atom>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LabelKind {
    Loop,
    Switch,
    Plain,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Label {
    name: Option<Atom>,
    kind: LabelKind,
    stmt_start: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PrivateKind {
    Field,
    Method,
    Getter,
    Setter,
}

#[derive(Debug, Default)]
pub(crate) struct PrivateScope {
    declared: Vec<(Atom, PrivateKind, bool)>,
    refs: Vec<(Atom, Span)>,
}

/// How a binding is declared (for redeclaration checks).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BindKind {
    Var,
    Lexical,
    /// A plain sloppy-mode function declaration (Annex B.3.2.4 allows duplicates in blocks).
    Function,
}

/// Stacks of the elements of lists under construction. A list is built
/// on top of its stack (the lists nested in it above it, and gone by the
/// time it is complete) and moved out with [`take_from`] in one exact-size
/// allocation, instead of growing a new vector for every list. The parser
/// never recovers from errors, so an aborted list never leaves elements
/// below a list still being built.
#[derive(Default)]
pub(crate) struct Bufs {
    pub(crate) exprs: Vec<ExprId>,
    pub(crate) args: Vec<Argument>,
    pub(crate) stmts: Vec<StmtId>,
    pub(crate) decls: Vec<Declarator>,
    pub(crate) elems: Vec<ArrayElement>,
    pub(crate) members: Vec<ObjectMember>,
}

/// Moves the elements of `v` from `mark` on into a boxed slice.
pub(crate) fn take_from<T>(v: &mut Vec<T>, mark: usize) -> Box<[T]> {
    v.drain(mark..).collect()
}

pub(crate) struct Parser<'s> {
    pub(crate) lx: Lexer<'s>,
    pub(crate) tok: Token,
    pub(crate) prev_end: u32,
    pub(crate) ast: Ast,
    pub(crate) goal: Goal,
    pub(crate) ctx: Ctx,
    /// `[In]` parameter is off (inside a `for` head initializer).
    pub(crate) no_in: bool,
    pub(crate) scopes: Vec<Scope>,
    pub(crate) labels: Vec<Label>,
    pub(crate) depth: u32,
    pub(crate) max_depth: u32,
    pub(crate) stack_base: usize,
    pub(crate) max_stack_bytes: usize,
    pub(crate) yield_pos: Option<u32>,
    pub(crate) await_pos: Option<u32>,
    pub(crate) await_ident_pos: Option<u32>,
    /// Array/object literals ending with `...x,` (invalid as patterns).
    pub(crate) spread_trailing: Vec<ExprId>,
    pub(crate) private: Vec<PrivateScope>,
    pub(crate) exported: NameSet,
    pub(crate) export_refs: Vec<(Atom, Span)>,
    /// Directly inside a `case`/`default` clause (for `using` declarations).
    pub(crate) in_case_clause: bool,
    /// List buffers.
    pub(crate) bufs: Bufs,
}

impl std::fmt::Debug for Parser<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Parser")
            .field("pos", &self.tok.start)
            .finish()
    }
}

pub(crate) fn token_desc(kind: T) -> &'static str {
    match kind {
        T::Eof => "end of input",
        T::Ident => "identifier",
        T::PrivateName => "private name",
        T::String => "string",
        T::Number | T::BigInt => "number",
        T::RegExp => "regular expression",
        T::Template | T::TemplateHead | T::TemplateMiddle | T::TemplateTail => "template",
        T::LBrace => "'{'",
        T::RBrace => "'}'",
        T::LParen => "'('",
        T::RParen => "')'",
        T::LBracket => "'['",
        T::RBracket => "']'",
        T::Semi => "';'",
        T::Comma => "','",
        T::Colon => "':'",
        T::Arrow => "'=>'",
        T::Eq => "'='",
        T::Dot => "'.'",
        _ => "token",
    }
}

impl<'s> Parser<'s> {
    pub(crate) fn new(source: &'s str, goal: Goal, opts: &ParseOptions) -> Self {
        let module = goal == Goal::Module;
        let dummy = Token {
            kind: T::Eof,
            start: 0,
            end: 0,
            nl_before: false,
            escaped: false,
            flags: 0,
            atom: Atom::EMPTY,
            atom2: Atom::EMPTY,
            num: 0.0,
            aux: 0,
        };
        let mut p = Parser {
            lx: Lexer::new(source, module),
            tok: dummy,
            prev_end: 0,
            ast: Ast::with_capacity_for(source.len()),
            goal,
            ctx: Ctx {
                strict: module,
                is_async: module,
                await_reserved: module,
                ..Ctx::default()
            },
            no_in: false,
            scopes: Vec::new(),
            labels: Vec::new(),
            depth: 0,
            max_depth: opts.max_depth,
            stack_base: stack_position(),
            max_stack_bytes: opts.max_stack_bytes,
            yield_pos: None,
            await_pos: None,
            await_ident_pos: None,
            spread_trailing: Vec::new(),
            private: Vec::new(),
            exported: NameSet::default(),
            export_refs: Vec::new(),
            in_case_clause: false,
            bufs: Bufs::default(),
        };
        if let Some(e) = &opts.eval {
            p.ctx.strict = e.strict;
            p.ctx.new_target = e.new_target;
            p.ctx.super_prop = e.super_prop;
            p.ctx.super_call = e.super_call;
            p.ctx.no_arguments = e.in_field_init;
            p.ctx.in_field_init = e.in_field_init;
            if !e.private_names.is_empty() {
                let mut declared = Vec::new();
                for n in &e.private_names {
                    let a = p.lx.atoms.intern(n);
                    declared.push((a, PrivateKind::Field, false));
                }
                p.private.push(PrivateScope {
                    declared,
                    refs: Vec::new(),
                });
            }
        }
        p
    }

    pub(crate) fn parse_program(mut self) -> PResult<Program> {
        self.next()?;
        self.push_scope(ScopeKind::Top);
        let module = self.goal == Goal::Module;
        let body = if module {
            let mut body = Vec::new();
            while self.tok.kind != T::Eof {
                body.push(self.parse_module_item()?);
            }
            self.check_export_refs()?;
            body
        } else {
            self.parse_directives_and_statements(T::Eof, None)?
                .into_vec()
        };
        while !self.private.is_empty() {
            self.pop_private()?;
        }
        let span = Span::new(0, self.lx.source().len() as u32);
        self.ast.shrink_to_fit();
        Ok(Program {
            ast: self.ast,
            atoms: self.lx.atoms,
            body: body.into_boxed_slice(),
            goal: self.goal,
            strict: self.ctx.strict,
            span,
        })
    }

    // ----------------------------------------------------------- tokens

    pub(crate) fn next(&mut self) -> PResult<()> {
        self.prev_end = self.tok.end;
        self.tok = self.lx.next_token()?;
        Ok(())
    }

    /// Looks at the token after the current one (with `/` as division).
    pub(crate) fn peek(&mut self) -> Token {
        let save = self.lx.pos;
        let t = self.lx.next_token().unwrap_or(Token {
            kind: T::Eof,
            ..self.tok
        });
        self.lx.pos = save;
        t
    }

    pub(crate) fn eat(&mut self, k: T) -> PResult<bool> {
        if self.tok.kind == k {
            self.next()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(crate) fn expect(&mut self, k: T) -> PResult<()> {
        if self.tok.kind == k {
            self.next()
        } else {
            Err(self.err_at(
                format!("expected {}, found {}", token_desc(k), self.tok_text()),
                self.tok.span(),
            ))
        }
    }

    /// The current token is the contextual keyword `a` written without escapes.
    pub(crate) fn at_contextual(&self, a: Atom) -> bool {
        self.tok.kind == T::Ident && self.tok.atom == a && !self.tok.escaped
    }

    pub(crate) fn tok_text(&self) -> String {
        if self.tok.kind == T::Eof {
            return "end of input".into();
        }
        let s = &self.lx.source()[self.tok.start as usize..self.tok.end as usize];
        let mut t: String = s.chars().take(24).collect();
        if t.len() < s.len() {
            t.push('…');
        }
        format!("'{t}'")
    }

    pub(crate) fn err_at(&self, msg: impl Into<String>, span: Span) -> Box<ParseError> {
        Box::new(ParseError::new(msg, span))
    }

    pub(crate) fn unexpected<T>(&self) -> PResult<T> {
        Err(self.err_at(format!("unexpected {}", self.tok_text()), self.tok.span()))
    }

    pub(crate) fn error<T>(&self, msg: impl Into<String>, span: Span) -> PResult<T> {
        Err(self.err_at(msg, span))
    }

    /// Automatic semicolon insertion ([§12.10](https://tc39.es/ecma262/#sec-automatic-semicolon-insertion)).
    pub(crate) fn semicolon(&mut self) -> PResult<()> {
        if self.eat(T::Semi)? {
            return Ok(());
        }
        if self.tok.kind == T::RBrace || self.tok.kind == T::Eof || self.tok.nl_before {
            return Ok(());
        }
        Err(self.err_at(
            format!("expected ';', found {}", self.tok_text()),
            self.tok.span(),
        ))
    }

    pub(crate) fn can_insert_semicolon(&self) -> bool {
        self.tok.kind == T::Semi
            || self.tok.kind == T::RBrace
            || self.tok.kind == T::Eof
            || self.tok.nl_before
    }

    pub(crate) fn span_from(&self, start: u32) -> Span {
        Span::new(start, self.prev_end.max(start))
    }

    /// Enters a nested syntactic construct. Fails with "too much nesting"
    /// when either the nesting depth or the native stack used since the
    /// start of parsing exceeds the configured limits.
    pub(crate) fn enter(&mut self) -> PResult<()> {
        self.depth += 1;
        if self.depth > self.max_depth
            || stack_position().abs_diff(self.stack_base) > self.max_stack_bytes
        {
            return Err(self.err_at("too much nesting", self.tok.span()));
        }
        Ok(())
    }

    pub(crate) fn leave(&mut self) {
        self.depth -= 1;
    }

    /// Runs `f` with the `[In]` parameter on.
    pub(crate) fn with_in<R>(&mut self, f: impl FnOnce(&mut Self) -> PResult<R>) -> PResult<R> {
        let old = std::mem::replace(&mut self.no_in, false);
        let r = f(self);
        self.no_in = old;
        r
    }

    // ----------------------------------------------------------- scopes

    pub(crate) fn push_scope(&mut self, kind: ScopeKind) {
        self.scopes.push(Scope {
            kind,
            lexical: NameSet::default(),
            var: NameSet::default(),
            functions: NameSet::default(),
            catch_param: None,
        });
    }

    pub(crate) fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    fn treat_functions_as_var(&self, scope: &Scope) -> bool {
        scope.kind == ScopeKind::Function
            || (scope.kind == ScopeKind::Top && self.goal == Goal::Script)
    }

    pub(crate) fn set_catch_param(&mut self, name: Atom) {
        if let Some(s) = self.scopes.last_mut() {
            s.catch_param = Some(name);
        }
    }

    /// Declares `name` ([§8.2](https://tc39.es/ecma262/#sec-syntax-directed-operations-scope-analysis)
    /// early errors for redeclarations). `for_of_var` marks `for (var x of …)`,
    /// which may not redeclare a catch parameter (Annex B.3.4).
    pub(crate) fn declare(
        &mut self,
        name: Atom,
        span: Span,
        kind: BindKind,
        for_of_var: bool,
    ) -> PResult<()> {
        let redeclared = match kind {
            BindKind::Lexical => {
                let Some(scope) = self.scopes.last() else {
                    return Ok(());
                };
                let r = scope.lexical.contains(name)
                    || scope.functions.contains(name)
                    || scope.var.contains(name);
                self.scopes.last_mut().expect("scope").lexical.insert(name);
                r
            }
            BindKind::Function => {
                let Some(scope) = self.scopes.last() else {
                    return Ok(());
                };
                let r = if self.treat_functions_as_var(scope) {
                    scope.lexical.contains(name)
                } else {
                    scope.lexical.contains(name) || scope.var.contains(name)
                };
                self.scopes
                    .last_mut()
                    .expect("scope")
                    .functions
                    .insert(name);
                r
            }
            BindKind::Var => {
                let mut r = false;
                for i in (0..self.scopes.len()).rev() {
                    let scope = &self.scopes[i];
                    let catch_ok = matches!(scope.kind, ScopeKind::Catch { simple: true })
                        && scope.catch_param == Some(name)
                        && !for_of_var;
                    if (scope.lexical.contains(name) && !catch_ok)
                        || (!self.treat_functions_as_var(scope) && scope.functions.contains(name))
                    {
                        r = true;
                        break;
                    }
                    let stop = matches!(scope.kind, ScopeKind::Function | ScopeKind::Top);
                    self.scopes[i].var.insert(name);
                    if stop {
                        break;
                    }
                }
                r
            }
        };
        if redeclared {
            let n = self.lx.atoms.to_string_lossy(name);
            return self.error(format!("identifier '{n}' has already been declared"), span);
        }
        Ok(())
    }

    /// Whether `name` is declared at the top level (for `export { name }`).
    pub(crate) fn top_level_declared(&self, name: Atom) -> bool {
        self.scopes.first().is_some_and(|s| {
            s.lexical.contains(name) || s.var.contains(name) || s.functions.contains(name)
        })
    }

    pub(crate) fn current_scope_kind(&self) -> ScopeKind {
        self.scopes.last().map_or(ScopeKind::Top, |s| s.kind)
    }

    // ----------------------------------------------------------- labels

    pub(crate) fn push_label(&mut self, name: Option<Atom>, kind: LabelKind, stmt_start: u32) {
        self.labels.push(Label {
            name,
            kind,
            stmt_start,
        });
    }

    pub(crate) fn pop_label(&mut self) {
        self.labels.pop();
    }

    // ----------------------------------------------------------- privates

    pub(crate) fn use_private(&mut self, name: Atom, span: Span) -> PResult<()> {
        match self.private.last_mut() {
            Some(p) => {
                p.refs.push((name, span));
                Ok(())
            }
            None => {
                let n = self.lx.atoms.to_string_lossy(name);
                self.error(
                    format!("private field '#{n}' must be declared in an enclosing class"),
                    span,
                )
            }
        }
    }

    pub(crate) fn declare_private(
        &mut self,
        name: Atom,
        kind: PrivateKind,
        is_static: bool,
        span: Span,
    ) -> PResult<()> {
        let Some(p) = self.private.last_mut() else {
            return Ok(());
        };
        for &(n, k, s) in &p.declared {
            if n == name {
                let pair = matches!(
                    (k, kind),
                    (PrivateKind::Getter, PrivateKind::Setter)
                        | (PrivateKind::Setter, PrivateKind::Getter)
                ) && s == is_static;
                if !pair {
                    let n = self.lx.atoms.to_string_lossy(name);
                    return self.error(format!("duplicate private name '#{n}'"), span);
                }
            }
        }
        p.declared.push((name, kind, is_static));
        Ok(())
    }

    pub(crate) fn pop_private(&mut self) -> PResult<()> {
        let Some(p) = self.private.pop() else {
            return Ok(());
        };
        for (name, span) in p.refs {
            if p.declared.iter().any(|&(n, _, _)| n == name) {
                continue;
            }
            match self.private.last_mut() {
                Some(outer) => outer.refs.push((name, span)),
                None => {
                    let n = self.lx.atoms.to_string_lossy(name);
                    return self.error(
                        format!("private field '#{n}' must be declared in an enclosing class"),
                        span,
                    );
                }
            }
        }
        Ok(())
    }

    // ----------------------------------------------------------- identifiers

    /// Early errors for an `IdentifierReference`, `BindingIdentifier` or
    /// `LabelIdentifier` ([§13.1.1](https://tc39.es/ecma262/#sec-identifiers-static-semantics-early-errors)).
    pub(crate) fn check_identifier(
        &mut self,
        name: Atom,
        span: Span,
        binding: bool,
    ) -> PResult<()> {
        if name.is_reserved_word() {
            let n = self.lx.atoms.to_string_lossy(name);
            return self.error(format!("unexpected reserved word '{n}'"), span);
        }
        if self.ctx.strict && name.is_strict_reserved_word() {
            let n = self.lx.atoms.to_string_lossy(name);
            return self.error(format!("'{n}' is a reserved word in strict mode"), span);
        }
        if name == Atom::YIELD && (self.ctx.is_generator || self.ctx.strict) {
            return self.error("'yield' is not a valid identifier here", span);
        }
        if name == Atom::AWAIT {
            if self.ctx.is_async || self.ctx.await_reserved || self.ctx.in_static_block {
                return self.error("'await' is not a valid identifier here", span);
            }
            if self.await_ident_pos.is_none() {
                self.await_ident_pos = Some(span.start);
            }
        }
        if binding && self.ctx.strict && (name == Atom::EVAL || name == Atom::ARGUMENTS) {
            let n = self.lx.atoms.to_string_lossy(name);
            return self.error(
                format!("'{n}' cannot be a binding name in strict mode"),
                span,
            );
        }
        if !binding && name == Atom::ARGUMENTS && self.ctx.no_arguments {
            return self.error(
                "'arguments' is not allowed in class field initializers or static blocks",
                span,
            );
        }
        Ok(())
    }

    /// Early errors for a `LabelIdentifier` (like an identifier reference,
    /// but `arguments` is allowed everywhere).
    pub(crate) fn check_label(&mut self, name: Atom, span: Span) -> PResult<()> {
        let saved = self.ctx.no_arguments;
        self.ctx.no_arguments = false;
        let r = self.check_identifier(name, span, false);
        self.ctx.no_arguments = saved;
        r
    }

    /// Parses a `BindingIdentifier`.
    pub(crate) fn binding_identifier(&mut self) -> PResult<crate::ast::Ident> {
        if self.tok.kind != T::Ident {
            if self.tok.kind.is_keyword() {
                let n = self.lx.atoms.to_string_lossy(self.tok.atom);
                return self.error(format!("unexpected reserved word '{n}'"), self.tok.span());
            }
            return self.unexpected();
        }
        let name = self.tok.atom;
        let span = self.tok.span();
        self.check_identifier(name, span, true)?;
        self.next()?;
        Ok(crate::ast::Ident { name, span })
    }

    /// Parses directives and statements up to `end` (used for script and
    /// function bodies). `simple_params` is `Some` for function bodies:
    /// `"use strict"` is an error with non-simple parameters.
    pub(crate) fn parse_directives_and_statements(
        &mut self,
        end: T,
        simple_params: Option<bool>,
    ) -> PResult<Box<[StmtId]>> {
        let mark = self.bufs.stmts.len();
        let mut prologue = true;
        let mut octal: Option<Span> = None;
        while self.tok.kind != end {
            if self.tok.kind == T::Eof {
                return self.unexpected();
            }
            if prologue {
                if self.tok.kind != T::String {
                    prologue = false;
                } else {
                    let t = self.tok;
                    let stmt = self.parse_statement_list_item()?;
                    self.bufs.stmts.push(stmt);
                    let is_directive = matches!(
                        &self.ast[stmt].kind,
                        crate::ast::StmtKind::Expr(e) if self.ast[*e].span == t.span()
                    );
                    if !is_directive {
                        prologue = false;
                        continue;
                    }
                    let raw = &self.lx.source()[t.start as usize + 1..t.end as usize - 1];
                    if raw == "use strict" {
                        if simple_params == Some(false) {
                            return self.error(
                                "\"use strict\" not allowed in function with non-simple parameters",
                                t.span(),
                            );
                        }
                        if let Some(o) = octal {
                            return self
                                .error("octal escape sequences are not allowed in strict mode", o);
                        }
                        self.ctx.strict = true;
                    }
                    if t.flags & crate::lexer::FLAG_OCTAL != 0 && octal.is_none() {
                        octal = Some(t.span());
                    }
                    continue;
                }
            }
            let stmt = self.parse_statement_list_item()?;
            self.bufs.stmts.push(stmt);
        }
        Ok(take_from(&mut self.bufs.stmts, mark))
    }
}
