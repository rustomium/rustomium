//! Module items: imports and exports ([§16.2](https://tc39.es/ecma262/#sec-modules)).

use super::{BindKind, PResult, Parser};
use crate::ast::{
    ExportDecl, ExportSpecifier, Ident, ImportAttribute, ImportDecl, ImportPhase, ImportSpecifier,
    ModuleExportName, StmtId, StmtKind,
};
use crate::atom::Atom;
use crate::lexer::T;
use crate::span::Span;

impl Parser<'_> {
    /// `ModuleItem`.
    pub(crate) fn parse_module_item(&mut self) -> PResult<StmtId> {
        match self.tok.kind {
            T::Import => {
                let n = self.peek();
                if matches!(n.kind, T::LParen | T::Dot) {
                    return self.parse_statement_list_item();
                }
                self.parse_import()
            }
            T::Export => self.parse_export(),
            _ => self.parse_statement_list_item(),
        }
    }

    fn module_specifier(&mut self) -> PResult<Atom> {
        if self.tok.kind != T::String {
            return self.error("expected a module specifier string", self.tok.span());
        }
        self.check_string_token()?;
        let a = self.tok.atom;
        self.next()?;
        Ok(a)
    }

    /// `ModuleExportName`: an `IdentifierName` or a well-formed string.
    fn module_export_name(&mut self) -> PResult<ModuleExportName> {
        let span = self.tok.span();
        if self.tok.kind == T::String {
            self.check_string_token()?;
            let name = self.tok.atom;
            if !well_formed(self.lx.atoms.get(name)) {
                return self.error(
                    "module export names must be well-formed Unicode strings",
                    span,
                );
            }
            self.next()?;
            return Ok(ModuleExportName {
                name,
                span,
                is_string: true,
            });
        }
        if !self.tok.kind.is_identifier_name() {
            return self.unexpected();
        }
        let name = self.tok.atom;
        self.next()?;
        Ok(ModuleExportName {
            name,
            span,
            is_string: false,
        })
    }

    /// `WithClause` ([§16.2.2](https://tc39.es/ecma262/#prod-WithClause)).
    fn parse_with_clause(&mut self) -> PResult<Box<[ImportAttribute]>> {
        if self.tok.kind != T::With {
            return Ok(Box::new([]));
        }
        self.next()?;
        self.expect(T::LBrace)?;
        let mut attrs: Vec<ImportAttribute> = Vec::new();
        while self.tok.kind != T::RBrace {
            let start = self.tok.start;
            let key = match self.tok.kind {
                T::String => {
                    self.check_string_token()?;
                    self.tok.atom
                }
                k if k.is_identifier_name() => self.tok.atom,
                _ => return self.unexpected(),
            };
            let key_span = self.tok.span();
            self.next()?;
            self.expect(T::Colon)?;
            if self.tok.kind != T::String {
                return self.error("import attribute values must be strings", self.tok.span());
            }
            self.check_string_token()?;
            let value = self.tok.atom;
            self.next()?;
            if attrs.iter().any(|a| a.key == key) {
                return self.error("duplicate import attribute", key_span);
            }
            attrs.push(ImportAttribute {
                span: self.span_from(start),
                key,
                value,
            });
            if self.tok.kind != T::RBrace {
                self.expect(T::Comma)?;
            }
        }
        self.next()?;
        Ok(attrs.into_boxed_slice())
    }

    fn import_binding(&mut self) -> PResult<Ident> {
        let id = self.binding_identifier()?;
        self.declare(id.name, id.span, BindKind::Lexical, false)?;
        Ok(id)
    }

    /// `ImportDeclaration` ([§16.2.2](https://tc39.es/ecma262/#sec-imports)).
    fn parse_import(&mut self) -> PResult<StmtId> {
        let start = self.tok.start;
        self.next()?;
        let mut specifiers = Vec::new();
        let has_clause = self.tok.kind != T::String;
        // `import source x from …` (not `import source from …`, which
        // imports a default binding named `source`).
        if self.at_contextual(Atom::SOURCE) {
            let (a, b) = self.peek2();
            if a.kind == T::Ident
                && (a.atom != Atom::FROM
                    || a.escaped
                    || (b.kind == T::Ident && b.atom == Atom::FROM && !b.escaped))
            {
                self.next()?;
                specifiers.push(ImportSpecifier::Default(self.import_binding()?));
                return self.finish_import(start, ImportPhase::Source, specifiers, true);
            }
        }
        // `import defer * as ns from …`.
        if self.at_contextual(Atom::DEFER) && self.peek().kind == T::Star {
            self.next()?;
            self.next()?;
            if !self.at_contextual(Atom::AS) {
                return self.error("expected 'as' after '*'", self.tok.span());
            }
            self.next()?;
            specifiers.push(ImportSpecifier::Namespace(self.import_binding()?));
            return self.finish_import(start, ImportPhase::Defer, specifiers, true);
        }
        if has_clause {
            if self.tok.kind == T::Ident {
                specifiers.push(ImportSpecifier::Default(self.import_binding()?));
                if !self.eat(T::Comma)? {
                    return self.finish_import(start, ImportPhase::Evaluation, specifiers, true);
                }
            }
            match self.tok.kind {
                T::Star => {
                    self.next()?;
                    if !self.at_contextual(Atom::AS) {
                        return self.error("expected 'as' after '*'", self.tok.span());
                    }
                    self.next()?;
                    specifiers.push(ImportSpecifier::Namespace(self.import_binding()?));
                }
                T::LBrace => {
                    self.next()?;
                    while self.tok.kind != T::RBrace {
                        let tok = self.tok;
                        let imported = self.module_export_name()?;
                        let local = if self.at_contextual(Atom::AS) {
                            self.next()?;
                            self.import_binding()?
                        } else {
                            if imported.is_string || tok.kind != T::Ident {
                                return self
                                    .error("expected 'as' after import name", self.tok.span());
                            }
                            self.check_identifier(imported.name, imported.span, true)?;
                            self.declare(imported.name, imported.span, BindKind::Lexical, false)?;
                            Ident {
                                name: imported.name,
                                span: imported.span,
                            }
                        };
                        specifiers.push(ImportSpecifier::Named { imported, local });
                        if self.tok.kind != T::RBrace {
                            self.expect(T::Comma)?;
                        }
                    }
                    self.next()?;
                }
                _ => return self.unexpected(),
            }
        }
        self.finish_import(start, ImportPhase::Evaluation, specifiers, has_clause)
    }

    fn finish_import(
        &mut self,
        start: u32,
        phase: ImportPhase,
        specifiers: Vec<ImportSpecifier>,
        has_clause: bool,
    ) -> PResult<StmtId> {
        if has_clause {
            if !self.at_contextual(Atom::FROM) {
                return self.error("expected 'from'", self.tok.span());
            }
            self.next()?;
        }
        let source = self.module_specifier()?;
        let attributes = self.parse_with_clause()?;
        self.semicolon()?;
        Ok(self.ast.stmt(
            self.span_from(start),
            StmtKind::Import(ImportDecl {
                phase,
                specifiers: specifiers.into_boxed_slice(),
                source,
                attributes,
            }),
        ))
    }

    fn add_export(&mut self, name: Atom, span: Span) -> PResult<()> {
        if self.exported.contains(name) {
            let n = self.lx.atoms.to_string_lossy(name);
            return self.error(format!("duplicate export '{n}'"), span);
        }
        self.exported.insert(name);
        Ok(())
    }

    /// `ExportDeclaration` ([§16.2.3](https://tc39.es/ecma262/#sec-exports)).
    fn parse_export(&mut self) -> PResult<StmtId> {
        let start = self.tok.start;
        self.next()?;
        let decl = match self.tok.kind {
            T::Star => {
                self.next()?;
                let exported = if self.at_contextual(Atom::AS) {
                    self.next()?;
                    let n = self.module_export_name()?;
                    self.add_export(n.name, n.span)?;
                    Some(n)
                } else {
                    None
                };
                if !self.at_contextual(Atom::FROM) {
                    return self.error("expected 'from'", self.tok.span());
                }
                self.next()?;
                let source = self.module_specifier()?;
                let attributes = self.parse_with_clause()?;
                self.semicolon()?;
                ExportDecl::All {
                    exported,
                    source,
                    attributes,
                }
            }
            T::LBrace => {
                self.next()?;
                let mut specs = Vec::new();
                let mut local_toks = Vec::new();
                while self.tok.kind != T::RBrace {
                    let sstart = self.tok.start;
                    let tok = self.tok;
                    let local = self.module_export_name()?;
                    let exported = if self.at_contextual(Atom::AS) {
                        self.next()?;
                        self.module_export_name()?
                    } else {
                        local
                    };
                    local_toks.push(tok);
                    specs.push(ExportSpecifier {
                        span: self.span_from(sstart),
                        local,
                        exported,
                    });
                    if self.tok.kind != T::RBrace {
                        self.expect(T::Comma)?;
                    }
                }
                self.next()?;
                let source = if self.at_contextual(Atom::FROM) {
                    self.next()?;
                    Some(self.module_specifier()?)
                } else {
                    None
                };
                let attributes = if source.is_some() {
                    self.parse_with_clause()?
                } else {
                    Box::new([])
                };
                self.semicolon()?;
                if source.is_none() {
                    for (s, tok) in specs.iter().zip(&local_toks) {
                        let n = s.local.name;
                        if s.local.is_string
                            || tok.kind != T::Ident
                            || n.is_reserved_word()
                            || n.is_strict_reserved_word()
                            || n == Atom::AWAIT
                        {
                            return self.error("invalid local name in export", s.local.span);
                        }
                        self.export_refs.push((n, s.local.span));
                    }
                }
                for s in &specs {
                    self.add_export(s.exported.name, s.exported.span)?;
                }
                ExportDecl::Named {
                    specifiers: specs.into_boxed_slice(),
                    source,
                    attributes,
                }
            }
            T::Default => {
                self.next()?;
                self.add_export(Atom::DEFAULT, self.tok.span())?;
                let fstart = self.tok.start;
                let is_async = self.at_contextual(Atom::ASYNC) && {
                    let n = self.peek();
                    n.kind == T::Function && !n.nl_before
                };
                if self.tok.kind == T::Function || is_async {
                    if is_async {
                        self.next()?;
                    }
                    let s = self.parse_function_declaration(fstart, is_async, true)?;
                    match self.ast[s].kind {
                        StmtKind::Function(f) => ExportDecl::DefaultFunction(f),
                        _ => ExportDecl::Declaration(s),
                    }
                } else if self.tok.kind == T::Class {
                    ExportDecl::DefaultClass(self.parse_class(true, true)?)
                } else {
                    let e = self.parse_assign()?;
                    self.semicolon()?;
                    ExportDecl::DefaultExpr(e)
                }
            }
            T::Var | T::Const | T::Function | T::Class | T::Ident => {
                let is_decl = match self.tok.kind {
                    T::Ident => {
                        self.is_let_declaration() || {
                            let n = self.peek();
                            self.at_contextual(Atom::ASYNC) && n.kind == T::Function && !n.nl_before
                        }
                    }
                    _ => true,
                };
                if !is_decl {
                    return self.unexpected();
                }
                let s = if self.tok.kind == T::Var {
                    self.parse_statement(false, false)?
                } else {
                    self.parse_statement_list_item()?
                };
                let mut names = Vec::new();
                match &self.ast[s].kind {
                    StmtKind::Var(d) => {
                        for decl in d.declarations.iter() {
                            self.bound_names(decl.target, &mut names);
                        }
                    }
                    StmtKind::Function(f) => {
                        if let Some(n) = self.ast[*f].name {
                            names.push((n.name, n.span));
                        }
                    }
                    StmtKind::Class(c) => {
                        if let Some(n) = self.ast[*c].name {
                            names.push((n.name, n.span));
                        }
                    }
                    _ => {}
                }
                for (n, sp) in names {
                    self.add_export(n, sp)?;
                }
                ExportDecl::Declaration(s)
            }
            _ => return self.unexpected(),
        };
        Ok(self.ast.stmt(self.span_from(start), StmtKind::Export(decl)))
    }

    /// Every `export { x }` must refer to a declared top-level binding
    /// ([§16.2.1.1](https://tc39.es/ecma262/#sec-module-semantics-static-semantics-early-errors)).
    pub(crate) fn check_export_refs(&self) -> PResult<()> {
        for &(name, span) in &self.export_refs {
            if !self.top_level_declared(name) {
                let n = self.lx.atoms.to_string_lossy(name);
                return self.error(format!("export '{n}' is not defined"), span);
            }
        }
        Ok(())
    }
}

/// `IsStringWellFormedUnicode`.
fn well_formed(units: &[u16]) -> bool {
    char::decode_utf16(units.iter().copied()).all(|r| r.is_ok())
}
