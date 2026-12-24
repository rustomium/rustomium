//! Destructuring binding and assignment patterns
//! ([§8.6.2 BindingInitialization](https://tc39.es/ecma262/#sec-runtime-semantics-bindinginitialization),
//! [§13.15.5 Destructuring Assignment](https://tc39.es/ecma262/#sec-destructuring-assignment)).

use oxide_js_parser::ast::{PatId, PatKind, PropKey};

use super::{CResult, Compiler, Control};
use crate::code::{Insn, Reg, UnOp};
use crate::scope::BindName;
use crate::string::JsStr;

/// Where a destructured element's value comes from.
#[derive(Clone, Copy)]
enum Source {
    /// The next value of an iterator (with its done flag register).
    Iter { it: Reg, done: Reg },
    /// A named property of an object.
    Named { obj: Reg, name: u32 },
    /// A computed (already converted) key.
    Keyed { obj: Reg, key: Reg },
}

impl Compiler<'_> {
    /// Binding initialization of acc to a pattern (`init` = let/const/param
    /// semantics; otherwise PutValue semantics as for `var`).
    pub(super) fn bind_pattern(&mut self, p: PatId, init: bool) -> CResult<()> {
        self.pattern(p, init)
    }

    /// Destructuring assignment of acc to an assignment pattern.
    pub(super) fn assign_pattern(&mut self, p: PatId) -> CResult<()> {
        self.pattern(p, false)
    }

    fn pattern(&mut self, p: PatId, init: bool) -> CResult<()> {
        self.check_stack()?;
        let ast = self.ast;
        match &ast[p].kind {
            PatKind::Ident(a) => self.store_binding(BindName::Atom(*a), init),
            PatKind::Expr(e) => {
                let v = self.alloc_reg()?;
                self.emit(Insn::Star(v));
                let r = self.eval_ref(*e)?;
                self.emit(Insn::Ldar(v));
                self.ref_put(&r)?;
                self.fs.next_reg = v;
                Ok(())
            }
            PatKind::Assign { target, default } => {
                let skip = self.new_label();
                self.emit_jump(Insn::JumpIfNotUndefined(0), skip);
                let name = match &ast[*target].kind {
                    PatKind::Ident(a) => Some(self.atom_str(*a)),
                    _ => None,
                };
                self.named_expr(*default, name)?;
                self.bind(skip);
                self.pattern(*target, init)
            }
            PatKind::Array { elements, rest } => self.array_pattern(elements, *rest, init),
            PatKind::Object { properties, rest } => self.object_pattern(properties, *rest, init),
        }
    }

    fn load_source(&mut self, src: Source) -> CResult<()> {
        match src {
            Source::Iter { it, done } => {
                let undef = self.new_label();
                let have = self.new_label();
                self.emit(Insn::Ldar(done));
                self.emit_jump(Insn::JumpIfTrue(0), undef);
                self.emit(Insn::LdaTrue);
                self.emit(Insn::Star(done));
                self.emit_jump(Insn::IterStep { iter: it, done: 0 }, undef);
                let tmp = self.alloc_reg()?;
                self.emit(Insn::Star(tmp));
                self.emit(Insn::LdaFalse);
                self.emit(Insn::Star(done));
                self.emit(Insn::Ldar(tmp));
                self.fs.next_reg -= 1;
                self.jump(have);
                self.bind(undef);
                self.emit(Insn::LdaUndefined);
                self.bind(have);
            }
            Source::Named { obj, name } => {
                let ic = self.new_ic();
                self.emit(Insn::GetNamed { obj, name, ic });
            }
            Source::Keyed { obj, key } => {
                self.emit(Insn::Ldar(key));
                let ic = self.new_keyed_ic();
                self.emit(Insn::GetKeyed { obj, ic });
            }
        }
        Ok(())
    }

    /// Destructures one element: evaluates an expression target's reference
    /// first, then the value, then the default, then stores.
    fn element(&mut self, target: PatId, init: bool, src: Source) -> CResult<()> {
        let ast = self.ast;
        let mark = self.reg_mark();
        let (inner, default) = match &ast[target].kind {
            PatKind::Assign { target, default } => (*target, Some(*default)),
            _ => (target, None),
        };
        let r = match &ast[inner].kind {
            PatKind::Expr(e) => Some(self.eval_ref(*e)?),
            _ => None,
        };
        self.load_source(src)?;
        if let Some(d) = default {
            let skip = self.new_label();
            self.emit_jump(Insn::JumpIfNotUndefined(0), skip);
            let name = match &ast[inner].kind {
                PatKind::Ident(a) => Some(self.atom_str(*a)),
                _ => None,
            };
            self.named_expr(d, name)?;
            self.bind(skip);
        }
        match r {
            Some(r) => self.ref_put(&r)?,
            None => self.pattern(inner, init)?,
        }
        self.reg_reset(mark);
        Ok(())
    }

    fn array_pattern(
        &mut self,
        elements: &[Option<PatId>],
        rest: Option<PatId>,
        init: bool,
    ) -> CResult<()> {
        let it = self.alloc_regs(2)?;
        let done = self.alloc_reg()?;
        self.emit(Insn::GetIterator {
            dst: it,
            is_async: false,
            lazy: true,
        });
        self.emit(Insn::LdaFalse);
        self.emit(Insn::Star(done));
        let depth = self.fs.env_depth;
        self.fs.control.push(Control::IterClose {
            iter: it,
            done,
            is_async: false,
        });
        let start = self.pc();
        for el in elements {
            match el {
                None => {
                    self.load_source(Source::Iter { it, done })?;
                }
                Some(t) => self.element(*t, init, Source::Iter { it, done })?,
            }
        }
        if let Some(r) = rest {
            let mark = self.reg_mark();
            let target_ref = match &self.ast[r].kind {
                PatKind::Expr(e) => Some(self.eval_ref(*e)?),
                _ => None,
            };
            let arr = self.alloc_reg()?;
            self.emit(Insn::CreateArray);
            self.emit(Insn::Star(arr));
            let lp = self.new_label();
            let end = self.new_label();
            self.bind(lp);
            self.emit(Insn::Ldar(done));
            self.emit_jump(Insn::JumpIfTrue(0), end);
            self.emit(Insn::LdaTrue);
            self.emit(Insn::Star(done));
            self.emit_jump(Insn::IterStep { iter: it, done: 0 }, end);
            self.emit(Insn::ArrayPush(arr));
            self.emit(Insn::LdaFalse);
            self.emit(Insn::Star(done));
            self.jump(lp);
            self.bind(end);
            self.emit(Insn::Ldar(arr));
            match target_ref {
                Some(tr) => self.ref_put(&tr)?,
                None => self.pattern(r, init)?,
            }
            self.reg_reset(mark);
        }
        let end = self.pc();
        self.fs.control.pop();
        let after = self.new_label();
        let skip = self.new_label();
        self.emit(Insn::Ldar(done));
        self.emit_jump(Insn::JumpIfTrue(0), skip);
        self.emit(Insn::IterClose { iter: it });
        self.bind(skip);
        self.jump(after);
        let handler = self.new_label();
        self.add_handler(start, end, handler, depth);
        self.bind(handler);
        let exc = self.alloc_reg()?;
        let rethrow = self.new_label();
        self.emit(Insn::Star(exc));
        self.emit(Insn::Ldar(done));
        self.emit_jump(Insn::JumpIfTrue(0), rethrow);
        self.emit(Insn::IterCloseQuiet { iter: it });
        self.bind(rethrow);
        self.emit(Insn::Ldar(exc));
        self.emit(Insn::Throw);
        self.bind(after);
        Ok(())
    }

    fn object_pattern(
        &mut self,
        properties: &[oxide_js_parser::ast::PatProp],
        rest: Option<PatId>,
        init: bool,
    ) -> CResult<()> {
        self.emit(Insn::RequireObjectCoercible);
        let src = self.alloc_reg()?;
        self.emit(Insn::Star(src));
        let keys = if rest.is_some() {
            self.alloc_regs(properties.len() as u32)?
        } else {
            0
        };
        for (i, prop) in properties.iter().enumerate() {
            let source = match &prop.key {
                PropKey::Computed(e) => {
                    self.expr(*e)?;
                    self.emit(Insn::Unary(UnOp::ToPropertyKey));
                    let k = if rest.is_some() {
                        keys + i as u32
                    } else {
                        self.alloc_reg()?
                    };
                    self.emit(Insn::Star(k));
                    Source::Keyed { obj: src, key: k }
                }
                key => {
                    let s = self.static_key(key).unwrap_or_else(JsStr::empty);
                    if rest.is_some() {
                        self.load_str(s.clone());
                        self.emit(Insn::Star(keys + i as u32));
                    }
                    let name = self.str_const(s);
                    Source::Named { obj: src, name }
                }
            };
            self.element(prop.value, init, source)?;
        }
        if let Some(r) = rest {
            let target_ref = match &self.ast[r].kind {
                PatKind::Expr(e) => Some(self.eval_ref(*e)?),
                _ => None,
            };
            let obj = self.alloc_reg()?;
            let site = self.new_alloc_site();
            self.emit(Insn::CreateObject {
                site,
                props: crate::code::ALLOC_UNKNOWN,
            });
            self.emit(Insn::Star(obj));
            self.emit(Insn::Ldar(src));
            self.emit(Insn::CopyDataProperties {
                target: obj,
                excluded: keys,
                count: properties.len() as u32,
            });
            self.emit(Insn::Ldar(obj));
            match target_ref {
                Some(tr) => self.ref_put(&tr)?,
                None => self.pattern(r, init)?,
            }
        }
        Ok(())
    }
}
