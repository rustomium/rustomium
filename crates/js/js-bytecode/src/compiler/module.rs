//! Modules ([§16.2](https://tc39.es/ecma262/#sec-modules)) and shared
//! literal conversions.

use std::rc::Rc;

use oxide_js_parser::ast::{ExportDecl, ImportPhase, ImportSpecifier, StmtId, StmtKind};
use oxide_js_parser::atom::Atom;

use super::expr::FnName;
use super::{CResult, Compiler};
use crate::code::{CodeBlock, Insn, ScopeInfo};
use crate::scope::BindName;
use crate::string::JsStr;

/// A requested module (`import … from "x"`).
#[derive(Debug, Clone, PartialEq)]
pub struct ModuleRequest {
    /// Specifier.
    pub specifier: JsStr,
    /// Import attributes (`with { type: "json" }`).
    pub attributes: Vec<(JsStr, JsStr)>,
    /// Import phase (`import source`, `import defer`).
    pub phase: ImportPhase,
}

/// An import binding.
#[derive(Debug, Clone)]
pub struct ModuleImport {
    /// Index into [`ModuleInfo::requests`].
    pub request: u32,
    /// Imported name, or `None` for a namespace import.
    pub import_name: Option<JsStr>,
    /// Environment slot of the local binding.
    pub slot: u32,
}

/// An export entry.
#[derive(Debug, Clone)]
pub enum ModuleExport {
    /// `export { local as name }` of a local binding.
    Local {
        /// Exported name.
        name: JsStr,
        /// Environment slot.
        slot: u32,
    },
    /// Re-export of another module's binding (`import_name` = `None` for
    /// `export * as name from`).
    Indirect {
        /// Exported name.
        name: JsStr,
        /// Request index.
        request: u32,
        /// Name in the other module (`None` = namespace).
        import_name: Option<JsStr>,
    },
    /// `export * from`.
    Star {
        /// Request index.
        request: u32,
    },
}

/// Static module information.
#[derive(Debug, Clone)]
pub struct ModuleInfo {
    /// Requested modules in source order.
    pub requests: Vec<ModuleRequest>,
    /// Imports.
    pub imports: Vec<ModuleImport>,
    /// Exports.
    pub exports: Vec<ModuleExport>,
    /// Hoisted function declarations: (env slot, code).
    pub functions: Vec<(u32, Rc<CodeBlock>)>,
    /// Layout of the module environment.
    pub env: Rc<ScopeInfo>,
    /// Whether the body uses top-level `await`.
    pub has_tla: bool,
}

#[derive(Debug, Default)]
pub(super) struct ModuleBuilder;

impl Compiler<'_> {
    fn module_slot(&self, name: Atom) -> Option<u32> {
        let s = &self.res.scopes[0];
        s.find(BindName::Atom(name)).map(|i| s.bindings[i].slot)
    }

    fn request(
        &self,
        requests: &mut Vec<ModuleRequest>,
        source: Atom,
        attrs: &[oxide_js_parser::ast::ImportAttribute],
        phase: ImportPhase,
    ) -> u32 {
        let req = ModuleRequest {
            specifier: self.atom_str(source),
            attributes: attrs
                .iter()
                .map(|a| (self.atom_str(a.key), self.atom_str(a.value)))
                .collect(),
            phase,
        };
        if let Some(i) = requests.iter().position(|r| *r == req) {
            return i as u32;
        }
        requests.push(req);
        requests.len() as u32 - 1
    }

    pub(super) fn module_body(&mut self, body: &[StmtId]) -> CResult<ModuleInfo> {
        let ast = self.ast;
        self.fs.scope = 0;
        self.module = Some(ModuleBuilder);
        let mut requests = Vec::new();
        let mut imports = Vec::new();
        let mut exports = Vec::new();
        let mut functions = Vec::new();
        // Import bindings (local name → (request, import name)).
        let mut import_map: Vec<(Atom, u32, Option<JsStr>)> = Vec::new();
        for &s in body {
            match &ast[s].kind {
                StmtKind::Import(imp) => {
                    let r = self.request(&mut requests, imp.source, &imp.attributes, imp.phase);
                    for spec in imp.specifiers.iter() {
                        let (local, name) = match spec {
                            ImportSpecifier::Default(l) => (l.name, Some(JsStr::from("default"))),
                            ImportSpecifier::Namespace(l) => (l.name, None),
                            ImportSpecifier::Named { imported, local } => {
                                (local.name, Some(self.atom_str(imported.name)))
                            }
                        };
                        let slot = self.module_slot(local).unwrap_or(u32::MAX);
                        import_map.push((local, r, name.clone()));
                        imports.push(ModuleImport {
                            request: r,
                            import_name: name,
                            slot,
                        });
                    }
                }
                StmtKind::Export(e) => match e {
                    ExportDecl::Named {
                        specifiers,
                        source,
                        attributes,
                    } => match source {
                        Some(src) => {
                            let r = self.request(
                                &mut requests,
                                *src,
                                attributes,
                                ImportPhase::Evaluation,
                            );
                            for sp in specifiers.iter() {
                                exports.push(ModuleExport::Indirect {
                                    name: self.atom_str(sp.exported.name),
                                    request: r,
                                    import_name: Some(self.atom_str(sp.local.name)),
                                });
                            }
                        }
                        None => {
                            for sp in specifiers.iter() {
                                let local = sp.local.name;
                                let name = self.atom_str(sp.exported.name);
                                if let Some((_, r, imp)) =
                                    import_map.iter().find(|(l, _, _)| *l == local)
                                {
                                    let eager =
                                        requests[*r as usize].phase == ImportPhase::Evaluation;
                                    match imp {
                                        Some(_) => exports.push(ModuleExport::Indirect {
                                            name,
                                            request: *r,
                                            import_name: imp.clone(),
                                        }),
                                        // Re-exporting a namespace import resolves to
                                        // the module's namespace (not ambiguous with
                                        // other re-exports of it).
                                        None if eager => exports.push(ModuleExport::Indirect {
                                            name,
                                            request: *r,
                                            import_name: None,
                                        }),
                                        // A deferred namespace is a local export.
                                        None => exports.push(ModuleExport::Local {
                                            name,
                                            slot: self.module_slot(local).unwrap_or(u32::MAX),
                                        }),
                                    }
                                } else {
                                    exports.push(ModuleExport::Local {
                                        name,
                                        slot: self.module_slot(local).unwrap_or(u32::MAX),
                                    });
                                }
                            }
                        }
                    },
                    ExportDecl::All {
                        exported,
                        source,
                        attributes,
                    } => {
                        let r = self.request(
                            &mut requests,
                            *source,
                            attributes,
                            ImportPhase::Evaluation,
                        );
                        match exported {
                            Some(n) => exports.push(ModuleExport::Indirect {
                                name: self.atom_str(n.name),
                                request: r,
                                import_name: None,
                            }),
                            None => exports.push(ModuleExport::Star { request: r }),
                        }
                    }
                    ExportDecl::Declaration(d) => {
                        let mut names = Vec::new();
                        match &ast[*d].kind {
                            StmtKind::Var(v) => {
                                for decl in v.declarations.iter() {
                                    crate::scope::bound_names(ast, decl.target, &mut names);
                                }
                            }
                            StmtKind::Function(f) => names.extend(ast[*f].name.map(|n| n.name)),
                            StmtKind::Class(c) => names.extend(ast[*c].name.map(|n| n.name)),
                            _ => {}
                        }
                        for n in names {
                            exports.push(ModuleExport::Local {
                                name: self.atom_str(n),
                                slot: self.module_slot(n).unwrap_or(u32::MAX),
                            });
                        }
                    }
                    ExportDecl::DefaultExpr(_) => exports.push(ModuleExport::Local {
                        name: JsStr::from("default"),
                        slot: self.module_slot(Atom::STAR_DEFAULT).unwrap_or(u32::MAX),
                    }),
                    ExportDecl::DefaultFunction(f) => {
                        let n = ast[*f].name.map_or(Atom::STAR_DEFAULT, |n| n.name);
                        exports.push(ModuleExport::Local {
                            name: JsStr::from("default"),
                            slot: self.module_slot(n).unwrap_or(u32::MAX),
                        });
                    }
                    ExportDecl::DefaultClass(c) => {
                        let n = ast[*c].name.map_or(Atom::STAR_DEFAULT, |n| n.name);
                        exports.push(ModuleExport::Local {
                            name: JsStr::from("default"),
                            slot: self.module_slot(n).unwrap_or(u32::MAX),
                        });
                    }
                },
                _ => {}
            }
        }
        // Hoisted functions.
        let mut funcs = Vec::new();
        crate::scope::top_level_functions(ast, body, &mut funcs);
        for f in funcs {
            if let Some(n) = ast[f].name {
                let code = self.compile_function(f, None)?;
                functions.push((self.module_slot(n.name).unwrap_or(u32::MAX), code));
            }
        }
        for &s in body {
            if let StmtKind::Export(ExportDecl::DefaultFunction(f)) = &ast[s].kind {
                let name = ast[*f].name.map(|n| n.name);
                let fname = match name {
                    Some(n) => self.atom_str(n),
                    None => JsStr::from("default"),
                };
                let code = self.compile_function(*f, Some(fname))?;
                let slot = self
                    .module_slot(name.unwrap_or(Atom::STAR_DEFAULT))
                    .unwrap_or(u32::MAX);
                if name.is_none() || !functions.iter().any(|(s, _)| *s == slot) {
                    functions.push((slot, code));
                }
            }
        }
        self.scoped_stmts(body)?;
        self.emit(Insn::LdaUndefined);
        self.emit(Insn::Return);
        let has_tla = self.fs.insns.iter().any(|i| matches!(i, Insn::Await));
        self.fs.is_async = has_tla;
        Ok(ModuleInfo {
            requests,
            imports,
            exports,
            functions,
            env: self.scope_info(0),
            has_tla,
        })
    }

    pub(super) fn export_stmt(&mut self, e: &ExportDecl) -> CResult<()> {
        match e {
            ExportDecl::Declaration(d) => self.stmt(*d),
            ExportDecl::DefaultExpr(x) => {
                self.named_expr(*x, Some(JsStr::from("default")))?;
                self.store_binding(BindName::Atom(Atom::STAR_DEFAULT), true)
            }
            ExportDecl::DefaultClass(c) => {
                let name = self.ast[*c].name.map(|n| n.name);
                self.class(*c, Some(FnName::Static(JsStr::from("default"))))?;
                self.store_binding(BindName::Atom(name.unwrap_or(Atom::STAR_DEFAULT)), true)
            }
            _ => Ok(()),
        }
    }
}

/// `Number::toString(n)` for radix 10
/// ([§6.1.6.1.20](https://tc39.es/ecma262/#sec-numeric-types-number-tostring)).
pub fn number_to_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".into();
    }
    if n == 0.0 {
        return "0".into();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if n < 0.0 {
        return format!("-{}", number_to_string(-n));
    }
    // Shortest round-trip digits and exponent.
    let s = format!("{n:e}");
    let (mant, exp) = s.split_once('e').unwrap_or((&s, "0"));
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let e: i32 = exp.parse().unwrap_or(0);
    let k = digits.len() as i32;
    let n_exp = e + 1;
    if k <= n_exp && n_exp <= 21 {
        let mut out = digits;
        out.extend(std::iter::repeat_n('0', (n_exp - k) as usize));
        out
    } else if 0 < n_exp && n_exp <= 21 {
        format!(
            "{}.{}",
            &digits[..n_exp as usize],
            &digits[n_exp as usize..]
        )
    } else if -6 < n_exp && n_exp <= 0 {
        format!("0.{}{}", "0".repeat((-n_exp) as usize), digits)
    } else {
        let sign = if n_exp - 1 < 0 { '-' } else { '+' };
        let ex = (n_exp - 1).abs();
        if k == 1 {
            format!("{digits}e{sign}{ex}")
        } else {
            format!("{}.{}e{sign}{ex}", &digits[..1], &digits[1..])
        }
    }
}

/// Converts BigInt literal digits (optionally `0x`/`0o`/`0b`-prefixed) to
/// a decimal string.
pub fn bigint_literal_to_decimal(lit: &str) -> String {
    let (radix, digits) = if let Some(d) = lit.strip_prefix("0x").or_else(|| lit.strip_prefix("0X"))
    {
        (16, d)
    } else if let Some(d) = lit.strip_prefix("0o").or_else(|| lit.strip_prefix("0O")) {
        (8, d)
    } else if let Some(d) = lit.strip_prefix("0b").or_else(|| lit.strip_prefix("0B")) {
        (2, d)
    } else {
        let t = lit.trim_start_matches('0');
        return if t.is_empty() { "0".into() } else { t.into() };
    };
    // Little-endian base-1e9 limbs.
    let mut limbs: Vec<u64> = vec![0];
    for c in digits.chars() {
        let Some(d) = c.to_digit(radix) else { continue };
        let mut carry = u64::from(d);
        for l in limbs.iter_mut() {
            let v = *l * u64::from(radix) + carry;
            *l = v % 1_000_000_000;
            carry = v / 1_000_000_000;
        }
        while carry > 0 {
            limbs.push(carry % 1_000_000_000);
            carry /= 1_000_000_000;
        }
    }
    let mut out = String::new();
    for (i, l) in limbs.iter().rev().enumerate() {
        if i == 0 {
            out.push_str(&l.to_string());
        } else {
            out.push_str(&format!("{l:09}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_to_strings() {
        assert_eq!(number_to_string(1.0), "1");
        assert_eq!(number_to_string(0.1), "0.1");
        assert_eq!(number_to_string(1e21), "1e+21");
        assert_eq!(number_to_string(1e20), "100000000000000000000");
        assert_eq!(number_to_string(1.5e-7), "1.5e-7");
        assert_eq!(number_to_string(0.000001), "0.000001");
        assert_eq!(number_to_string(-123.456), "-123.456");
        assert_eq!(number_to_string(5e-324), "5e-324");
        assert_eq!(number_to_string(f64::MAX), "1.7976931348623157e+308");
    }

    #[test]
    fn bigint_literals() {
        assert_eq!(bigint_literal_to_decimal("0x10"), "16");
        assert_eq!(bigint_literal_to_decimal("0b11"), "3");
        assert_eq!(bigint_literal_to_decimal("007"), "7");
        assert_eq!(
            bigint_literal_to_decimal("0xffffffffffffffffffff"),
            "1208925819614629174706175"
        );
    }
}
