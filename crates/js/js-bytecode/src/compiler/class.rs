//! Classes ([§15.7.14 ClassDefinitionEvaluation](https://tc39.es/ecma262/#sec-runtime-semantics-classdefinitionevaluation)).

use std::rc::Rc;

use oxide_js_parser::ast::{ClassElement, ClassId, MethodKind as AstMethodKind, PropKey};

use super::expr::FnName;
use super::{CResult, Compiler, FuncState, err};
use crate::code::{CodeBlock, CodeKind, Constant, Insn, MethodKind, NO_REG};
use crate::scope::{BindName, ScopeKey};
use crate::string::JsStr;

impl Compiler<'_> {
    /// Evaluates a class definition; acc = the constructor.
    pub(super) fn class(&mut self, cid: ClassId, name: Option<FnName>) -> CResult<()> {
        let ast = self.ast;
        let c = &ast[cid];
        let outer = self.fs.scope;
        let mark = self.reg_mark();
        let cs = self
            .res
            .scope(ScopeKey::Class(cid))
            .ok_or_else(|| err("class without scope"))?;
        self.enter_scope(cs)?;
        // Private names.
        let privates: Vec<BindName> = self.res.scopes[cs as usize]
            .bindings
            .iter()
            .filter(|b| matches!(b.name, BindName::Private(_)))
            .map(|b| b.name)
            .collect();
        for p in privates {
            let desc = self.bind_name_str(p);
            let k = self.str_const(desc);
            self.emit(Insn::CreatePrivateName(k));
            self.store_binding(p, true)?;
        }
        let heritage = match c.super_class {
            Some(h) => {
                self.expr(h)?;
                let r = self.alloc_reg()?;
                self.emit(Insn::Star(r));
                r
            }
            None => NO_REG,
        };
        let name_reg = match (&name, c.name) {
            (_, Some(n)) => {
                let s = self.atom_str(n.name);
                self.load_str(s);
                let r = self.alloc_reg()?;
                self.emit(Insn::Star(r));
                r
            }
            (Some(FnName::Static(s)), None) => {
                self.load_str(s.clone());
                let r = self.alloc_reg()?;
                self.emit(Insn::Star(r));
                r
            }
            (Some(FnName::Reg(r)), None) => *r,
            _ => {
                self.load_str(JsStr::empty());
                let r = self.alloc_reg()?;
                self.emit(Insn::Star(r));
                r
            }
        };
        let span = (c.span.start, c.span.end);
        let ctor = c.body.iter().find_map(|el| match el {
            ClassElement::Method {
                kind: AstMethodKind::Constructor,
                value,
                ..
            } => Some(*value),
            _ => None,
        });
        let ctor_code = match ctor {
            Some(f) => self.compile_function_span(f, Some(JsStr::empty()), Some(span))?,
            None => self.default_constructor(c.super_class.is_some(), span),
        };
        let ctor_const = self.add_const(Constant::Function(ctor_code));
        let proto = self.alloc_reg()?;
        let f = self.alloc_reg()?;
        self.emit(Insn::CreateClass {
            ctor: ctor_const,
            heritage,
            name: name_reg,
            proto_dst: proto,
        });
        self.emit(Insn::Star(f));

        let mut has_instance_fields = false;
        let mut has_static_init = false;
        for (i, el) in c.body.iter().enumerate() {
            let m = self.reg_mark();
            match el {
                ClassElement::Method {
                    key,
                    is_static,
                    kind,
                    value,
                    ..
                } => {
                    if *kind == AstMethodKind::Constructor {
                        continue;
                    }
                    let target = if *is_static { f } else { proto };
                    if let PropKey::Private(a) = key {
                        self.load_binding(BindName::Private(*a));
                        let k = self.alloc_reg()?;
                        self.emit(Insn::Star(k));
                        self.method_closure(*value, *is_static)?;
                        let kind = match kind {
                            AstMethodKind::Get => 1,
                            AstMethodKind::Set => 2,
                            _ => 0,
                        };
                        self.emit(Insn::DefinePrivateMethod {
                            class: f,
                            name: k,
                            kind,
                            is_static: *is_static,
                        });
                    } else {
                        let k = self.key_reg(key)?;
                        self.method_closure(*value, *is_static)?;
                        let kind = match kind {
                            AstMethodKind::Get => MethodKind::Getter,
                            AstMethodKind::Set => MethodKind::Setter,
                            _ => MethodKind::Method,
                        };
                        self.emit(Insn::DefineMethod {
                            obj: target,
                            key: k,
                            kind,
                            enumerable: false,
                        });
                    }
                }
                ClassElement::Field { key, is_static, .. } => {
                    if *is_static {
                        has_static_init = true;
                    } else {
                        has_instance_fields = true;
                    }
                    if let PropKey::Computed(_) = key {
                        let k = self.computed_key(key)?;
                        let h = self
                            .res
                            .hidden_keys
                            .get(&(cid, i as u32))
                            .copied()
                            .ok_or_else(|| err("missing hidden key"))?;
                        self.emit(Insn::Ldar(k));
                        self.store_binding(BindName::Hidden(h), true)?;
                    }
                }
                ClassElement::StaticBlock { .. } => has_static_init = true,
            }
            self.reg_reset(m);
        }
        // Before the class can be reached (field initializers, the class
        // binding, static elements).
        self.emit(Insn::FinishClass { class: f, proto });
        if has_instance_fields {
            let code = self.compile_class_init(cid, false)?;
            let k = self.add_const(Constant::Function(code));
            self.emit(Insn::CreateClosure(k));
            self.emit(Insn::SetClassFields { class: f });
        }
        if let Some(n) = c.name {
            self.emit(Insn::Ldar(f));
            self.store_binding(BindName::Atom(n.name), true)?;
        }
        if has_static_init {
            let code = self.compile_class_init(cid, true)?;
            let k = self.add_const(Constant::Function(code));
            self.emit(Insn::CreateClosure(k));
            self.emit(Insn::RunStaticInit { class: f });
        }
        self.emit(Insn::Ldar(f));
        self.leave_scope(cs, outer);
        self.reg_reset(mark);
        Ok(())
    }

    /// Creates a method closure; static methods' source text starts after
    /// the `static` keyword ([§15.4.4 SourceText of MethodDefinition]).
    fn method_closure(&mut self, f: oxide_js_parser::ast::FuncId, is_static: bool) -> CResult<()> {
        let fs = self.ast[f].span;
        let mut start = fs.start as usize;
        if is_static {
            let src = self.source.clone();
            let b = src.as_bytes();
            if src.get(start..).is_some_and(|t| t.starts_with("static")) {
                start += 6;
                loop {
                    while start < b.len() && (b[start] as char).is_ascii_whitespace() {
                        start += 1;
                    }
                    if src.get(start..).is_some_and(|t| t.starts_with("/*")) {
                        match src[start + 2..].find("*/") {
                            Some(e) => start += e + 4,
                            None => break,
                        }
                    } else if src.get(start..).is_some_and(|t| t.starts_with("//")) {
                        match src[start..].find(['\n', '\r']) {
                            Some(e) => start += e + 1,
                            None => break,
                        }
                    } else {
                        break;
                    }
                }
            }
        }
        let code = self.compile_function_span(f, None, Some((start as u32, fs.end)))?;
        let c = self.add_const(Constant::Function(code));
        self.emit(Insn::CreateClosure(c));
        Ok(())
    }

    fn default_constructor(&mut self, derived: bool, span: (u32, u32)) -> Rc<CodeBlock> {
        let kind = if derived {
            CodeKind::DerivedConstructor
        } else {
            CodeKind::ClassConstructor
        };
        let scope = self.fs.scope;
        let saved = std::mem::replace(&mut self.fs, FuncState::new(kind, true, scope));
        // Registers: 0 = function, 1 = super constructor, 2 = new.target, 3 = result.
        self.fs.max_reg = 4;
        self.emit(Insn::LdaFunc);
        self.emit(Insn::Star(0));
        if derived {
            self.emit(Insn::GetSuperConstructor { func: 0 });
            self.emit(Insn::Star(1));
            self.emit(Insn::LdaNewTarget);
            self.emit(Insn::Star(2));
            self.emit(Insn::SuperCallForward {
                ctor: 1,
                new_target: 2,
            });
            self.emit(Insn::Star(3));
            self.emit(Insn::InitFields { func: 0 });
            self.emit(Insn::Ldar(3));
            self.emit(Insn::Return);
        } else {
            self.emit(Insn::LdaThisArg);
            self.emit(Insn::InitFields { func: 0 });
            self.emit(Insn::LdaUndefined);
            self.emit(Insn::Return);
        }
        let code = self.finish_function(JsStr::empty(), 0, span, true);
        self.fs = saved;
        code
    }

    /// Compiles the synthetic function that defines the instance fields
    /// (`is_static` = false) or runs static fields and blocks.
    fn compile_class_init(&mut self, cid: ClassId, is_static: bool) -> CResult<Rc<CodeBlock>> {
        let ast = self.ast;
        let c = &ast[cid];
        let Some(fs_scope) = self.res.scope(ScopeKey::FieldInit(cid, is_static)) else {
            // Fields without initializers still need a scope-less function.
            return self.compile_class_init_in(cid, is_static, None);
        };
        let _ = c;
        self.compile_class_init_in(cid, is_static, Some(fs_scope))
    }

    fn compile_class_init_in(
        &mut self,
        cid: ClassId,
        is_static: bool,
        scope: Option<u32>,
    ) -> CResult<Rc<CodeBlock>> {
        let ast = self.ast;
        let c = &ast[cid];
        let outer = self.fs.scope;
        let saved = std::mem::replace(
            &mut self.fs,
            FuncState::new(CodeKind::ClassInit, true, scope.unwrap_or(outer)),
        );
        let result = (|| -> CResult<()> {
            if let Some(s) = scope {
                self.enter_scope(s)?;
                let sc = self.res.scopes[s as usize].clone();
                if sc.find(BindName::This).is_some() {
                    self.emit(Insn::LdaThisArg);
                    self.store_binding(BindName::This, true)?;
                }
                if sc.find(BindName::Func).is_some() {
                    self.emit(Insn::LdaFunc);
                    self.store_binding(BindName::Func, true)?;
                }
                if sc.find(BindName::NewTarget).is_some() {
                    self.emit(Insn::LdaUndefined);
                    self.store_binding(BindName::NewTarget, true)?;
                }
            }
            let this = self.alloc_reg()?;
            self.emit(Insn::LdaThisArg);
            self.emit(Insn::Star(this));
            for (i, el) in c.body.iter().enumerate() {
                let mark = self.reg_mark();
                match el {
                    ClassElement::Field {
                        key,
                        is_static: st,
                        value,
                        ..
                    } if *st == is_static => {
                        let k = self.alloc_reg()?;
                        let name = match key {
                            PropKey::Private(a) => {
                                self.load_binding(BindName::Private(*a));
                                Some(self.bind_name_str(BindName::Private(*a)))
                            }
                            PropKey::Computed(_) => {
                                let h = self
                                    .res
                                    .hidden_keys
                                    .get(&(cid, i as u32))
                                    .copied()
                                    .ok_or_else(|| err("missing hidden key"))?;
                                self.load_binding(BindName::Hidden(h));
                                None
                            }
                            other => {
                                let s = self.static_key(other).unwrap_or_else(JsStr::empty);
                                self.load_str(s.clone());
                                Some(s)
                            }
                        };
                        self.emit(Insn::Star(k));
                        match value {
                            Some(v) => match name {
                                Some(n) => self.named_expr(*v, Some(n))?,
                                None => self.named_expr_dyn(*v, k)?,
                            },
                            None => self.emit(Insn::LdaUndefined),
                        }
                        self.emit(Insn::DefineField { obj: this, key: k });
                    }
                    ClassElement::StaticBlock { body, .. } if is_static => {
                        let saved_scope = self.fs.scope;
                        if let Some(bs) = self.res.scope(ScopeKey::StaticBlock(cid, i as u32)) {
                            self.enter_scope(bs)?;
                            let mut funcs = Vec::new();
                            crate::scope::top_level_functions(ast, body, &mut funcs);
                            for f in funcs {
                                if let Some(n) = ast[f].name {
                                    self.closure(f, None)?;
                                    self.store_binding(BindName::Atom(n.name), true)?;
                                }
                            }
                            self.scoped_stmts(body)?;
                            self.leave_scope(bs, saved_scope);
                        } else {
                            self.scoped_stmts(body)?;
                        }
                    }
                    _ => {}
                }
                self.reg_reset(mark);
            }
            self.emit(Insn::LdaUndefined);
            self.emit(Insn::Return);
            Ok(())
        })();
        let code = result
            .map(|()| self.finish_function(JsStr::empty(), 0, (c.span.start, c.span.end), false));
        self.fs = saved;
        code
    }
}
