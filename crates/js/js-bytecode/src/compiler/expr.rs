//! Expressions ([§13](https://tc39.es/ecma262/#sec-ecmascript-language-expressions)).

use oxide_js_parser::ast::{
    Argument, ArrayElement, AssignOp, BinaryOp, ExprId, ExprKind, LogicalOp, MemberProp,
    ObjectMember, PatKind, PropKey, PropKind, Template, UnaryOp, UpdateOp,
};
use oxide_js_parser::atom::Atom;

use super::{CResult, Compiler, Loc, err};
use crate::code::{BinOp, Constant, ErrorKind, Insn, MethodKind, NO_REG, Reg, UnOp};
use crate::scope::BindName;
use crate::string::JsStr;

/// How a class or anonymous function gets its name.
#[derive(Clone, Debug)]
pub(super) enum FnName {
    Static(JsStr),
    /// The property key value in a register (computed names).
    Reg(Reg),
}

pub(super) fn bin_op(op: BinaryOp) -> BinOp {
    match op {
        BinaryOp::Eq => BinOp::Eq,
        BinaryOp::NotEq => BinOp::NotEq,
        BinaryOp::StrictEq => BinOp::StrictEq,
        BinaryOp::StrictNotEq => BinOp::StrictNotEq,
        BinaryOp::Lt => BinOp::Lt,
        BinaryOp::LtEq => BinOp::LtEq,
        BinaryOp::Gt => BinOp::Gt,
        BinaryOp::GtEq => BinOp::GtEq,
        BinaryOp::Shl => BinOp::Shl,
        BinaryOp::Shr => BinOp::Shr,
        BinaryOp::UShr => BinOp::UShr,
        BinaryOp::Add => BinOp::Add,
        BinaryOp::Sub => BinOp::Sub,
        BinaryOp::Mul => BinOp::Mul,
        BinaryOp::Div => BinOp::Div,
        BinaryOp::Rem => BinOp::Rem,
        BinaryOp::Exp => BinOp::Exp,
        BinaryOp::BitOr => BinOp::BitOr,
        BinaryOp::BitXor => BinOp::BitXor,
        BinaryOp::BitAnd => BinOp::BitAnd,
        BinaryOp::In => BinOp::In,
        BinaryOp::Instanceof => BinOp::InstanceOf,
    }
}

fn assign_bin_op(op: AssignOp) -> Option<BinOp> {
    Some(match op {
        AssignOp::Add => BinOp::Add,
        AssignOp::Sub => BinOp::Sub,
        AssignOp::Mul => BinOp::Mul,
        AssignOp::Div => BinOp::Div,
        AssignOp::Rem => BinOp::Rem,
        AssignOp::Exp => BinOp::Exp,
        AssignOp::Shl => BinOp::Shl,
        AssignOp::Shr => BinOp::Shr,
        AssignOp::UShr => BinOp::UShr,
        AssignOp::BitOr => BinOp::BitOr,
        AssignOp::BitXor => BinOp::BitXor,
        AssignOp::BitAnd => BinOp::BitAnd,
        _ => return None,
    })
}

/// Canonical numeric string of a number key (Number::toString).
pub(super) fn number_key(n: f64) -> String {
    crate::compiler::module::number_to_string(n)
}

/// A property reference evaluated into registers.
pub(super) enum Ref {
    Binding(BindName),
    /// A dynamically resolved name with its pre-resolved base register.
    DynName {
        name: u32,
        base: Reg,
    },
    Named {
        obj: Reg,
        name: u32,
    },
    Keyed {
        obj: Reg,
        key: Reg,
    },
    Private {
        obj: Reg,
        name: Reg,
    },
    Super {
        home: Reg,
        this: Reg,
        key: Reg,
    },
}

impl Compiler<'_> {
    pub(super) fn unparen(&self, mut e: ExprId) -> ExprId {
        while let ExprKind::Paren(inner) = &self.ast[e].kind {
            e = *inner;
        }
        e
    }

    /// Compiles `e`, naming it `name` if it is an anonymous function
    /// definition (NamedEvaluation).
    pub(super) fn named_expr(&mut self, e: ExprId, name: Option<JsStr>) -> CResult<()> {
        let inner = self.unparen(e);
        if let Some(name) = name {
            match &self.ast[inner].kind {
                ExprKind::Function(f) if self.ast[*f].name.is_none() => {
                    return self.closure(*f, Some(name));
                }
                ExprKind::Arrow(f) => return self.closure(*f, Some(name)),
                ExprKind::Class(c) if self.ast[*c].name.is_none() => {
                    return self.class(*c, Some(FnName::Static(name)));
                }
                _ => {}
            }
        }
        self.expr(e)
    }

    /// Like [`Compiler::named_expr`] with a runtime property key.
    pub(super) fn named_expr_dyn(&mut self, e: ExprId, key: Reg) -> CResult<()> {
        let inner = self.unparen(e);
        match &self.ast[inner].kind {
            ExprKind::Function(f) if self.ast[*f].name.is_none() => {
                self.closure(*f, None)?;
                self.emit(Insn::SetFunctionName { key, prefix: 0 });
                Ok(())
            }
            ExprKind::Arrow(f) => {
                self.closure(*f, None)?;
                self.emit(Insn::SetFunctionName { key, prefix: 0 });
                Ok(())
            }
            ExprKind::Class(c) if self.ast[*c].name.is_none() => {
                self.class(*c, Some(FnName::Reg(key)))
            }
            _ => self.expr(e),
        }
    }

    pub(super) fn closure(
        &mut self,
        f: oxide_js_parser::ast::FuncId,
        name: Option<JsStr>,
    ) -> CResult<()> {
        let code = self.compile_function(f, name)?;
        let c = self.add_const(Constant::Function(code));
        self.emit(Insn::CreateClosure(c));
        Ok(())
    }

    pub(super) fn expr(&mut self, e: ExprId) -> CResult<()> {
        let ast = self.ast;
        let x = &ast[e];
        if matches!(
            x.kind,
            ExprKind::Call { .. }
                | ExprKind::New { .. }
                | ExprKind::Member { .. }
                | ExprKind::SuperCall(_)
                | ExprKind::SuperMember(_)
                | ExprKind::TaggedTemplate { .. }
        ) {
            let prev = self.set_pos(x.span.start);
            let r = self.expr_inner(e);
            self.set_pos(prev);
            r
        } else {
            self.expr_inner(e)
        }
    }

    fn expr_inner(&mut self, e: ExprId) -> CResult<()> {
        self.check_stack()?;
        let ast = self.ast;
        let mark = self.reg_mark();
        match &ast[e].kind {
            ExprKind::Ident(a) => self.load_binding(BindName::Atom(*a)),
            ExprKind::This => self.load_binding(BindName::This),
            ExprKind::Null => self.emit(Insn::LdaNull),
            ExprKind::Bool(b) => self.emit(if *b { Insn::LdaTrue } else { Insn::LdaFalse }),
            ExprKind::Number(n) => self.load_number(*n),
            ExprKind::BigInt(digits) => {
                let s = self.atoms.to_string_lossy(*digits);
                let c = self.add_const(Constant::BigInt(s.into_boxed_str()));
                self.emit(Insn::LdaConst(c));
            }
            ExprKind::String(s) => {
                let s = self.atom_str(*s);
                self.load_str(s);
            }
            ExprKind::RegExp { pattern, flags } => {
                let c = self.add_const(Constant::RegExp {
                    pattern: self.atom_str(*pattern),
                    flags: self.atom_str(*flags),
                });
                self.emit(Insn::CreateRegExp(c));
            }
            ExprKind::Template(t) => self.template(t)?,
            ExprKind::TaggedTemplate { tag, quasi } => self.tagged_template(*tag, quasi)?,
            ExprKind::Array(els) => {
                let arr = self.alloc_reg()?;
                self.emit(Insn::CreateArray);
                self.emit(Insn::Star(arr));
                for el in els.iter() {
                    match el {
                        ArrayElement::Hole => self.emit(Insn::ArrayHole(arr)),
                        ArrayElement::Expr(x) => {
                            self.expr(*x)?;
                            self.emit(Insn::ArrayPush(arr));
                        }
                        ArrayElement::Spread(x) => {
                            self.expr(*x)?;
                            self.emit(Insn::ArraySpread(arr));
                        }
                    }
                }
                self.emit(Insn::Ldar(arr));
            }
            ExprKind::Object(members) => self.object_literal(members)?,
            ExprKind::Function(f) => self.closure(*f, None)?,
            ExprKind::Arrow(f) => self.closure(*f, None)?,
            ExprKind::Class(c) => self.class(*c, None)?,
            ExprKind::Unary { op, argument } => self.unary(*op, *argument)?,
            ExprKind::Update {
                op,
                prefix,
                argument,
            } => self.update(*op, *prefix, *argument)?,
            ExprKind::Binary { op, left, right } => {
                // Register / register and register / integer literal
                // operands need no accumulator traffic.
                if let Some(l) = self.pure_reg(*left) {
                    let r = self.unparen(*right);
                    if let ExprKind::Number(n) = ast[r].kind
                        && n.fract() == 0.0
                        && n.abs() <= f64::from(i32::MAX)
                        && !(n == 0.0 && n.is_sign_negative())
                    {
                        self.emit(Insn::BinaryInt {
                            op: bin_op(*op),
                            lhs: l,
                            imm: n as i32,
                        });
                        return Ok(());
                    }
                    if let Some(rr) = self.pure_reg(*right) {
                        self.emit(Insn::BinaryReg {
                            op: bin_op(*op),
                            lhs: l,
                            rhs: rr,
                        });
                        return Ok(());
                    }
                }
                // Any left operand and an integer literal on the right
                // (`(a * b) | 0`, `x >> 2` in asm.js-style code): the
                // literal is an immediate, no accumulator load.
                let r = self.unparen(*right);
                if let ExprKind::Number(n) = ast[r].kind
                    && n.fract() == 0.0
                    && n.abs() <= f64::from(i32::MAX)
                    && !(n == 0.0 && n.is_sign_negative())
                {
                    self.expr(*left)?;
                    let l = self.alloc_reg()?;
                    self.emit(Insn::Star(l));
                    self.emit(Insn::BinaryInt {
                        op: bin_op(*op),
                        lhs: l,
                        imm: n as i32,
                    });
                    return Ok(());
                }
                // A local register on the left that the right side cannot
                // change is used in place (no copy to a temporary).
                let l = match self.pure_reg(*left) {
                    Some(r) if self.no_writes(*right) => r,
                    _ => {
                        self.expr(*left)?;
                        let l = self.alloc_reg()?;
                        self.emit(Insn::Star(l));
                        l
                    }
                };
                self.expr(*right)?;
                self.emit(Insn::Binary {
                    op: bin_op(*op),
                    lhs: l,
                });
            }
            ExprKind::Logical { op, left, right } => {
                let end = self.new_label();
                self.expr(*left)?;
                match op {
                    LogicalOp::And => self.emit_jump(Insn::JumpIfFalse(0), end),
                    LogicalOp::Or => self.emit_jump(Insn::JumpIfTrue(0), end),
                    LogicalOp::Coalesce => self.emit_jump(Insn::JumpIfNotNullish(0), end),
                }
                self.expr(*right)?;
                self.bind(end);
            }
            ExprKind::PrivateIn { name, right } => {
                self.load_binding(BindName::Private(name.name));
                let n = self.alloc_reg()?;
                self.emit(Insn::Star(n));
                self.expr(*right)?;
                self.emit(Insn::PrivateIn { name: n });
            }
            ExprKind::Assign { op, target, value } => self.assign(*op, *target, *value)?,
            ExprKind::Conditional {
                test,
                consequent,
                alternate,
            } => {
                let else_l = self.new_label();
                let end = self.new_label();
                self.expr(*test)?;
                self.emit_jump(Insn::JumpIfFalse(0), else_l);
                self.expr(*consequent)?;
                self.jump(end);
                self.bind(else_l);
                self.expr(*alternate)?;
                self.bind(end);
            }
            ExprKind::Call {
                callee,
                arguments,
                optional,
            } => self.call(*callee, arguments, *optional)?,
            ExprKind::New { callee, arguments } => {
                self.expr(*callee)?;
                let c = self.alloc_reg()?;
                self.emit(Insn::Star(c));
                match self.arguments(arguments)? {
                    Args::Regs(args, argc) => self.emit(Insn::New {
                        callee: c,
                        args,
                        argc,
                    }),
                    Args::Array(args) => self.emit(Insn::NewSpread { callee: c, args }),
                }
            }
            ExprKind::Member {
                property: MemberProp::Name(_) | MemberProp::Computed(_),
                ..
            } if crate::scope::arguments_member(ast, e).is_some()
                && self.elided_arguments().is_some() =>
            {
                let mapped = self.elided_arguments() == Some(true);
                match property_of(&ast[e].kind) {
                    Some(MemberProp::Computed(k)) => {
                        self.expr(*k)?;
                        self.emit(Insn::GetArgKeyed { mapped });
                    }
                    _ => self.emit(Insn::LdaArgc),
                }
            }
            ExprKind::Member {
                object,
                property,
                optional,
            } => {
                let key_ok = match property {
                    MemberProp::Computed(k) => self.no_writes(*k),
                    _ => true,
                };
                match self.pure_reg(*object) {
                    Some(o) if key_ok && !*optional => self.get_prop(o, property)?,
                    _ => {
                        self.expr(*object)?;
                        if *optional {
                            self.opt_jump()?;
                        }
                        let o = self.alloc_reg()?;
                        self.emit(Insn::Star(o));
                        self.get_prop(o, property)?;
                    }
                }
            }
            ExprKind::OptionalChain(x) => {
                let nullish = self.new_label();
                let end = self.new_label();
                self.fs.opt_nullish.push(nullish);
                self.expr(*x)?;
                self.fs.opt_nullish.pop();
                self.jump(end);
                self.bind(nullish);
                self.emit(Insn::LdaUndefined);
                self.bind(end);
            }
            ExprKind::SuperMember(p) => {
                let (home, this) = self.super_base()?;
                self.prop_key_value(p)?;
                self.emit(Insn::GetSuper {
                    home_fn: home,
                    this,
                });
            }
            ExprKind::SuperCall(args) => self.super_call(args)?,
            ExprKind::NewTarget => self.load_binding(BindName::NewTarget),
            ExprKind::ImportMeta => self.emit(Insn::ImportMeta),
            ExprKind::ImportCall {
                source,
                options,
                phase,
            } => {
                let s = self.alloc_reg()?;
                self.expr(*source)?;
                self.emit(Insn::Star(s));
                let o = self.alloc_reg()?;
                match options {
                    Some(opt) => self.expr(*opt)?,
                    None => self.emit(Insn::LdaUndefined),
                }
                self.emit(Insn::Star(o));
                self.emit(Insn::Ldar(s));
                let phase = match phase {
                    oxide_js_parser::ast::ImportPhase::Evaluation => 0,
                    oxide_js_parser::ast::ImportPhase::Source => 1,
                    oxide_js_parser::ast::ImportPhase::Defer => 2,
                };
                self.emit(Insn::DynamicImport { options: o, phase });
            }
            ExprKind::Sequence(xs) => {
                for &x in xs.iter() {
                    self.expr(x)?;
                }
            }
            ExprKind::Paren(x) => self.expr(*x)?,
            ExprKind::Yield { argument, delegate } => {
                match argument {
                    Some(a) => self.expr(*a)?,
                    None => self.emit(Insn::LdaUndefined),
                }
                if *delegate {
                    self.yield_star()?;
                } else {
                    self.yield_value()?;
                }
            }
            ExprKind::Await(x) => {
                self.expr(*x)?;
                self.emit(Insn::Await);
            }
        }
        self.reg_reset(mark);
        Ok(())
    }

    fn opt_jump(&mut self) -> CResult<()> {
        let l = *self
            .fs
            .opt_nullish
            .last()
            .ok_or_else(|| err("optional link outside an optional chain"))?;
        self.emit_jump(Insn::JumpIfNullish(0), l);
        Ok(())
    }

    /// acc = obj[property] for the object in register `o`.
    fn get_prop(&mut self, o: Reg, property: &MemberProp) -> CResult<()> {
        match property {
            MemberProp::Name(id) => {
                let name = self.atom_const(id.name);
                let ic = self.new_ic();
                self.emit(Insn::GetNamed { obj: o, name, ic });
            }
            MemberProp::Computed(k) => {
                self.expr(*k)?;
                let ic = self.new_keyed_ic();
                self.emit(Insn::GetKeyed { obj: o, ic });
            }
            MemberProp::Private(n) => {
                self.load_binding(BindName::Private(n.name));
                self.emit(Insn::GetPrivate { obj: o });
            }
        }
        Ok(())
    }

    /// acc = the key of a super property (string constant or computed value).
    fn prop_key_value(&mut self, p: &MemberProp) -> CResult<()> {
        match p {
            MemberProp::Name(id) => {
                let s = self.atom_str(id.name);
                self.load_str(s);
            }
            // ToPropertyKey happens after GetSuperBase, inside GetSuper/SetSuper.
            MemberProp::Computed(k) => self.expr(*k)?,
            MemberProp::Private(_) => return Err(err("private name after super")),
        }
        Ok(())
    }

    /// Loads `%fn` and `this` into registers for a super reference.
    fn super_base(&mut self) -> CResult<(Reg, Reg)> {
        let home = self.alloc_reg()?;
        let this = self.alloc_reg()?;
        self.load_binding(BindName::This);
        self.emit(Insn::Star(this));
        self.load_binding(BindName::Func);
        self.emit(Insn::Star(home));
        Ok((home, this))
    }

    fn template(&mut self, t: &Template) -> CResult<()> {
        let first = t.quasis[0]
            .cooked
            .map_or(JsStr::empty(), |a| self.atom_str(a));
        self.load_str(first);
        if t.expressions.is_empty() {
            return Ok(());
        }
        let acc = self.alloc_reg()?;
        self.emit(Insn::Star(acc));
        for (i, &x) in t.expressions.iter().enumerate() {
            self.expr(x)?;
            self.emit(Insn::Unary(UnOp::ToString));
            self.emit(Insn::Binary {
                op: BinOp::Add,
                lhs: acc,
            });
            self.emit(Insn::Star(acc));
            let q = t.quasis[i + 1]
                .cooked
                .map_or(JsStr::empty(), |a| self.atom_str(a));
            if !q.is_empty() {
                self.load_str(q);
                self.emit(Insn::Binary {
                    op: BinOp::Add,
                    lhs: acc,
                });
                self.emit(Insn::Star(acc));
            }
        }
        self.emit(Insn::Ldar(acc));
        Ok(())
    }

    fn tagged_template(&mut self, tag: ExprId, quasi: &Template) -> CResult<()> {
        let callee = self.alloc_reg()?;
        let this = self.alloc_reg()?;
        self.callee_and_this(tag, callee, this)?;
        let site = super::NEXT_SITE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let raw = quasi.quasis.iter().map(|q| self.atom_str(q.raw)).collect();
        let cooked = quasi
            .quasis
            .iter()
            .map(|q| q.cooked.map(|a| self.atom_str(a)))
            .collect();
        let c = self.add_const(Constant::Template { site, raw, cooked });
        let argc = quasi.expressions.len() as u32 + 1;
        let args = self.alloc_regs(argc)?;
        self.emit(Insn::GetTemplateObject(c));
        self.emit(Insn::Star(args));
        for (i, &x) in quasi.expressions.iter().enumerate() {
            self.expr(x)?;
            self.emit(Insn::Star(args + 1 + i as u32));
        }
        self.emit(Insn::Call {
            callee,
            this,
            args,
            argc,
        });
        Ok(())
    }

    /// Evaluates a callee expression into `callee`, and its `this` value
    /// into `this`.
    fn callee_and_this(&mut self, callee_e: ExprId, callee: Reg, this: Reg) -> CResult<()> {
        let ast = self.ast;
        let c = self.unparen(callee_e);
        match &ast[c].kind {
            ExprKind::Member {
                object,
                property,
                optional,
            } => {
                self.expr(*object)?;
                if *optional {
                    self.opt_jump()?;
                }
                self.emit(Insn::Star(this));
                self.get_prop(this, property)?;
                self.emit(Insn::Star(callee));
            }
            ExprKind::SuperMember(p) => {
                let (home, th) = self.super_base()?;
                self.prop_key_value(p)?;
                self.emit(Insn::GetSuper {
                    home_fn: home,
                    this: th,
                });
                self.emit(Insn::Star(callee));
                self.emit(Insn::Mov { src: th, dst: this });
            }
            ExprKind::Ident(a) if matches!(self.lookup(BindName::Atom(*a)), Loc::Dynamic) => {
                let name = self.atom_const(*a);
                self.emit(Insn::LdaNameThis { name, this });
                self.emit(Insn::Star(callee));
            }
            _ => {
                self.expr(callee_e)?;
                self.emit(Insn::Star(callee));
                self.emit(Insn::LdaUndefined);
                self.emit(Insn::Star(this));
            }
        }
        Ok(())
    }

    fn call(&mut self, callee_e: ExprId, arguments: &[Argument], optional: bool) -> CResult<()> {
        let c = self.unparen(callee_e);
        if let Some((_, t)) = crate::scope::apply_arguments(self.ast, c, arguments, optional)
            && let Some(mapped) = self.elided_arguments()
        {
            // `x.apply(t, arguments)` without the arguments object.
            let callee = self.alloc_reg()?;
            let this = self.alloc_reg()?;
            self.callee_and_this(callee_e, callee, this)?;
            let args = self.alloc_reg()?;
            self.expr(t)?;
            self.emit(Insn::Star(args));
            self.emit(Insn::CallApplyArgs {
                callee,
                this,
                args,
                mapped,
            });
            return Ok(());
        }
        let is_eval = matches!(self.ast[c].kind, ExprKind::Ident(Atom::EVAL));
        // `o.m(args)` with `o` a local register the arguments cannot change:
        // `o` itself is the `this` register.
        let args_pure = arguments.iter().all(|a| match a {
            Argument::Expr(x) | Argument::Spread(x) => self.no_writes(*x),
        });
        let direct_this = match &self.ast[c].kind {
            ExprKind::Member {
                object,
                property,
                optional: false,
            } if args_pure
                && !is_eval
                && match property {
                    MemberProp::Computed(k) => self.no_writes(*k),
                    _ => true,
                } =>
            {
                self.pure_reg(*object).map(|r| (r, *property))
            }
            _ => None,
        };
        let callee = self.alloc_reg()?;
        let this = match direct_this {
            Some((r, property)) => {
                self.get_prop(r, &property)?;
                self.emit(Insn::Star(callee));
                r
            }
            None => {
                let this = self.alloc_reg()?;
                self.callee_and_this(callee_e, callee, this)?;
                this
            }
        };
        if optional {
            self.emit(Insn::Ldar(callee));
            self.opt_jump()?;
        }
        let args = self.arguments(arguments)?;
        if is_eval {
            let info = self.eval_info();
            let info = self.add_const(Constant::EvalInfo(info));
            match args {
                Args::Regs(args, argc) => self.emit(Insn::CallEval {
                    callee,
                    this,
                    args,
                    argc,
                    info,
                }),
                Args::Array(args) => {
                    // Direct eval with spread: pass the array as one
                    // register with argc = u32::MAX as a marker.
                    self.emit(Insn::CallEval {
                        callee,
                        this,
                        args,
                        argc: u32::MAX,
                        info,
                    })
                }
            }
            return Ok(());
        }
        match args {
            Args::Regs(args, argc) => self.emit(Insn::Call {
                callee,
                this,
                args,
                argc,
            }),
            Args::Array(args) => self.emit(Insn::CallSpread { callee, this, args }),
        }
        Ok(())
    }

    fn eval_info(&self) -> std::rc::Rc<crate::code::EvalInfo> {
        // Determine the context of the call site.
        let mut info = crate::code::EvalInfo {
            strict: self.fs.strict,
            ..Default::default()
        };
        let mut s = Some(self.fs.scope);
        let mut found_fn = false;
        while let Some(id) = s {
            let scope = &self.res.scopes[id as usize];
            for b in &scope.bindings {
                if let BindName::Private(a) = b.name {
                    let mut v = vec![u16::from(b'#')];
                    v.extend_from_slice(self.atoms.get(a));
                    info.private_names.push(JsStr::from_vec(v));
                }
            }
            if !found_fn && scope.provides_this {
                found_fn = true;
                match scope.key {
                    crate::scope::ScopeKey::FuncParams(f) => {
                        use oxide_js_parser::ast::FunctionKind as K;
                        let k = self.ast[f].kind;
                        info.new_target = true;
                        info.super_prop = k != K::Normal;
                        info.super_call = k == K::DerivedConstructor;
                    }
                    crate::scope::ScopeKey::FieldInit(..) => {
                        info.new_target = true;
                        info.super_prop = true;
                        info.in_field_init = true;
                    }
                    _ => {}
                }
            }
            s = scope.parent;
        }
        if !found_fn && matches!(self.top, crate::scope::TopLevel::Eval { .. }) {
            // Nested eval inside eval code: inherit permissively; the
            // runtime context is checked by the VM.
            info.new_target = self.eval_ctx.new_target;
            info.super_prop = self.eval_ctx.super_prop;
            info.super_call = self.eval_ctx.super_call;
            info.in_field_init = self.eval_ctx.in_field_init;
            info.private_names
                .extend(self.eval_ctx.private_names.iter().cloned());
        }
        std::rc::Rc::new(info)
    }

    pub(super) fn arguments(&mut self, args: &[Argument]) -> CResult<Args> {
        if args.iter().any(|a| matches!(a, Argument::Spread(_))) {
            let arr = self.alloc_reg()?;
            self.emit(Insn::CreateArray);
            self.emit(Insn::Star(arr));
            for a in args {
                match a {
                    Argument::Expr(x) => {
                        self.expr(*x)?;
                        self.emit(Insn::ArrayPush(arr));
                    }
                    Argument::Spread(x) => {
                        self.expr(*x)?;
                        self.emit(Insn::ArraySpread(arr));
                    }
                }
            }
            return Ok(Args::Array(arr));
        }
        let argc = args.len() as u32;
        let base = self.alloc_regs(argc)?;
        for (i, a) in args.iter().enumerate() {
            if let Argument::Expr(x) = a {
                self.expr(*x)?;
                self.emit(Insn::Star(base + i as u32));
            }
        }
        Ok(Args::Regs(base, argc))
    }

    fn super_call(&mut self, args: &[Argument]) -> CResult<()> {
        let f = self.alloc_reg()?;
        let ctor = self.alloc_reg()?;
        let nt = self.alloc_reg()?;
        self.load_binding(BindName::Func);
        self.emit(Insn::Star(f));
        self.emit(Insn::GetSuperConstructor { func: f });
        self.emit(Insn::Star(ctor));
        self.load_binding(BindName::NewTarget);
        self.emit(Insn::Star(nt));
        match self.arguments(args)? {
            Args::Regs(a, argc) => self.emit(Insn::SuperCall {
                ctor,
                new_target: nt,
                args: a,
                argc,
            }),
            Args::Array(a) => self.emit(Insn::SuperCallSpread {
                ctor,
                new_target: nt,
                args: a,
            }),
        }
        self.bind_this_after_super(f)
    }

    /// After `super(...)`: acc = result. Binds `this` (ReferenceError if
    /// already bound) and runs field initializers.
    pub(super) fn bind_this_after_super(&mut self, f: Reg) -> CResult<()> {
        let res = self.alloc_reg()?;
        self.emit(Insn::Star(res));
        match self.lookup(BindName::This) {
            Loc::Reg(r, _) => {
                self.emit(Insn::Ldar(r));
                self.emit(Insn::ThrowIfNotHole);
                self.emit(Insn::Ldar(res));
                self.emit(Insn::Star(r));
            }
            Loc::Env { depth, slot, .. } => {
                self.emit(Insn::LdaEnv { depth, slot });
                self.emit(Insn::ThrowIfNotHole);
                self.emit(Insn::Ldar(res));
                self.emit(Insn::StaEnv { depth, slot });
            }
            _ => {
                let n = self.name_const(BindName::This);
                self.emit(Insn::LdaDynSpecial { name: n });
                self.emit(Insn::ThrowIfNotHole);
                self.emit(Insn::Ldar(res));
                self.emit(Insn::StaName { name: n });
            }
        }
        self.emit(Insn::Ldar(res));
        self.emit(Insn::InitFields { func: f });
        self.emit(Insn::Ldar(res));
        Ok(())
    }

    fn object_literal(&mut self, members: &[ObjectMember]) -> CResult<()> {
        let obj = self.alloc_reg()?;
        // The named slot words the literal defines (`__proto__: v` sets
        // the prototype; an accessor takes two words, its getter and
        // setter, shared by a `get` and a `set` of one key).
        let mut props: u32 = 0;
        for m in members {
            match m {
                ObjectMember::Spread(_) => {
                    props = crate::code::ALLOC_UNKNOWN;
                    break;
                }
                ObjectMember::Property(p) => {
                    props += match p.kind {
                        PropKind::Get | PropKind::Set => 2,
                        _ => 1,
                    };
                }
            }
        }
        let site = self.new_alloc_site();
        self.emit(Insn::CreateObject { site, props });
        self.emit(Insn::Star(obj));
        for m in members {
            let mark = self.reg_mark();
            match m {
                ObjectMember::Spread(x) => {
                    self.expr(*x)?;
                    self.emit(Insn::CopyDataProperties {
                        target: obj,
                        excluded: obj,
                        count: 0,
                    });
                }
                ObjectMember::Property(p) => match p.kind {
                    PropKind::Init | PropKind::Shorthand => {
                        let is_proto = p.kind == PropKind::Init
                            && matches!(p.key, PropKey::Ident(_) | PropKey::String(_))
                            && self
                                .static_key(&p.key)
                                .is_some_and(|k| k.eq_str("__proto__"));
                        if is_proto {
                            self.expr(p.value)?;
                            self.emit(Insn::SetProtoLiteral { obj });
                        } else if let Some(name) = self.static_key(&p.key) {
                            self.named_expr(p.value, Some(name.clone()))?;
                            let n = self.str_const(name);
                            let ic = self.new_ic();
                            self.emit(Insn::DefineNamed { obj, name: n, ic });
                        } else {
                            let k = self.computed_key(&p.key)?;
                            self.named_expr_dyn(p.value, k)?;
                            self.emit(Insn::DefineOwn { obj, key: k });
                        }
                    }
                    PropKind::Method | PropKind::Get | PropKind::Set => {
                        let k = self.key_reg(&p.key)?;
                        let ExprKind::Function(f) = &self.ast[p.value].kind else {
                            return Err(err("method without function"));
                        };
                        self.closure(*f, None)?;
                        let kind = match p.kind {
                            PropKind::Get => MethodKind::Getter,
                            PropKind::Set => MethodKind::Setter,
                            _ => MethodKind::Method,
                        };
                        self.emit(Insn::DefineMethod {
                            obj,
                            key: k,
                            kind,
                            enumerable: true,
                        });
                    }
                },
            }
            self.reg_reset(mark);
        }
        self.emit(Insn::Ldar(obj));
        Ok(())
    }

    /// The string value of a non-computed property key.
    pub(super) fn static_key(&self, key: &PropKey) -> Option<JsStr> {
        match key {
            PropKey::Ident(a) | PropKey::String(a) => Some(self.atom_str(*a)),
            PropKey::Number(n) => Some(JsStr::from(number_key(*n))),
            PropKey::BigInt(d) => Some(JsStr::from(
                crate::compiler::module::bigint_literal_to_decimal(&self.atoms.to_string_lossy(*d)),
            )),
            PropKey::Computed(_) | PropKey::Private(_) => None,
        }
    }

    /// Evaluates a computed key (ToPropertyKey) into a new register.
    pub(super) fn computed_key(&mut self, key: &PropKey) -> CResult<Reg> {
        let PropKey::Computed(e) = key else {
            return Err(err("not a computed key"));
        };
        self.expr(*e)?;
        self.emit(Insn::Unary(UnOp::ToPropertyKey));
        let r = self.alloc_reg()?;
        self.emit(Insn::Star(r));
        Ok(r)
    }

    /// Puts any (static, computed or private) key value into a new register.
    pub(super) fn key_reg(&mut self, key: &PropKey) -> CResult<Reg> {
        match key {
            PropKey::Computed(_) => self.computed_key(key),
            PropKey::Private(a) => {
                self.load_binding(BindName::Private(*a));
                let r = self.alloc_reg()?;
                self.emit(Insn::Star(r));
                Ok(r)
            }
            _ => {
                let s = self.static_key(key).unwrap_or_else(JsStr::empty);
                self.load_str(s);
                let r = self.alloc_reg()?;
                self.emit(Insn::Star(r));
                Ok(r)
            }
        }
    }

    fn unary(&mut self, op: UnaryOp, arg: ExprId) -> CResult<()> {
        match op {
            UnaryOp::Delete => return self.delete(arg),
            UnaryOp::Typeof => {
                let a = self.unparen(arg);
                if let ExprKind::Ident(name) = &self.ast[a].kind {
                    match self.lookup(BindName::Atom(*name)) {
                        Loc::Global => {
                            let n = self.atom_const(*name);
                            self.emit(Insn::LdaGlobalOrUndef { name: n });
                        }
                        Loc::Dynamic => {
                            let n = self.atom_const(*name);
                            self.emit(Insn::LdaNameOrUndef { name: n });
                        }
                        _ => self.load_binding(BindName::Atom(*name)),
                    }
                } else {
                    self.expr(arg)?;
                }
                self.emit(Insn::Unary(UnOp::TypeOf));
                return Ok(());
            }
            UnaryOp::Void => {
                self.expr(arg)?;
                self.emit(Insn::LdaUndefined);
                return Ok(());
            }
            _ => {}
        }
        self.expr(arg)?;
        self.emit(Insn::Unary(match op {
            UnaryOp::Minus => UnOp::Neg,
            UnaryOp::Plus => UnOp::Plus,
            UnaryOp::Not => UnOp::Not,
            UnaryOp::BitNot => UnOp::BitNot,
            _ => unreachable!("handled above"),
        }));
        Ok(())
    }

    fn delete(&mut self, arg: ExprId) -> CResult<()> {
        let a = self.unparen(arg);
        match &self.ast[a].kind {
            ExprKind::Member {
                object,
                property,
                optional,
            } => {
                self.expr(*object)?;
                if *optional {
                    self.opt_jump()?;
                }
                let o = self.alloc_reg()?;
                self.emit(Insn::Star(o));
                match property {
                    MemberProp::Name(id) => {
                        let s = self.atom_str(id.name);
                        self.load_str(s);
                    }
                    MemberProp::Computed(k) => self.expr(*k)?,
                    MemberProp::Private(_) => return Err(err("delete of a private name")),
                }
                self.emit(Insn::DeleteKeyed { obj: o });
            }
            ExprKind::OptionalChain(inner) => {
                let nullish = self.new_label();
                let end = self.new_label();
                self.fs.opt_nullish.push(nullish);
                self.delete(*inner)?;
                self.fs.opt_nullish.pop();
                self.jump(end);
                self.bind(nullish);
                self.emit(Insn::LdaTrue);
                self.bind(end);
            }
            ExprKind::Ident(name) => match self.lookup(BindName::Atom(*name)) {
                Loc::Global | Loc::Dynamic => {
                    let n = self.atom_const(*name);
                    self.emit(Insn::DeleteName { name: n });
                }
                _ => self.emit(Insn::LdaFalse),
            },
            ExprKind::SuperMember(p) => {
                self.load_binding(BindName::This);
                if let MemberProp::Computed(k) = p {
                    self.expr(*k)?;
                }
                self.throw_error(ErrorKind::Reference, "unsupported reference to 'super'");
            }
            _ => {
                self.expr(arg)?;
                self.emit(Insn::LdaTrue);
            }
        }
        Ok(())
    }

    /// Evaluates the reference part of a simple assignment target.
    /// A reference to an identifier; names resolved dynamically (`with`,
    /// sloppy eval) are resolved before the right-hand side.
    fn ident_ref(&mut self, a: Atom) -> CResult<Ref> {
        if matches!(self.lookup(BindName::Atom(a)), Loc::Dynamic) {
            let name = self.atom_const(a);
            let base = self.alloc_reg()?;
            self.emit(Insn::ResolveName { name, dst: base });
            return Ok(Ref::DynName { name, base });
        }
        Ok(Ref::Binding(BindName::Atom(a)))
    }

    pub(super) fn eval_ref(&mut self, target: ExprId) -> CResult<Ref> {
        let t = self.unparen(target);
        match &self.ast[t].kind {
            ExprKind::Ident(a) => Ok(self.ident_ref(*a)?),
            ExprKind::Member {
                object, property, ..
            } => {
                self.expr(*object)?;
                let o = self.alloc_reg()?;
                self.emit(Insn::Star(o));
                match property {
                    MemberProp::Name(id) => {
                        let name = self.atom_const(id.name);
                        Ok(Ref::Named { obj: o, name })
                    }
                    MemberProp::Computed(k) => {
                        self.expr(*k)?;
                        let kr = self.alloc_reg()?;
                        self.emit(Insn::Star(kr));
                        Ok(Ref::Keyed { obj: o, key: kr })
                    }
                    MemberProp::Private(n) => {
                        self.load_binding(BindName::Private(n.name));
                        let nr = self.alloc_reg()?;
                        self.emit(Insn::Star(nr));
                        Ok(Ref::Private { obj: o, name: nr })
                    }
                }
            }
            ExprKind::SuperMember(p) => {
                let (home, this) = self.super_base()?;
                self.prop_key_value(p)?;
                let key = self.alloc_reg()?;
                self.emit(Insn::Star(key));
                Ok(Ref::Super { home, this, key })
            }
            _ => {
                // Web-compat call assignment targets (`f() = 1`): evaluate
                // the call, then throw a ReferenceError.
                self.expr(target)?;
                self.throw_error(ErrorKind::Reference, "invalid assignment target");
                Ok(Ref::Binding(BindName::Hidden(u32::MAX)))
            }
        }
    }

    pub(super) fn ref_get(&mut self, r: &Ref) -> CResult<()> {
        match *r {
            Ref::Binding(BindName::Hidden(u32::MAX)) => self.emit(Insn::LdaUndefined),
            Ref::Binding(n) => self.load_binding(n),
            Ref::DynName { name, base } => self.emit(Insn::LdaNameRef { name, base }),
            Ref::Named { obj, name } => {
                let ic = self.new_ic();
                self.emit(Insn::GetNamed { obj, name, ic });
            }
            Ref::Keyed { obj, key } => {
                // GetValue checks the base before converting the key, which
                // is then converted once for get + put.
                self.emit(Insn::Ldar(obj));
                self.emit(Insn::RequireObjectCoercible);
                self.emit(Insn::Ldar(key));
                self.emit(Insn::Unary(UnOp::ToPropertyKey));
                self.emit(Insn::Star(key));
                let ic = self.new_keyed_ic();
                self.emit(Insn::GetKeyed { obj, ic });
            }
            Ref::Private { obj, name } => {
                self.emit(Insn::Ldar(name));
                self.emit(Insn::GetPrivate { obj });
            }
            Ref::Super { home, this, key } => {
                self.emit(Insn::Ldar(key));
                self.emit(Insn::GetSuper {
                    home_fn: home,
                    this,
                });
            }
        }
        Ok(())
    }

    /// Stores acc through a reference (PutValue); acc is preserved.
    pub(super) fn ref_put(&mut self, r: &Ref) -> CResult<()> {
        match *r {
            Ref::Binding(BindName::Hidden(u32::MAX)) => {}
            Ref::Binding(n) => self.store_binding(n, false)?,
            Ref::DynName { name, base } => self.emit(Insn::StaNameRef { name, base }),
            Ref::Named { obj, name } => {
                let ic = self.new_ic();
                self.emit(Insn::SetNamed { obj, name, ic });
            }
            Ref::Keyed { obj, key } => self.emit(Insn::SetKeyed { obj, key }),
            Ref::Private { obj, name } => self.emit(Insn::SetPrivate { obj, name }),
            Ref::Super { home, this, key } => self.emit(Insn::SetSuper {
                home_fn: home,
                this,
                key,
            }),
        }
        Ok(())
    }

    fn assign(
        &mut self,
        op: AssignOp,
        target: oxide_js_parser::ast::PatId,
        value: ExprId,
    ) -> CResult<()> {
        let ast = self.ast;
        let target_expr = match &ast[target].kind {
            PatKind::Ident(a) => None.or(Some(Err(*a))),
            PatKind::Expr(e) => Some(Ok(*e)),
            _ => None,
        };
        let Some(target_expr) = target_expr else {
            // Destructuring assignment.
            self.expr(value)?;
            let v = self.alloc_reg()?;
            self.emit(Insn::Star(v));
            self.assign_pattern(target)?;
            self.emit(Insn::Ldar(v));
            return Ok(());
        };
        let r = match target_expr {
            Err(a) => self.ident_ref(a)?,
            Ok(e) => match self.direct_member_ref(op, e, value) {
                Some(r) => r,
                None => self.eval_ref(e)?,
            },
        };
        let name = match (&r, target_expr) {
            (Ref::Binding(BindName::Atom(_)) | Ref::DynName { .. }, Err(a)) => {
                Some(self.atom_str(a))
            }
            _ => None,
        };
        match op {
            AssignOp::Assign => {
                self.named_expr(value, name)?;
                self.ref_put(&r)?;
            }
            AssignOp::And | AssignOp::Or | AssignOp::Coalesce => {
                let end = self.new_label();
                self.ref_get(&r)?;
                match op {
                    AssignOp::And => self.emit_jump(Insn::JumpIfFalse(0), end),
                    AssignOp::Or => self.emit_jump(Insn::JumpIfTrue(0), end),
                    _ => self.emit_jump(Insn::JumpIfNotNullish(0), end),
                }
                self.named_expr(value, name)?;
                self.ref_put(&r)?;
                self.bind(end);
            }
            _ => {
                let bop = assign_bin_op(op).ok_or_else(|| err("bad assignment operator"))?;
                // `x op= v` on a local register `v` cannot change: operate on
                // the register directly.
                let direct = match (&r, target_expr) {
                    (Ref::Binding(_), Err(a)) if self.no_writes(value) => {
                        match self.lookup(BindName::Atom(a)) {
                            Loc::Reg(reg, kind)
                                if !self.needs_tdz(BindName::Atom(a), kind)
                                    && !kind.is_immutable() =>
                            {
                                Some(reg)
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                };
                if let Some(l) = direct {
                    self.expr(value)?;
                    self.emit(Insn::Binary { op: bop, lhs: l });
                    self.ref_put(&r)?;
                } else {
                    self.ref_get(&r)?;
                    let l = self.alloc_reg()?;
                    self.emit(Insn::Star(l));
                    self.expr(value)?;
                    self.emit(Insn::Binary { op: bop, lhs: l });
                    self.ref_put(&r)?;
                }
            }
        }
        Ok(())
    }

    /// Compiles an expression whose value is not used (expression
    /// statements without a completion value, `for` updates).
    pub(super) fn expr_discard(&mut self, e: ExprId) -> CResult<()> {
        let x = self.unparen(e);
        if let ExprKind::Update {
            op,
            prefix: false,
            argument,
        } = &self.ast[x].kind
        {
            // `i++` whose value is unused behaves like `++i`.
            return self.update(*op, true, *argument);
        }
        self.expr(e)
    }

    /// For a plain `=` to `o.x` / `o[k]` where `o` (and `k`) are local
    /// registers the value cannot change, a reference using those
    /// registers in place.
    fn direct_member_ref(&mut self, op: AssignOp, target: ExprId, value: ExprId) -> Option<Ref> {
        if op != AssignOp::Assign {
            return None;
        }
        let t = self.unparen(target);
        let ExprKind::Member {
            object,
            property,
            optional: false,
        } = &self.ast[t].kind
        else {
            return None;
        };
        if !self.no_writes(value) {
            return None;
        }
        let obj = self.pure_reg(*object)?;
        match property {
            MemberProp::Name(id) => Some(Ref::Named {
                obj,
                name: self.atom_const(id.name),
            }),
            MemberProp::Computed(k) => Some(Ref::Keyed {
                obj,
                key: self.pure_reg(*k)?,
            }),
            MemberProp::Private(_) => None,
        }
    }

    fn update(&mut self, op: UpdateOp, prefix: bool, arg: ExprId) -> CResult<()> {
        let r = self.eval_ref(arg)?;
        self.ref_get(&r)?;
        // Inc / Dec apply ToNumeric themselves; the postfix form needs the
        // converted old value.
        let old = if prefix {
            None
        } else {
            self.emit(Insn::Unary(UnOp::ToNumeric));
            let o = self.alloc_reg()?;
            self.emit(Insn::Star(o));
            Some(o)
        };
        self.emit(Insn::Unary(match op {
            UpdateOp::Increment => UnOp::Inc,
            UpdateOp::Decrement => UnOp::Dec,
        }));
        self.ref_put(&r)?;
        if let Some(o) = old {
            self.emit(Insn::Ldar(o));
        }
        Ok(())
    }

    // ------------------------------------------------------------ generators

    fn emit_resume_return(&mut self) -> CResult<()> {
        let ret = self.new_label();
        let cont = self.new_label();
        self.emit_jump(Insn::ResumeIsReturn(0), ret);
        self.jump(cont);
        self.bind(ret);
        if self.fs.is_async {
            self.emit(Insn::Await);
        }
        self.emit_return()?;
        self.bind(cont);
        Ok(())
    }

    /// `yield acc`.
    fn yield_value(&mut self) -> CResult<()> {
        if self.fs.is_async {
            self.emit(Insn::Await);
        }
        self.emit(Insn::Yield);
        self.emit_resume_return()
    }

    /// `yield* acc` ([§15.5.5](https://tc39.es/ecma262/#sec-generator-function-definitions-runtime-semantics-evaluation)).
    fn yield_star(&mut self) -> CResult<()> {
        let is_async = self.fs.is_async;
        let it = self.alloc_regs(2)?;
        self.emit(Insn::GetIterator {
            dst: it,
            is_async,
            lazy: false,
        });
        let recv = self.alloc_reg()?;
        let res = self.alloc_reg()?;
        let m = self.alloc_reg()?;
        let not_obj = self.str_const(JsStr::from("iterator result is not an object"));
        let done_s = self.str_const(JsStr::from("done"));
        let value_s = self.str_const(JsStr::from("value"));
        let throw_s = self.str_const(JsStr::from("throw"));
        let return_s = self.str_const(JsStr::from("return"));
        self.emit(Insn::LdaUndefined);
        self.emit(Insn::Star(recv));

        let l_loop = self.new_label();
        let l_check = self.new_label();
        let l_yield = self.new_label();
        let l_done = self.new_label();
        let l_return = self.new_label();
        let l_no_throw = self.new_label();

        // received is normal: next(received)
        self.bind(l_loop);
        self.emit(Insn::Ldar(recv));
        self.emit(Insn::IterNext { iter: it });
        if is_async {
            self.emit(Insn::Await);
        }
        self.emit(Insn::ThrowIfNotObject(not_obj));
        self.emit(Insn::Star(res));
        self.bind(l_check);
        let ic = self.new_ic();
        self.emit(Insn::GetNamed {
            obj: res,
            name: done_s,
            ic,
        });
        self.emit_jump(Insn::JumpIfTrue(0), l_done);
        self.bind(l_yield);
        let depth = self.fs.env_depth;
        let start;
        if is_async {
            let ic = self.new_ic();
            self.emit(Insn::GetNamed {
                obj: res,
                name: value_s,
                ic,
            });
            start = self.pc();
            self.emit(Insn::Yield);
        } else {
            self.emit(Insn::Ldar(res));
            start = self.pc();
            self.emit(Insn::YieldRaw);
        }
        let end = self.pc();
        self.emit(Insn::Star(recv));
        self.emit_jump(Insn::ResumeIsReturn(0), l_return);
        self.jump(l_loop);

        // received is a throw completion.
        let l_throw = self.new_label();
        self.add_handler(start, end, l_throw, depth);
        self.bind(l_throw);
        self.emit(Insn::Star(recv));
        self.emit(Insn::GetMethod {
            obj: it,
            name: throw_s,
        });
        self.emit_jump(Insn::JumpIfUndefined(0), l_no_throw);
        self.emit(Insn::Star(m));
        self.emit(Insn::Call {
            callee: m,
            this: it,
            args: recv,
            argc: 1,
        });
        if is_async {
            self.emit(Insn::Await);
        }
        self.emit(Insn::ThrowIfNotObject(not_obj));
        self.emit(Insn::Star(res));
        self.jump(l_check);
        self.bind(l_no_throw);
        if is_async {
            self.async_iter_close(it)?;
        } else {
            self.emit(Insn::IterClose { iter: it });
        }
        self.throw_error(
            ErrorKind::Type,
            "the delegated iterator has no throw method",
        );

        // received is a return completion.
        self.bind(l_return);
        if is_async {
            self.emit(Insn::Ldar(recv));
            self.emit(Insn::Await);
            self.emit(Insn::Star(recv));
        }
        let have_return = self.new_label();
        self.emit(Insn::GetMethod {
            obj: it,
            name: return_s,
        });
        self.emit_jump(Insn::JumpIfNotUndefined(0), have_return);
        self.emit(Insn::Ldar(recv));
        self.emit_return()?;
        self.bind(have_return);
        self.emit(Insn::Star(m));
        self.emit(Insn::Call {
            callee: m,
            this: it,
            args: recv,
            argc: 1,
        });
        if is_async {
            self.emit(Insn::Await);
        }
        self.emit(Insn::ThrowIfNotObject(not_obj));
        self.emit(Insn::Star(res));
        let ic = self.new_ic();
        self.emit(Insn::GetNamed {
            obj: res,
            name: done_s,
            ic,
        });
        self.emit_jump(Insn::JumpIfFalse(0), l_yield);
        let ic = self.new_ic();
        self.emit(Insn::GetNamed {
            obj: res,
            name: value_s,
            ic,
        });
        self.emit_return()?;

        self.bind(l_done);
        let ic = self.new_ic();
        self.emit(Insn::GetNamed {
            obj: res,
            name: value_s,
            ic,
        });
        let _ = NO_REG;
        Ok(())
    }
}

/// Evaluated call arguments.
pub(super) enum Args {
    /// `argc` consecutive registers from the first.
    Regs(Reg, u32),
    /// An array of arguments (spread).
    Array(Reg),
}

/// The property of a member expression.
fn property_of(k: &ExprKind) -> Option<&MemberProp> {
    match k {
        ExprKind::Member { property, .. } => Some(property),
        _ => None,
    }
}
