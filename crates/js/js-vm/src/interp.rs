//! The bytecode interpreter loop.
//!
//! JS→JS calls of ordinary functions push a [`Frame`] on [`Vm`]'s frame
//! stack and continue in the same loop (no native recursion). Calls that
//! need a separate activation — built-ins, generators, async functions,
//! getters invoked from Rust — re-enter `Vm::run`, guarded by
//! [`Vm::check_stack`]. Exceptions unwind through the code blocks'
//! handler tables. Between instructions the loop is at a GC safepoint and
//! charges the step budget.

use std::rc::Rc;

use oxide_js_bytecode::code::{CodeBlock, CodeKind, Constant, ErrorKind, Insn, UnOp};

use crate::bigint::BigInt;
use crate::conv::Numeric;
use crate::object::{ObjectKind, RealmId};
use crate::value::{EnvRef, JsStr, ObjRef, PropertyKey, Value};
use crate::vm::{ErrorType, Halt, JsResult, Throw, Vm};

/// An activation record.
#[derive(Debug, Clone)]
pub struct Frame {
    /// Code being executed.
    pub code: Rc<CodeBlock>,
    /// Next instruction.
    pub pc: usize,
    /// Accumulator.
    pub acc: Value,
    /// Registers.
    pub regs: Vec<Value>,
    /// Current environment.
    pub env: EnvRef,
    /// Environments pushed by this frame.
    pub env_depth: u32,
    /// Arguments.
    pub args: Vec<Value>,
    /// `this` argument (coerced).
    pub this: Value,
    /// `new.target`.
    pub new_target: Value,
    /// Active function.
    pub func: Option<ObjRef>,
    /// Realm.
    pub realm: RealmId,
    /// Called via `[[Construct]]`.
    pub construct: bool,
    /// The last resumption was a `return`.
    pub resume_return: bool,
    /// Script or module index (for dynamic import / import.meta).
    pub script_or_module: Option<u32>,
}

/// How a [`Vm::run`] activation ended.
#[derive(Debug)]
pub(crate) enum Outcome {
    Return(Value),
    Yield(Value, bool, Box<Frame>),
    Await(Value, Box<Frame>),
    GeneratorStart(Box<Frame>),
}

enum Flow {
    Next,
    Return(Value),
    Yield(Value, bool),
    Await(Value),
    GeneratorStart,
}

/// Whether bytecode of this kind runs inline (pushed frame) when called.
pub(crate) fn runs_inline(code: &CodeBlock) -> bool {
    !code.is_async && !code.is_generator
}

impl Vm {
    pub(crate) fn const_str(&self, fi: usize, i: u32) -> JsStr {
        match &self.frames[fi].code.consts[i as usize] {
            Constant::String(s) => s.clone(),
            _ => JsStr::empty(),
        }
    }

    fn key_const(&self, fi: usize, i: u32) -> PropertyKey {
        PropertyKey::from_str_value(self.const_str(fi, i))
    }

    #[inline]
    fn reg(&self, fi: usize, r: u32) -> Value {
        self.frames[fi].regs[r as usize].clone()
    }

    #[inline]
    fn set_acc(&mut self, fi: usize, v: Value) {
        self.frames[fi].acc = v;
    }

    #[inline]
    fn acc(&self, fi: usize) -> Value {
        self.frames[fi].acc.clone()
    }

    pub(crate) fn push_frame(&mut self, frame: Frame) -> JsResult<()> {
        if self.frames.len() >= self.max_frames {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        self.realm = frame.realm;
        self.frames.push(frame);
        Ok(())
    }

    /// Runs `frame` until it returns, yields or awaits. With `inject`, the
    /// frame is resumed by throwing the value at its current position.
    pub(crate) fn run(&mut self, frame: Frame, inject: Option<Value>) -> JsResult<Outcome> {
        self.check_stack()?;
        let entry = self.frames.len();
        let saved_realm = self.realm;
        let roots_mark = self.roots_mark();
        self.push_frame(frame)?;
        let mut pending = inject.map(Throw::Value);
        let mut counter: u32 = 0;
        let result = loop {
            let fi = self.frames.len() - 1;
            let res = match pending.take() {
                Some(t) => Err(t),
                None => {
                    counter = counter.wrapping_add(1);
                    if counter & 0x3ff == 0 || self.heap.stress() {
                        self.roots_truncate(roots_mark);
                        self.maybe_gc();
                        if let Err(e) = self.check_halt() {
                            break Err(e);
                        }
                        if let Some(limit) = self.heap_limit
                            && self.heap_live() > limit
                        {
                            self.collect_garbage();
                            if self.heap_live() > limit {
                                break Err(Throw::Halt(Halt::HeapLimit));
                            }
                        }
                    }
                    if self.steps_left != u64::MAX {
                        if self.steps_left == 0 {
                            break Err(Throw::Halt(Halt::StepLimit));
                        }
                        self.steps_left -= 1;
                    }
                    self.step(fi)
                }
            };
            match res {
                Ok(Flow::Next) => {}
                Ok(Flow::Return(v)) => {
                    let Some(frame) = self.frames.pop() else {
                        break Ok(Outcome::Return(v));
                    };
                    let v = if frame.construct && !v.is_object() {
                        frame.this
                    } else {
                        v
                    };
                    if fi == entry {
                        break Ok(Outcome::Return(v));
                    }
                    let caller = fi - 1;
                    self.realm = self.frames[caller].realm;
                    self.frames[caller].acc = v;
                }
                Ok(Flow::Yield(v, raw)) => {
                    let frame = self.frames.pop().expect("yield in a frame");
                    break Ok(Outcome::Yield(v, raw, Box::new(frame)));
                }
                Ok(Flow::Await(v)) => {
                    let frame = self.frames.pop().expect("await in a frame");
                    break Ok(Outcome::Await(v, Box::new(frame)));
                }
                Ok(Flow::GeneratorStart) => {
                    let frame = self.frames.pop().expect("generator start in a frame");
                    break Ok(Outcome::GeneratorStart(Box::new(frame)));
                }
                Err(Throw::Value(exc)) => {
                    // Unwind to a handler.
                    let mut caught = false;
                    while self.frames.len() > entry {
                        let fi = self.frames.len() - 1;
                        let f = &self.frames[fi];
                        let pc = f.pc.saturating_sub(1) as u32;
                        let handler = f
                            .code
                            .handlers
                            .iter()
                            .find(|h| h.start <= pc && pc < h.end)
                            .copied();
                        if let Some(h) = handler {
                            while self.frames[fi].env_depth > h.env_depth {
                                let env = self.frames[fi].env;
                                let parent = self.env(env).parent.unwrap_or(env);
                                self.frames[fi].env = parent;
                                self.frames[fi].env_depth -= 1;
                            }
                            self.frames[fi].pc = h.target as usize;
                            self.frames[fi].acc = exc.clone();
                            self.realm = self.frames[fi].realm;
                            caught = true;
                            break;
                        }
                        self.frames.pop();
                    }
                    if !caught {
                        break Err(Throw::Value(exc));
                    }
                }
                Err(halt) => {
                    self.frames.truncate(entry);
                    break Err(halt);
                }
            }
        };
        self.frames.truncate(entry);
        self.realm = saved_realm;
        self.roots_truncate(roots_mark);
        if let Ok(Outcome::Return(v) | Outcome::Yield(v, _, _) | Outcome::Await(v, _)) = &result {
            self.root(v);
        }
        result
    }

    fn jump(&mut self, fi: usize, target: u32) {
        self.frames[fi].pc = target as usize;
    }

    fn load_const(&mut self, fi: usize, i: u32) -> Value {
        match &self.frames[fi].code.consts[i as usize] {
            Constant::Number(n) => Value::Number(*n),
            Constant::String(s) => Value::String(s.clone()),
            Constant::BigInt(digits) => {
                let dec = oxide_js_bytecode::bigint_literal_to_decimal(digits);
                Value::BigInt(Rc::new(BigInt::parse_digits(&dec, 10).unwrap_or_default()))
            }
            _ => Value::Undefined,
        }
    }

    fn env_at(&self, fi: usize, depth: u32) -> EnvRef {
        let mut e = self.frames[fi].env;
        for _ in 0..depth {
            e = self.env(e).parent.unwrap_or(e);
        }
        e
    }

    /// Executes one instruction of frame `fi`.
    fn step(&mut self, fi: usize) -> JsResult<Flow> {
        let insn = {
            let f = &mut self.frames[fi];
            let Some(&i) = f.code.insns.get(f.pc) else {
                return Ok(Flow::Return(Value::Undefined));
            };
            f.pc += 1;
            i
        };
        match insn {
            Insn::LdaUndefined => self.set_acc(fi, Value::Undefined),
            Insn::LdaNull => self.set_acc(fi, Value::Null),
            Insn::LdaTrue => self.set_acc(fi, Value::Bool(true)),
            Insn::LdaFalse => self.set_acc(fi, Value::Bool(false)),
            Insn::LdaHole => self.set_acc(fi, Value::Empty),
            Insn::LdaInt(i) => self.set_acc(fi, Value::Number(f64::from(i))),
            Insn::LdaConst(i) => {
                let v = self.load_const(fi, i);
                self.set_acc(fi, v);
            }
            Insn::Ldar(r) => {
                let v = self.reg(fi, r);
                self.set_acc(fi, v);
            }
            Insn::Star(r) => {
                let f = &mut self.frames[fi];
                f.regs[r as usize] = f.acc.clone();
            }
            Insn::Mov { src, dst } => {
                let f = &mut self.frames[fi];
                f.regs[dst as usize] = f.regs[src as usize].clone();
            }
            Insn::LdaThisArg => {
                let v = self.frames[fi].this.clone();
                self.set_acc(fi, v);
            }
            Insn::LdaNewTarget => {
                let v = self.frames[fi].new_target.clone();
                self.set_acc(fi, v);
            }
            Insn::LdaFunc => {
                let v = self.frames[fi].func.map_or(Value::Undefined, Value::Object);
                self.set_acc(fi, v);
            }
            Insn::LdaArg(i) => {
                let v = self.frames[fi]
                    .args
                    .get(i as usize)
                    .cloned()
                    .unwrap_or_default();
                self.set_acc(fi, v);
            }
            Insn::LdaGlobalThis => {
                let r = self.frames[fi].realm;
                let v = Value::Object(self.realms[r as usize].global_this);
                self.set_acc(fi, v);
            }
            Insn::CreateUnmappedArguments => {
                let o = self.create_arguments_object(fi, None);
                self.set_acc(fi, Value::Object(o));
            }
            Insn::CreateMappedArguments(c) => {
                let map = match &self.frames[fi].code.consts[c as usize] {
                    Constant::ArgMap(m) => m.clone(),
                    _ => Rc::from(Vec::new()),
                };
                let o = self.create_arguments_object(fi, Some(map));
                self.set_acc(fi, Value::Object(o));
            }
            Insn::CreateRest(i) => {
                let rest: Vec<Value> = self.frames[fi]
                    .args
                    .iter()
                    .skip(i as usize)
                    .cloned()
                    .collect();
                let a = self.new_array(rest);
                self.set_acc(fi, Value::Object(a));
            }
            Insn::LdaEnv { depth, slot } => {
                let e = self.env_at(fi, depth);
                let v = self.env_slot_get(e, slot);
                self.set_acc(fi, v);
            }
            Insn::StaEnv { depth, slot } => {
                let e = self.env_at(fi, depth);
                let v = self.acc(fi);
                self.env_slot_set(e, slot, v);
            }
            Insn::PushEnv(c) => {
                let Constant::Scope(info) = &self.frames[fi].code.consts[c as usize] else {
                    return Err(self.type_error("bad scope constant"));
                };
                let info = info.clone();
                let parent = self.frames[fi].env;
                let e = self.new_decl_env(Some(parent), info);
                self.frames[fi].env = e;
                self.frames[fi].env_depth += 1;
            }
            Insn::PopEnv => {
                let e = self.frames[fi].env;
                let parent = self.env(e).parent.unwrap_or(e);
                self.frames[fi].env = parent;
                self.frames[fi].env_depth = self.frames[fi].env_depth.saturating_sub(1);
            }
            Insn::CopyEnv => {
                let e = self.frames[fi].env;
                let n = self.copy_env(e);
                self.frames[fi].env = n;
            }
            Insn::PushWith => {
                let v = self.acc(fi);
                let o = self.to_object(&v)?;
                let parent = self.frames[fi].env;
                let e = self.alloc_env(crate::heap::Env {
                    parent: Some(parent),
                    kind: crate::heap::EnvKind::Object(o),
                });
                self.frames[fi].env = e;
                self.frames[fi].env_depth += 1;
            }
            Insn::LdaGlobal { name, .. } => {
                let n = self.const_str(fi, name);
                let v = self.global_get(fi, &n, false)?;
                self.set_acc(fi, v);
            }
            Insn::LdaGlobalOrUndef { name } => {
                let n = self.const_str(fi, name);
                let v = self.global_get(fi, &n, true)?;
                self.set_acc(fi, v);
            }
            Insn::StaGlobal { name, .. } => {
                let n = self.const_str(fi, name);
                let v = self.acc(fi);
                let strict = self.frames[fi].code.strict;
                self.global_set(fi, &n, v, strict)?;
            }
            Insn::InitGlobalLex { name } => {
                let n = self.const_str(fi, name);
                let v = self.acc(fi);
                let r = self.frames[fi].realm as usize;
                if let Some(b) = self.realms[r].global_lex.get_mut(&n) {
                    b.value = v;
                }
            }
            Insn::DeclareGlobals(c) => {
                let Constant::GlobalDecls(d) = &self.frames[fi].code.consts[c as usize] else {
                    return Err(self.type_error("bad declarations constant"));
                };
                let d = d.clone();
                self.global_declaration_instantiation(fi, &d)?;
            }
            Insn::DeclareGlobalFunc { name } => {
                let n = self.const_str(fi, name);
                let v = self.acc(fi);
                self.create_global_function_binding(fi, n, v, false)?;
            }
            Insn::DeclareEvalVars(c) => {
                let Constant::GlobalDecls(d) = &self.frames[fi].code.consts[c as usize] else {
                    return Err(self.type_error("bad declarations constant"));
                };
                let d = d.clone();
                self.eval_declaration_instantiation(fi, &d)?;
            }
            Insn::StaEvalVar { name } => {
                let n = self.const_str(fi, name);
                let v = self.acc(fi);
                self.eval_annex_b_set(fi, n, v)?;
            }
            Insn::DeclareEvalFunc { name } => {
                let n = self.const_str(fi, name);
                let v = self.acc(fi);
                self.eval_declare_function(fi, n, v)?;
            }
            Insn::LdaName { name } => {
                let n = self.const_str(fi, name);
                let v = self.dyn_get(fi, &n, false)?.0;
                self.set_acc(fi, v);
            }
            Insn::LdaNameOrUndef { name } => {
                let n = self.const_str(fi, name);
                let v = self.dyn_get(fi, &n, true)?.0;
                self.set_acc(fi, v);
            }
            Insn::LdaNameThis { name, this } => {
                let n = self.const_str(fi, name);
                let (v, t) = self.dyn_get(fi, &n, false)?;
                self.set_acc(fi, v);
                self.frames[fi].regs[this as usize] = t;
            }
            Insn::StaName { name } => {
                let n = self.const_str(fi, name);
                let v = self.acc(fi);
                self.dyn_set(fi, &n, v)?;
            }
            Insn::ResolveName { name, dst } => {
                let n = self.const_str(fi, name);
                let b = self.dyn_resolve_base(fi, &n)?;
                self.frames[fi].regs[dst as usize] = b;
            }
            Insn::LdaNameRef { name, base } => {
                let n = self.const_str(fi, name);
                let b = self.reg(fi, base);
                let v = self.dyn_get_ref(fi, &n, &b)?;
                self.set_acc(fi, v);
            }
            Insn::StaNameRef { name, base } => {
                let n = self.const_str(fi, name);
                let b = self.reg(fi, base);
                let v = self.acc(fi);
                self.dyn_set_ref(fi, &n, &b, v)?;
            }
            Insn::DeleteName { name } => {
                let n = self.const_str(fi, name);
                let r = self.dyn_delete(fi, &n)?;
                self.set_acc(fi, Value::Bool(r));
            }
            Insn::LdaDynSpecial { name } => {
                let n = self.const_str(fi, name);
                let v = self.dyn_special(fi, &n);
                self.set_acc(fi, v);
            }
            Insn::ThrowIfHole(name) => {
                if matches!(self.frames[fi].acc, Value::Empty) {
                    let n = self.const_str(fi, name);
                    let msg = if n.eq_str("this") {
                        "Must call super constructor in derived class before accessing 'this' or returning from derived constructor".to_owned()
                    } else {
                        format!("Cannot access '{n}' before initialization")
                    };
                    return Err(self.throw_error(ErrorType::Reference, &msg));
                }
            }
            Insn::ThrowIfNotHole => {
                if !matches!(self.frames[fi].acc, Value::Empty) {
                    return Err(self.throw_error(
                        ErrorType::Reference,
                        "Super constructor may only be called once",
                    ));
                }
            }
            Insn::ThrowConstAssign(name) => {
                let n = self.const_str(fi, name);
                return Err(self.type_error(&format!("Assignment to constant variable '{n}'")));
            }
            Insn::CreateClosure(c) => {
                let Constant::Function(code) = &self.frames[fi].code.consts[c as usize] else {
                    return Err(self.type_error("bad function constant"));
                };
                let code = code.clone();
                let env = self.frames[fi].env;
                let sm = self.frames[fi].script_or_module;
                let f = self.create_closure(code, env, sm);
                self.set_acc(fi, Value::Object(f));
            }
            Insn::SetFunctionName { key, prefix } => {
                let k = self.reg(fi, key);
                if let Value::Object(f) = self.acc(fi) {
                    let pk = self.to_property_key(&k)?;
                    let p = match prefix {
                        1 => Some("get"),
                        2 => Some("set"),
                        _ => None,
                    };
                    self.set_function_name(f, &pk, p);
                }
            }
            Insn::CreateObject => {
                let o = self.new_object();
                self.set_acc(fi, Value::Object(o));
            }
            Insn::CreateArray => {
                let o = self.new_array(Vec::new());
                self.set_acc(fi, Value::Object(o));
            }
            Insn::ArrayPush(r) => {
                let a = self.reg(fi, r);
                let v = self.acc(fi);
                if let Value::Object(a) = a {
                    self.array_push_raw(a, v);
                }
            }
            Insn::ArrayHole(r) => {
                if let Value::Object(a) = self.reg(fi, r)
                    && let ObjectKind::Array { length, .. } = &mut self.obj_mut(a).kind
                {
                    *length += 1;
                }
            }
            Insn::ArraySpread(r) => {
                let a = self.reg(fi, r);
                let src = self.acc(fi);
                if let Value::Object(a) = a {
                    self.array_spread(a, &src)?;
                }
            }
            Insn::DefineOwn { obj, key } => {
                let o = self.reg(fi, obj);
                let k = self.reg(fi, key);
                let v = self.acc(fi);
                if let Value::Object(o) = o {
                    let k = self.to_property_key(&k)?;
                    self.create_data_property_or_throw(o, k, v)?;
                }
            }
            Insn::DefineNamed { obj, name } => {
                let o = self.reg(fi, obj);
                let k = self.key_const(fi, name);
                let v = self.acc(fi);
                if let Value::Object(o) = o {
                    self.create_data_property_or_throw(o, k, v)?;
                }
            }
            Insn::DefineMethod {
                obj,
                key,
                kind,
                enumerable,
            } => {
                let o = self.reg(fi, obj);
                let k = self.reg(fi, key);
                let f = self.acc(fi);
                if let (Value::Object(o), Value::Object(f)) = (o, f) {
                    let k = self.to_property_key(&k)?;
                    self.define_method_property(o, k, f, kind, enumerable)?;
                }
            }
            Insn::SetProtoLiteral { obj } => {
                let o = self.reg(fi, obj);
                let p = self.acc(fi);
                if let Value::Object(o) = o {
                    match p {
                        Value::Object(p) => {
                            self.set_prototype_of(o, Some(p))?;
                        }
                        Value::Null => {
                            self.set_prototype_of(o, None)?;
                        }
                        _ => {}
                    }
                }
            }
            Insn::CopyDataProperties {
                target,
                excluded,
                count,
            } => {
                let t = self.reg(fi, target);
                let src = self.acc(fi);
                let mut ex = Vec::new();
                for i in 0..count {
                    let k = self.reg(fi, excluded + i);
                    ex.push(self.to_property_key(&k)?);
                }
                if let Value::Object(t) = t {
                    self.copy_data_properties(t, &src, &ex)?;
                }
            }
            Insn::GetTemplateObject(c) => {
                let o = self.get_template_object(fi, c);
                self.set_acc(fi, Value::Object(o));
            }
            Insn::CreateRegExp(c) => {
                let (p, fl) = match &self.frames[fi].code.consts[c as usize] {
                    Constant::RegExp { pattern, flags } => (pattern.clone(), flags.clone()),
                    _ => (JsStr::empty(), JsStr::empty()),
                };
                let ctor = Value::Object(self.intrinsics().regexp);
                let r = self.construct(&ctor, &[Value::String(p), Value::String(fl)], None)?;
                self.set_acc(fi, r);
            }
            Insn::GetNamed { obj, name, ic } => {
                let o = self.reg(fi, obj);
                let v = self.get_named_ic(fi, &o, name, ic)?;
                self.set_acc(fi, v);
            }
            Insn::GetKeyed { obj } => {
                let o = self.reg(fi, obj);
                let k = self.acc(fi);
                let v = self.get_keyed(&o, &k)?;
                self.set_acc(fi, v);
            }
            Insn::SetNamed { obj, name, ic } => {
                let o = self.reg(fi, obj);
                let v = self.acc(fi);
                self.set_named_ic(fi, &o, name, ic, v)?;
            }
            Insn::SetKeyed { obj, key } => {
                let o = self.reg(fi, obj);
                let k = self.reg(fi, key);
                let v = self.acc(fi);
                let strict = self.frames[fi].code.strict;
                self.set_keyed(&o, &k, v, strict)?;
            }
            Insn::DeleteKeyed { obj } => {
                let o = self.reg(fi, obj);
                let k = self.acc(fi);
                let o = self.to_object(&o)?;
                let k = self.to_property_key(&k)?;
                let r = self.delete(o, &k)?;
                if !r && self.frames[fi].code.strict {
                    return Err(
                        self.type_error(&format!("Cannot delete property '{}'", k.to_js_string()))
                    );
                }
                self.set_acc(fi, Value::Bool(r));
            }
            Insn::GetMethod { obj, name } => {
                let o = self.reg(fi, obj);
                let k = self.key_const(fi, name);
                let m = self.get_method(&o, &k)?;
                self.set_acc(fi, m);
            }
            Insn::GetSuper { home_fn, this } => {
                let h = self.reg(fi, home_fn);
                let t = self.reg(fi, this);
                let k = self.acc(fi);
                let base = self.super_base(&h)?;
                let k = self.to_property_key(&k)?;
                let Some(base) = base else {
                    return Err(self.type_error("Cannot read properties of null (super)"));
                };
                let v = self.get(base, &k, &t)?;
                self.set_acc(fi, v);
            }
            Insn::SetSuper { home_fn, this, key } => {
                let h = self.reg(fi, home_fn);
                let t = self.reg(fi, this);
                let k = self.reg(fi, key);
                let v = self.acc(fi);
                let base = self.super_base(&h)?;
                let k = self.to_property_key(&k)?;
                let Some(base) = base else {
                    return Err(self.type_error("Cannot set properties of null (super)"));
                };
                let ok = self.set(base, k.clone(), v, &t)?;
                if !ok && self.frames[fi].code.strict {
                    return Err(self.type_error(&format!(
                        "Cannot assign to read only property '{}'",
                        k.to_js_string()
                    )));
                }
            }
            Insn::CreatePrivateName(c) => {
                let d = self.const_str(fi, c);
                let s = crate::value::Symbol::new_private(d);
                self.set_acc(fi, Value::Symbol(s));
            }
            Insn::GetPrivate { obj } => {
                let o = self.reg(fi, obj);
                let n = self.acc(fi);
                let v = self.private_get(&o, &n)?;
                self.set_acc(fi, v);
            }
            Insn::SetPrivate { obj, name } => {
                let o = self.reg(fi, obj);
                let n = self.reg(fi, name);
                let v = self.acc(fi);
                self.private_set(&o, &n, v)?;
            }
            Insn::PrivateIn { name } => {
                let n = self.reg(fi, name);
                let o = self.acc(fi);
                let Value::Object(o) = o else {
                    return Err(self.type_error(
                        "Cannot use 'in' operator to search for a private field in a non-object",
                    ));
                };
                let Value::Symbol(s) = n else {
                    return Err(self.type_error("bad private name"));
                };
                let has = self.obj(o).privates.iter().any(|(k, _)| *k == s);
                self.set_acc(fi, Value::Bool(has));
            }
            Insn::CreateClass {
                ctor,
                heritage,
                name,
                proto_dst,
            } => {
                let code = match &self.frames[fi].code.consts[ctor as usize] {
                    Constant::Function(c) => c.clone(),
                    _ => return Err(self.type_error("bad class constructor")),
                };
                let h = if heritage == oxide_js_bytecode::code::NO_REG {
                    None
                } else {
                    Some(self.reg(fi, heritage))
                };
                let n = self.reg(fi, name);
                let (f, proto) = self.create_class(fi, code, h, n)?;
                self.frames[fi].regs[proto_dst as usize] = Value::Object(proto);
                self.set_acc(fi, Value::Object(f));
            }
            Insn::DefinePrivateMethod {
                class,
                name,
                kind,
                is_static,
            } => {
                let c = self.reg(fi, class);
                let n = self.reg(fi, name);
                let m = self.acc(fi);
                self.define_private_method(&c, &n, &m, kind, is_static)?;
            }
            Insn::DefineField { obj, key } => {
                let o = self.reg(fi, obj);
                let k = self.reg(fi, key);
                let v = self.acc(fi);
                self.define_field(&o, &k, v)?;
            }
            Insn::SetClassFields { class } => {
                let c = self.reg(fi, class);
                let init = self.acc(fi);
                if let (Value::Object(c), Value::Object(init)) = (c, init) {
                    let proto = self
                        .obj(c)
                        .props
                        .get_data(&self.shapes, &PropertyKey::from_static("prototype"));
                    if let ObjectKind::Function(fd) = &mut self.obj_mut(init).kind {
                        fd.home = proto.and_then(|p| p.as_object());
                    }
                    if let ObjectKind::Function(fd) = &mut self.obj_mut(c).kind {
                        fd.fields = Some(init);
                    }
                }
            }
            Insn::RunStaticInit { class } => {
                let c = self.reg(fi, class);
                let init = self.acc(fi);
                if let (Value::Object(co), Value::Object(io)) = (&c, &init) {
                    if let ObjectKind::Function(fd) = &mut self.obj_mut(*io).kind {
                        fd.home = Some(*co);
                    }
                    self.call(&init, c.clone(), &[])?;
                }
            }
            Insn::InitFields { func } => {
                let f = self.reg(fi, func);
                let this = self.acc(fi);
                if let (Value::Object(f), Value::Object(t)) = (f, this) {
                    self.initialize_instance_elements(t, f)?;
                }
            }
            Insn::GetSuperConstructor { func } => {
                let f = self.reg(fi, func);
                let v = match f {
                    Value::Object(f) => {
                        self.get_prototype_of(f)?.map_or(Value::Null, Value::Object)
                    }
                    _ => Value::Null,
                };
                self.set_acc(fi, v);
            }
            Insn::Call {
                callee,
                this,
                args,
                argc,
            } => {
                let c = self.reg(fi, callee);
                let t = self.reg(fi, this);
                let a: Vec<Value> =
                    self.frames[fi].regs[args as usize..(args + argc) as usize].to_vec();
                return self.call_inline(fi, c, t, a);
            }
            Insn::CallSpread { callee, this, args } => {
                let c = self.reg(fi, callee);
                let t = self.reg(fi, this);
                let a = self.array_values(&self.reg(fi, args));
                return self.call_inline(fi, c, t, a);
            }
            Insn::CallEval {
                callee,
                this,
                args,
                argc,
                info,
            } => {
                let c = self.reg(fi, callee);
                let t = self.reg(fi, this);
                let a: Vec<Value> = if argc == u32::MAX {
                    self.array_values(&self.reg(fi, args))
                } else {
                    self.frames[fi].regs[args as usize..(args + argc) as usize].to_vec()
                };
                let realm = self.frames[fi].realm;
                if let Value::Object(o) = c
                    && o == self.realms[realm as usize].intrinsics.eval
                {
                    let Constant::EvalInfo(info) = &self.frames[fi].code.consts[info as usize]
                    else {
                        return Err(self.type_error("bad eval info"));
                    };
                    let info = info.clone();
                    let src = a.first().cloned().unwrap_or_default();
                    let v = self.direct_eval(fi, src, &info)?;
                    self.set_acc(fi, v);
                    return Ok(Flow::Next);
                }
                return self.call_inline(fi, c, t, a);
            }
            Insn::New { callee, args, argc } => {
                let c = self.reg(fi, callee);
                let a: Vec<Value> =
                    self.frames[fi].regs[args as usize..(args + argc) as usize].to_vec();
                return self.construct_inline(fi, c, a);
            }
            Insn::NewSpread { callee, args } => {
                let c = self.reg(fi, callee);
                let a = self.array_values(&self.reg(fi, args));
                return self.construct_inline(fi, c, a);
            }
            Insn::SuperCall {
                ctor,
                new_target,
                args,
                argc,
            } => {
                let c = self.reg(fi, ctor);
                let nt = self.reg(fi, new_target);
                let a: Vec<Value> =
                    self.frames[fi].regs[args as usize..(args + argc) as usize].to_vec();
                let v = self.super_call(c, nt, &a)?;
                self.set_acc(fi, v);
            }
            Insn::SuperCallSpread {
                ctor,
                new_target,
                args,
            } => {
                let c = self.reg(fi, ctor);
                let nt = self.reg(fi, new_target);
                let a = self.array_values(&self.reg(fi, args));
                let v = self.super_call(c, nt, &a)?;
                self.set_acc(fi, v);
            }
            Insn::SuperCallForward { ctor, new_target } => {
                let c = self.reg(fi, ctor);
                let nt = self.reg(fi, new_target);
                let a = self.frames[fi].args.clone();
                let v = self.super_call(c, nt, &a)?;
                self.set_acc(fi, v);
            }
            Insn::Binary { op, lhs } => {
                let l = self.reg(fi, lhs);
                let r = self.acc(fi);
                let v = self.binary_op(op, &l, &r)?;
                self.set_acc(fi, v);
            }
            Insn::Unary(op) => {
                let v = self.acc(fi);
                let r = self.unary_op(op, &v)?;
                self.set_acc(fi, r);
            }
            Insn::Jump(t) => self.jump(fi, t),
            Insn::JumpIfTrue(t) => {
                if self.truthy(&self.frames[fi].acc) {
                    self.jump(fi, t);
                }
            }
            Insn::JumpIfFalse(t) => {
                if !self.truthy(&self.frames[fi].acc) {
                    self.jump(fi, t);
                }
            }
            Insn::JumpIfNullish(t) => {
                if self.frames[fi].acc.is_nullish() {
                    self.jump(fi, t);
                }
            }
            Insn::JumpIfNotNullish(t) => {
                if !self.frames[fi].acc.is_nullish() {
                    self.jump(fi, t);
                }
            }
            Insn::JumpIfUndefined(t) => {
                if self.frames[fi].acc.is_undefined() {
                    self.jump(fi, t);
                }
            }
            Insn::JumpIfNotUndefined(t) => {
                if !self.frames[fi].acc.is_undefined() {
                    self.jump(fi, t);
                }
            }
            Insn::JumpIfObject(t) => {
                if self.frames[fi].acc.is_object() {
                    self.jump(fi, t);
                }
            }
            Insn::JumpIfNotHole(t) => {
                if !matches!(self.frames[fi].acc, Value::Empty) {
                    self.jump(fi, t);
                }
            }
            Insn::JumpIfIntEq { reg, value, target } => {
                if matches!(self.frames[fi].regs[reg as usize], Value::Number(n) if n == f64::from(value))
                {
                    self.jump(fi, target);
                }
            }
            Insn::Return => return Ok(Flow::Return(self.acc(fi))),
            Insn::Throw => {
                let v = self.acc(fi);
                if self.profiler.is_some() {
                    self.profile_throw(&v);
                }
                if !matches!(&v, Value::Object(o) if matches!(self.obj(*o).kind, ObjectKind::Error(_)))
                {
                    self.last_throw_stack = self.capture_stack(None);
                }
                return Err(Throw::Value(v));
            }
            Insn::ThrowError { kind, msg } => {
                let m = self.const_str(fi, msg).to_rust_string();
                let ty = match kind {
                    ErrorKind::Type => ErrorType::Type,
                    ErrorKind::Reference => ErrorType::Reference,
                    ErrorKind::Syntax => ErrorType::Syntax,
                    ErrorKind::Range => ErrorType::Range,
                };
                return Err(self.throw_error(ty, &m));
            }
            Insn::ThrowIfNotObject(msg) => {
                if !self.frames[fi].acc.is_object() {
                    let m = self.const_str(fi, msg).to_rust_string();
                    return Err(self.type_error(&m));
                }
            }
            Insn::RequireObjectCoercible => {
                if self.frames[fi].acc.is_nullish() {
                    return Err(self.type_error("Cannot destructure 'undefined' or 'null'"));
                }
            }
            Insn::Debugger | Insn::Nop => {}
            Insn::GetIterator { dst, is_async } => {
                let v = self.acc(fi);
                let (it, next) = if is_async {
                    self.get_async_iterator(&v)?
                } else {
                    self.get_iterator(&v)?
                };
                self.frames[fi].regs[dst as usize] = it;
                self.frames[fi].regs[dst as usize + 1] = next;
            }
            Insn::IterStep { iter, done } => {
                let it = self.reg(fi, iter);
                let next = self.reg(fi, iter + 1);
                match self.iterator_step_value(&it, &next)? {
                    Some(v) => self.set_acc(fi, v),
                    None => self.jump(fi, done),
                }
            }
            Insn::IterNext { iter } => {
                let it = self.reg(fi, iter);
                let next = self.reg(fi, iter + 1);
                let arg = self.acc(fi);
                let r = self.call(&next, it, &[arg])?;
                self.set_acc(fi, r);
            }
            Insn::IterClose { iter } => {
                let it = self.reg(fi, iter);
                self.iterator_close(&it)?;
            }
            Insn::IterCloseQuiet { iter } => {
                let it = self.reg(fi, iter);
                let acc = self.acc(fi);
                self.root(&acc);
                let _ = self.iterator_close_quiet(&it);
                self.set_acc(fi, acc);
            }
            Insn::ForInPrepare => {
                let v = self.acc(fi);
                let it = self.for_in_iterator(&v)?;
                self.set_acc(fi, it);
            }
            Insn::ForInNext { iter, done } => {
                let it = self.reg(fi, iter);
                match self.for_in_next(&it)? {
                    Some(k) => self.set_acc(fi, k),
                    None => self.jump(fi, done),
                }
            }
            Insn::GeneratorStart => return Ok(Flow::GeneratorStart),
            Insn::Yield => return Ok(Flow::Yield(self.acc(fi), false)),
            Insn::YieldRaw => return Ok(Flow::Yield(self.acc(fi), true)),
            Insn::ResumeIsReturn(t) => {
                if self.frames[fi].resume_return {
                    self.frames[fi].resume_return = false;
                    self.jump(fi, t);
                }
            }
            Insn::Await => return Ok(Flow::Await(self.acc(fi))),
            Insn::DynamicImport { options } => {
                let spec = self.acc(fi);
                let opts = self.reg(fi, options);
                let sm = self.frames[fi].script_or_module;
                let p = self.dynamic_import(sm, spec, opts)?;
                self.set_acc(fi, p);
            }
            Insn::ImportMeta => {
                let sm = self.frames[fi].script_or_module;
                let v = self.import_meta(sm);
                self.set_acc(fi, v);
            }
        }
        Ok(Flow::Next)
    }

    /// ToBoolean with the IsHTMLDDA special case.
    pub fn truthy(&self, v: &Value) -> bool {
        match v {
            Value::Object(o) => !self.obj(*o).html_dda,
            v => v.to_boolean(),
        }
    }

    fn unary_op(&mut self, op: UnOp, v: &Value) -> JsResult<Value> {
        Ok(match op {
            UnOp::Not => Value::Bool(!self.truthy(v)),
            UnOp::TypeOf => Value::str(self.type_of(v)),
            UnOp::ToString => Value::String(self.to_string(v)?),
            UnOp::ToPropertyKey => self.to_property_key(v)?.to_value(),
            UnOp::ToObject => Value::Object(self.to_object(v)?),
            UnOp::Plus => Value::Number(self.to_number(v)?),
            UnOp::Neg | UnOp::BitNot | UnOp::ToNumeric | UnOp::Inc | UnOp::Dec => {
                match self.to_numeric(v)? {
                    Numeric::Number(n) => Value::Number(match op {
                        UnOp::Neg => -n,
                        UnOp::BitNot => f64::from(!crate::conv::f64_to_int32(n)),
                        UnOp::Inc => n + 1.0,
                        UnOp::Dec => n - 1.0,
                        _ => n,
                    }),
                    Numeric::BigInt(b) => Value::BigInt(Rc::new(match op {
                        UnOp::Neg => b.neg(),
                        UnOp::BitNot => b.bitnot(),
                        UnOp::Inc => b.add(&BigInt::from_i64(1)),
                        UnOp::Dec => b.sub(&BigInt::from_i64(1)),
                        _ => (*b).clone(),
                    })),
                }
            }
        })
    }

    fn call_inline(
        &mut self,
        fi: usize,
        callee: Value,
        this: Value,
        args: Vec<Value>,
    ) -> JsResult<Flow> {
        if let Value::Object(o) = &callee
            && let ObjectKind::Function(fd) = &self.obj(*o).kind
            && runs_inline(&fd.code)
        {
            if matches!(
                fd.code.kind,
                CodeKind::ClassConstructor | CodeKind::DerivedConstructor
            ) {
                return Err(self.type_error("Class constructor cannot be invoked without 'new'"));
            }
            let frame = self.prepare_frame(*o, this, args, Value::Undefined, false)?;
            self.push_frame(frame)?;
            return Ok(Flow::Next);
        }
        let v = self.call(&callee, this, &args)?;
        self.set_acc(fi, v);
        Ok(Flow::Next)
    }

    fn construct_inline(&mut self, fi: usize, callee: Value, args: Vec<Value>) -> JsResult<Flow> {
        if let Value::Object(o) = &callee
            && let ObjectKind::Function(fd) = &self.obj(*o).kind
            && fd.code.is_constructor
            && fd.code.kind != CodeKind::DerivedConstructor
        {
            let o = *o;
            let this = self.ordinary_create_from_constructor(o, |i| i.object_prototype)?;
            let frame = self.prepare_frame(o, Value::Object(this), args, Value::Object(o), true)?;
            self.push_frame(frame)?;
            return Ok(Flow::Next);
        }
        if !self.is_constructor(&callee) {
            return Err(self.type_error("not a constructor"));
        }
        let v = self.construct(&callee, &args, None)?;
        self.set_acc(fi, v);
        Ok(Flow::Next)
    }

    fn super_call(&mut self, ctor: Value, new_target: Value, args: &[Value]) -> JsResult<Value> {
        if !self.is_constructor(&ctor) {
            return Err(self.type_error("Super constructor is not a constructor"));
        }
        let nt = new_target.as_object();
        self.construct(&ctor, args, nt)
    }

    /// The elements of an array created by the compiler (spread arguments).
    pub(crate) fn array_values(&self, v: &Value) -> Vec<Value> {
        let Value::Object(o) = v else {
            return Vec::new();
        };
        let obj = self.obj(*o);
        let len = match obj.kind {
            ObjectKind::Array { length, .. } => length as usize,
            _ => 0,
        };
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            out.push(
                obj.props
                    .get_data(&self.shapes, &PropertyKey::Index(i as u32))
                    .unwrap_or_default(),
            );
        }
        out
    }

    fn get_named_ic(&mut self, fi: usize, o: &Value, name: u32, ic: u32) -> JsResult<Value> {
        if let Value::Object(obj) = o {
            let cached = self.frames[fi].code.ics[ic as usize].get();
            let ob = self.obj(*obj);
            if let Some(shape) = ob.props.shape()
                && (cached >> 32) as u32 == shape
                && plain_for_ic(&ob.kind)
                && let Some(v) = ob.props.slot_value(cached as u32)
            {
                return Ok(v.clone());
            }
        }
        let key = self.key_const(fi, name);
        let v = self.get_v(o, &key)?;
        if let Value::Object(obj) = o {
            let ob = self.obj(*obj);
            if plain_for_ic(&ob.kind)
                && let Some(shape) = ob.props.shape()
                && let Some((slot, a)) = ob.props.shaped_slot(&self.shapes, &key)
                && a & crate::shape::attrs::ACCESSOR == 0
            {
                self.frames[fi].code.ics[ic as usize]
                    .set((u64::from(shape) << 32) | u64::from(slot));
            }
        }
        Ok(v)
    }

    fn set_named_ic(&mut self, fi: usize, o: &Value, name: u32, ic: u32, v: Value) -> JsResult<()> {
        if let Value::Object(obj) = o {
            let cached = self.frames[fi].code.ics[ic as usize].get();
            let ob = self.obj(*obj);
            if let Some(shape) = ob.props.shape()
                && (cached >> 32) as u32 == shape
                && plain_for_ic(&ob.kind)
            {
                let obj = *obj;
                if self
                    .obj_mut(obj)
                    .props
                    .set_slot_value(cached as u32, v.clone())
                {
                    return Ok(());
                }
            }
        }
        let key = self.key_const(fi, name);
        let strict = self.frames[fi].code.strict;
        self.set_v(o, key.clone(), v, strict)?;
        if let Value::Object(obj) = o {
            let ob = self.obj(*obj);
            if plain_for_ic(&ob.kind)
                && let Some(shape) = ob.props.shape()
                && let Some((slot, a)) = ob.props.shaped_slot(&self.shapes, &key)
                && a & crate::shape::attrs::ACCESSOR == 0
                && a & crate::shape::attrs::WRITABLE != 0
            {
                self.frames[fi].code.ics[ic as usize]
                    .set((u64::from(shape) << 32) | u64::from(slot));
            }
        }
        Ok(())
    }

    fn get_keyed(&mut self, o: &Value, k: &Value) -> JsResult<Value> {
        if let (Value::Object(obj), Value::Number(n)) = (o, k)
            && *n >= 0.0
            && n.fract() == 0.0
            && *n < 4294967295.0
        {
            let ob = self.obj(*obj);
            if matches!(ob.kind, ObjectKind::Array { .. } | ObjectKind::Ordinary)
                && let Some(d) = ob.props.dense()
                && let Some(v) = d.get(*n as usize)
                && !matches!(v, Value::Empty)
            {
                return Ok(v.clone());
            }
        }
        if o.is_nullish() {
            let ks = match k {
                Value::Symbol(_) => JsStr::from("symbol"),
                _ => self.to_string(k).unwrap_or_else(|_| JsStr::empty()),
            };
            return Err(self.type_error(&format!(
                "Cannot read properties of {} (reading '{}')",
                if o.is_undefined() {
                    "undefined"
                } else {
                    "null"
                },
                ks
            )));
        }
        let key = self.to_property_key(k)?;
        self.get_v(o, &key)
    }

    fn set_keyed(&mut self, o: &Value, k: &Value, v: Value, strict: bool) -> JsResult<()> {
        if let (Value::Object(obj), Value::Number(n)) = (o, k)
            && *n >= 0.0
            && n.fract() == 0.0
            && *n < 4294967295.0
        {
            let i = *n as u32;
            let obj = *obj;
            let ob = self.obj_mut(obj);
            if let ObjectKind::Array { length, .. } = ob.kind
                && i < length
                && ob.extensible
                && let Some(d) = ob.props.dense_mut()
                && let Some(slot) = d.get_mut(i as usize)
                && !matches!(slot, Value::Empty)
            {
                *slot = v;
                return Ok(());
            }
        }
        if o.is_nullish() {
            return Err(self.type_error(&format!(
                "Cannot set properties of {}",
                if o.is_undefined() {
                    "undefined"
                } else {
                    "null"
                }
            )));
        }
        let key = self.to_property_key(k)?;
        self.set_v(o, key, v, strict)
    }
}

fn plain_for_ic(kind: &ObjectKind) -> bool {
    if let ObjectKind::Host(h) = kind {
        return h.class.exotic.is_none();
    }
    matches!(
        kind,
        ObjectKind::Ordinary
            | ObjectKind::Function(_)
            | ObjectKind::Native(_)
            | ObjectKind::Array { .. }
            | ObjectKind::Error(_)
            | ObjectKind::Promise(_)
            | ObjectKind::Map(_)
            | ObjectKind::Set(_)
    )
}
