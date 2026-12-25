//! Function objects, calls and construction, classes and private names
//! ([§10.2](https://tc39.es/ecma262/#sec-ecmascript-function-objects),
//! [§15.7](https://tc39.es/ecma262/#sec-class-definitions)).

use std::rc::Rc;

use oxide_js_bytecode::code::{CodeBlock, CodeKind, MethodKind};

use crate::interp::{Frame, runs_inline};
use crate::object::{FunctionData, JsObject, ObjectKind, PrivateElement, RealmId};
use crate::props::PropertyDescriptor;
use crate::realm::Intrinsics;
use crate::shape::{PropertyMap, ShapeId, Slot, attrs};
use crate::value::{EnvRef, JsStr, ObjRef, PropertyKey, RawValue, Symbol, Value};
use crate::vm::{JsResult, Vm};

impl Vm {
    /// PrepareForOrdinaryCall + OrdinaryCallBindThis.
    pub(crate) fn prepare_frame(
        &mut self,
        func: ObjRef,
        this: Value,
        args: Vec<Value>,
        new_target: Value,
        construct: bool,
    ) -> JsResult<Frame> {
        let ObjectKind::Function(fd) = &self.obj_for_kind(func).kind else {
            return Err(self.type_error("not a bytecode function"));
        };
        let mut code = fd.code.clone();
        let env = fd.env;
        let realm = fd.realm;
        let sm = fd.script_or_module;
        if code.lazy.is_some() {
            code = self.compile_lazy(func, &code)?;
        }
        let this = if code.kind == CodeKind::Arrow || code.strict || construct {
            this
        } else {
            match this {
                Value::Undefined | Value::Null | Value::Empty => {
                    Value::Object(self.realms[realm as usize].global_this)
                }
                Value::Object(o) => Value::Object(o),
                v => {
                    let saved = self.realm;
                    self.realm = realm;
                    let o = self.to_object(&v);
                    self.realm = saved;
                    Value::Object(o?)
                }
            }
        };
        let n = code.num_regs as usize;
        Ok(Frame {
            code,
            pc: 0,
            acc: Value::Undefined,
            regs: vec![Value::Undefined; n],
            env,
            env_depth: 0,
            args,
            this,
            new_target,
            func: Some(func),
            realm,
            construct,
            resume_return: false,
            script_or_module: sm,
        })
    }

    /// The compiled code of lazily compiled function `func` (whose code is
    /// the stub `stub`): compiles it on the first call and stores it in the
    /// function object (see `oxide_js_bytecode::LazyCode`).
    #[cold]
    #[inline(never)]
    pub(crate) fn compile_lazy(
        &mut self,
        func: ObjRef,
        stub: &Rc<CodeBlock>,
    ) -> JsResult<Rc<CodeBlock>> {
        let Some(lazy) = &stub.lazy else {
            return Ok(stub.clone());
        };
        let traced = crate::trace::active().map(|h| (h, std::time::Instant::now()));
        let logged = (crate::evlog::enabled() && lazy.compiled().is_none()).then(|| {
            (
                std::time::Instant::now(),
                oxide_js_bytecode::rebuilt_trees().1,
            )
        });
        let code = match lazy.compile() {
            Ok(c) => c,
            Err(e) => return Err(self.throw_error(crate::vm::ErrorType::Syntax, &e.message)),
        };
        if let Some((start, rebuilt)) = logged {
            crate::evlog::event(
                "lazy_compile",
                format_args!(
                    "insns={}\tbytes={}\tfuncs={}\treparse_ms={:.3}\tms={:.3}",
                    code.insns.len(),
                    stub.span.1.saturating_sub(stub.span.0),
                    code.consts
                        .iter()
                        .filter(|c| matches!(c, oxide_js_bytecode::Constant::Function(_)))
                        .count(),
                    (oxide_js_bytecode::rebuilt_trees().1 - rebuilt) as f64 / 1e6,
                    crate::evlog::ms(start.elapsed())
                ),
            );
        }
        if let Some((h, start)) = traced {
            (h.record)(
                crate::trace::EngineWork::CompileFunction,
                start,
                std::time::Instant::now(),
                &stub.name.to_rust_string(),
                (stub.span.1.saturating_sub(stub.span.0)) as usize,
            );
        }
        if let ObjectKind::Function(fd) = &mut self.obj_mut(func).kind {
            fd.code = code.clone();
        }
        Ok(code)
    }

    /// Call(F, V, argumentsList).
    /// `OXJS_IC_STATS`: counts a bytecode function called back through
    /// [`Vm::call`], under the name of the native function running (a
    /// built-in such as `map`; `<none>` for promise jobs, timers and the
    /// embedder).
    #[cold]
    #[inline(never)]
    pub(crate) fn count_callback(&self) {
        let name = match crate::icstats::native() {
            Some(h) => {
                let key = PropertyKey::from_static("name");
                match self
                    .try_obj(ObjRef(h))
                    .and_then(|ob| ob.props.get_data(&self.shapes, &key))
                {
                    Some(Value::String(s)) => s.to_rust_string(),
                    _ => "<native>".to_owned(),
                }
            }
            None => "<none>".to_owned(),
        };
        crate::icstats::named(crate::icstats::C::Callback, &name);
    }

    pub fn call(&mut self, f: &Value, this: Value, args: &[Value]) -> JsResult<Value> {
        let Value::Object(o) = f else {
            return Err(self.type_error("not a function"));
        };
        let o = *o;
        enum K {
            Bytecode(Rc<CodeBlock>),
            Native(crate::object::NativeFn, RealmId),
            Bound(ObjRef, Value, Vec<Value>),
            Proxy,
            None,
        }
        let k = match &self.obj_for_kind(o).kind {
            ObjectKind::Function(fd) => K::Bytecode(fd.code.clone()),
            ObjectKind::Native(n) => K::Native(n.f, n.realm),
            ObjectKind::Bound(b) => K::Bound(b.target, b.this.clone(), b.args.clone()),
            ObjectKind::Proxy(p) if p.callable => K::Proxy,
            _ => K::None,
        };
        match k {
            K::Bytecode(code) => {
                if matches!(
                    code.kind,
                    CodeKind::ClassConstructor | CodeKind::DerivedConstructor
                ) {
                    return Err(
                        self.type_error("Class constructor cannot be invoked without 'new'")
                    );
                }
                if code.is_generator {
                    return self.start_generator(o, this, args);
                }
                if code.is_async {
                    return self.start_async_function(o, this, args);
                }
                debug_assert!(runs_inline(&code));
                let fast = crate::interp::callback_enabled();
                if crate::icstats::on() {
                    self.count_callback();
                    // Calls back from the callback's own code are its own.
                    let prev = crate::icstats::set_native(None);
                    let r = if fast {
                        self.call_bytecode_once(o, &this, args)
                    } else {
                        self.run_function(o, this, args, Value::Undefined, false)
                    };
                    crate::icstats::set_native(prev);
                    return r;
                }
                if fast {
                    return self.call_bytecode_once(o, &this, args);
                }
                self.run_function(o, this, args, Value::Undefined, false)
            }
            K::Native(f, realm) => self.call_native(o, f, realm, this, args, None),
            K::Bound(target, bthis, mut bargs) => {
                self.check_stack()?;
                bargs.extend_from_slice(args);
                self.call(&Value::Object(target), bthis, &bargs)
            }
            K::Proxy => self.proxy_call(o, this, args),
            K::None => Err(self.type_error("not a function")),
        }
    }

    /// Construct(F, argumentsList, newTarget).
    pub fn construct(
        &mut self,
        f: &Value,
        args: &[Value],
        new_target: Option<ObjRef>,
    ) -> JsResult<Value> {
        let Value::Object(o) = f else {
            return Err(self.type_error("not a constructor"));
        };
        let o = *o;
        let nt = new_target.unwrap_or(o);
        enum K {
            Bytecode(Rc<CodeBlock>),
            Native(crate::object::NativeFn, RealmId, bool),
            Bound(ObjRef, Vec<Value>),
            Proxy,
            None,
        }
        let k = match &self.obj_for_kind(o).kind {
            ObjectKind::Function(fd) => K::Bytecode(fd.code.clone()),
            ObjectKind::Native(n) => K::Native(n.f, n.realm, n.is_constructor),
            ObjectKind::Bound(b) => K::Bound(b.target, b.args.clone()),
            ObjectKind::Proxy(p) if p.constructor => K::Proxy,
            _ => K::None,
        };
        match k {
            K::Bytecode(code) => {
                if !code.is_constructor {
                    return Err(self.type_error("not a constructor"));
                }
                let this = if code.kind == CodeKind::DerivedConstructor {
                    Value::Empty
                } else {
                    Value::Object(
                        self.ordinary_create_from_constructor(nt, |i| i.object_prototype)?,
                    )
                };
                self.run_function(o, this, args, Value::Object(nt), true)
            }
            K::Native(f, realm, true) => {
                self.call_native(o, f, realm, Value::Undefined, args, Some(nt))
            }
            K::Bound(target, mut bargs) => {
                self.check_stack()?;
                bargs.extend_from_slice(args);
                let nt = if nt == o { target } else { nt };
                self.construct(&Value::Object(target), &bargs, Some(nt))
            }
            K::Proxy => self.proxy_construct(o, args, nt),
            _ => Err(self.type_error("not a constructor")),
        }
    }

    /// GetFunctionRealm.
    pub fn get_function_realm(&mut self, f: ObjRef) -> JsResult<RealmId> {
        let mut cur = f;
        loop {
            match &self.obj_for_kind(cur).kind {
                ObjectKind::Function(fd) => return Ok(fd.realm),
                ObjectKind::Native(n) => return Ok(n.realm),
                ObjectKind::Bound(b) => cur = b.target,
                ObjectKind::Proxy(p) => match p.target {
                    Some(t) => cur = t,
                    None => {
                        return Err(self.type_error("Cannot perform operation on a revoked proxy"));
                    }
                },
                _ => return Ok(self.realm),
            }
        }
    }

    /// GetPrototypeFromConstructor.
    pub fn get_prototype_from_constructor(
        &mut self,
        ctor: ObjRef,
        default: fn(&Intrinsics) -> ObjRef,
    ) -> JsResult<ObjRef> {
        // Fast path: a closure still with the shape it was created with
        // keeps its data property `prototype` in slot 2.
        if let Some((_, ctor_shape, _)) = self.closure_shapes {
            if self.proto_pending(ctor) {
                return Ok(self.materialize_proto(ctor));
            }
            let ob = self.obj(ctor);
            let slot = match ob.props.shape().map(|s| self.shapes.layout(s)) {
                Some(s) if s == ctor_shape => Some(2),
                Some(s) if s == self.sloppy_shapes.2 => Some(4),
                _ => None,
            };
            if let Some(slot) = slot
                && let Some(p) = ob.props.slot_raw(slot).and_then(|r| r.as_object())
            {
                return Ok(p);
            }
        }
        let key = self.keys.prototype.clone();
        let p = self.get(ctor, &key, &Value::Object(ctor))?;
        if let Value::Object(p) = p {
            return Ok(p);
        }
        let realm = self.get_function_realm(ctor)?;
        Ok(default(&self.realms[realm as usize].intrinsics))
    }

    /// GetPrototypeFromConstructor for a named extra intrinsic.
    pub fn get_prototype_from_constructor_named(
        &mut self,
        ctor: ObjRef,
        name: &str,
    ) -> JsResult<ObjRef> {
        let p = self.get(
            ctor,
            &PropertyKey::from_static("prototype"),
            &Value::Object(ctor),
        )?;
        if let Value::Object(p) = p {
            return Ok(p);
        }
        let realm = self.get_function_realm(ctor)?;
        let i = &self.realms[realm as usize].intrinsics;
        Ok(i.extra.get(name).copied().unwrap_or(i.object_prototype))
    }

    /// OrdinaryCreateFromConstructor (ordinary object).
    pub fn ordinary_create_from_constructor(
        &mut self,
        ctor: ObjRef,
        default: fn(&Intrinsics) -> ObjRef,
    ) -> JsResult<ObjRef> {
        let proto = self.get_prototype_from_constructor(ctor, default)?;
        if self.gc_counters.is_some() {
            self.count_receiver_of(ctor);
        }
        if let ObjectKind::Function(f) = &self.obj_for_kind(ctor).kind {
            let code = f.code.clone();
            return Ok(self.new_receiver(&code, proto));
        }
        Ok(self.alloc_fresh(
            proto,
            ObjectKind::Ordinary,
            crate::shape::Elements::Dense(Vec::new()),
        ))
    }

    /// Creates a function object for a code block (InstantiateFunctionObject /
    /// closure creation).
    ///
    /// A lazy stub whose body an earlier closure already compiled is
    /// replaced by that body: the closure then looks like one that has run
    /// (what [`Vm::compile_lazy`] makes of it at its first call), so the
    /// compiled tiers' direct calls and the VM's fast call paths, which
    /// guard on a compiled code block, take a closure created afresh each
    /// time its enclosing function runs from its first call on.
    pub(crate) fn create_closure(
        &mut self,
        code: Rc<CodeBlock>,
        env: EnvRef,
        sm: Option<u32>,
    ) -> ObjRef {
        let code = match code.lazy.as_ref().and_then(|l| l.compiled()) {
            Some(c) => c,
            None => code,
        };
        let i = self.intrinsics();
        let proto = match (code.is_async, code.is_generator) {
            (false, false) => i.function_prototype,
            (false, true) => i.generator_function_prototype,
            (true, false) => i.async_function_prototype,
            (true, true) => i.async_generator_function_prototype,
        };
        let gen_proto = if code.is_generator {
            Some(if code.is_async {
                i.async_generator_prototype
            } else {
                i.generator_prototype
            })
        } else {
            None
        };
        let length = code.length;
        let name = code.name.clone();
        let is_ctor = code.is_constructor
            && !matches!(
                code.kind,
                CodeKind::ClassConstructor | CodeKind::DerivedConstructor
            );
        let (plain_shape, _, _) = self.closure_shapes();
        // Functions with a `prototype` property get it on first use (see
        // `proto_pending`): most never use it. So do the `arguments` and
        // `caller` properties of sloppy ordinary functions.
        let with_proto = gen_proto.is_some() || is_ctor;
        let sloppy = is_sloppy_function(&code);
        let name = self.shapes.prims.raw_heap(&Value::String(name));
        // `length` and `name`: in the cell.
        let slots = [RawValue::Number(f64::from(length)), name];
        let data = self.shapes.bufs.function(FunctionData {
            code,
            env,
            realm: self.realm,
            home: None,
            script_or_module: sm,
            class: None,
        });
        let shape = if sloppy {
            self.lazy_sloppy_shape
        } else if with_proto {
            self.lazy_proto_shape
        } else {
            plain_shape
        };
        // Built in its cell (not built here, then copied there), with the
        // shape for its prototype (`Vm::alloc`).
        let shapes = &mut self.shapes;
        let shape = shapes.with_proto(shape, Some(proto));
        let h = self.heap.alloc_with(|| {
            crate::heap::Cell::Object(JsObject {
                proto: Some(proto),
                extensible: true,
                props: PropertyMap::from_shape(shapes, shape, &slots),
                kind: ObjectKind::Function(data),
                privates: crate::object::PrivateElements::default(),
                html_dda: false,
            })
        });
        self.allocated(h)
    }

    /// Whether `o` is a closure whose `prototype` property is pending.
    ///
    /// Ordinary and generator functions are created without their
    /// `prototype` object, with the shape `lazy_proto_shape`: `length` and
    /// `name` like any closure, but distinct from the shape of functions
    /// without `prototype`. The property is created ("materialized") with
    /// the value MakeConstructor / the generator steps of
    /// InstantiateOrdinaryFunctionObject would have given it the first time
    /// anything could observe it: a lookup of `prototype` (`[[Get]]`,
    /// `[[GetOwnProperty]]`, `[[HasProperty]]`, `[[Set]]`, also on a
    /// prototype chain), any other change of the object's own properties
    /// (so `prototype` keeps its place after `length` and `name` in
    /// `[[OwnPropertyKeys]]` order), `[[OwnPropertyKeys]]`, `[[Delete]]`
    /// and `[[Construct]]`. Inline caches only ever record the shape after
    /// these paths ran, and the pending shape has no transitions (stores
    /// that add properties materialize first), so cached accesses of other
    /// keys on pending closures are correct as they are.
    ///
    /// Sloppy ordinary functions (not strict, not arrows, methods, classes,
    /// generators or async) have the pending shape `lazy_sloppy_shape`
    /// instead: besides `prototype`, they get the non-writable,
    /// non-configurable own data properties `arguments` and `caller` (value
    /// null) that web pages expect of them (as in V8 and SpiderMonkey; an
    /// extension ECMAScript allows for sloppy functions only, §17.1). The
    /// lookup of either key materializes all three, in the order `length`,
    /// `name`, `arguments`, `caller`, `prototype`.
    #[inline]
    pub(crate) fn proto_pending(&self, o: ObjRef) -> bool {
        let s = self.shape_of(o).map(|s| self.shapes.layout(s));
        s == Some(self.lazy_proto_shape) || s == Some(self.lazy_sloppy_shape)
    }

    /// Whether the `prototype` object of closure `f` has not been created
    /// yet (closures get it on first use; diagnostics and tests).
    pub fn prototype_pending(&self, f: ObjRef) -> bool {
        self.proto_pending(f)
    }

    /// Whether `o` is pending (see [`Vm::proto_pending`]) and `key` is
    /// `prototype`.
    #[inline]
    pub(crate) fn proto_pending_key(&self, o: ObjRef, key: &PropertyKey) -> bool {
        let s = self.obj(o).props.shape().map(|s| self.shapes.layout(s));
        if s == Some(self.lazy_proto_shape) {
            *key == self.keys.prototype
        } else if s == Some(self.lazy_sloppy_shape) {
            *key == self.keys.prototype || *key == self.keys.caller || *key == self.keys.arguments
        } else {
            false
        }
    }

    /// Creates the pending `prototype` property of closure `f` (see
    /// [`Vm::proto_pending`]) with `value`, or with a new prototype object.
    /// Returns the value's object.
    pub(crate) fn materialize_proto_with(&mut self, f: ObjRef, value: Option<Value>) -> Value {
        let (_, ctor_shape, proto_shape) = self.closure_shapes();
        let v = match value {
            Some(v) => v,
            None => {
                let (gen_kind, realm) = match &self.obj_for_kind(f).kind {
                    ObjectKind::Function(fd) => (
                        fd.code.is_generator.then_some(fd.code.is_async),
                        fd.realm as usize,
                    ),
                    _ => (None, self.realm as usize),
                };
                let i = &self.realms[realm].intrinsics;
                let p = match gen_kind {
                    Some(is_async) => {
                        let gp = if is_async {
                            i.async_generator_prototype
                        } else {
                            i.generator_prototype
                        };
                        self.alloc(JsObject::new(Some(gp), ObjectKind::Ordinary))
                    }
                    None => {
                        let mut po = JsObject::new(Some(i.object_prototype), ObjectKind::Ordinary);
                        po.props = PropertyMap::from_shape(
                            &mut self.shapes,
                            proto_shape,
                            &[RawValue::Object(f)],
                        );
                        self.alloc(po)
                    }
                };
                Value::Object(p)
            }
        };
        let lazy = self.lazy_proto_shape;
        let lazy_sloppy = self.lazy_sloppy_shape;
        let (args_shape, caller_shape, sloppy_shape) = self.sloppy_shapes;
        let (o, shapes) = self.obj_mut_storing_shapes(f, &v);
        let props = &mut o.props;
        if !props.push_shaped_layout(shapes, lazy, ctor_shape, Slot::Data(v.clone()))
            && props.push_shaped_layout(shapes, lazy_sloppy, args_shape, Slot::Data(Value::Null))
        {
            props.push_shaped_layout(shapes, args_shape, caller_shape, Slot::Data(Value::Null));
            props.push_shaped_layout(shapes, caller_shape, sloppy_shape, Slot::Data(v.clone()));
        }
        v
    }

    /// The current value of the own `caller` or `arguments` property of
    /// sloppy function `f` (see [`Vm::proto_pending`]), `None` for other
    /// objects and keys. While `f` runs, `f.arguments` is a new arguments
    /// object with the arguments of its innermost activation and
    /// `f.caller` the function that called it, if that is a sloppy
    /// function too (never a strict one, ECMAScript §17.1); `null`
    /// otherwise, as in V8. Only `[[Get]]` sees these values:
    /// `[[GetOwnProperty]]` reports the properties' stored `null`, keeping
    /// the invariant that a non-writable, non-configurable data property
    /// never changes its value (test262
    /// `built-ins/Object/internals/DefineOwnProperty/consistent-value-*`).
    /// Inline caches do not cache these properties (see
    /// `Vm::dynamic_function_key`).
    pub(crate) fn sloppy_function_property(
        &mut self,
        f: ObjRef,
        key: &PropertyKey,
    ) -> Option<Value> {
        match &self.obj_for_kind(f).kind {
            ObjectKind::Function(fd) if is_sloppy_function(&fd.code) => {}
            _ => return None,
        }
        let is_args = *key == self.keys.arguments;
        if !is_args && *key != self.keys.caller {
            return None;
        }
        // The innermost activation of `f` and the frame below it, virtual
        // frames of optimized code included (design-jsir.md §14.25).
        let (found, below) = {
            let mut walk = self.frames_top_down();
            let Some(found) = walk.by_ref().find(|fr| fr.func == Some(f)) else {
                return Some(Value::Null);
            };
            (found, walk.next().and_then(|fr| fr.func))
        };
        if is_args {
            let o = match found.at {
                crate::jit::WalkAt::Frame(fi) => self.create_arguments_object(fi, None),
                crate::jit::WalkAt::Virtual { args, argc } => {
                    let mut vals = self.shapes.bufs.values.take(argc);
                    for i in args..args + argc {
                        let v = self.shapes.prims.val(&self.stack[i]);
                        vals.push(v);
                    }
                    self.create_arguments_from(vals, None, None, None)
                }
            };
            self.define_value(o, "callee", Value::Object(f), attrs::WC);
            return Some(Value::Object(o));
        }
        let caller = below.filter(
            |&g| matches!(&self.obj_for_kind(g).kind, ObjectKind::Function(fd) if !fd.code.strict),
        );
        Some(caller.map_or(Value::Null, Value::Object))
    }

    /// Whether loads of `key` from an object of `kind` must not be cached:
    /// the `caller` and `arguments` of functions change while they run.
    pub(crate) fn dynamic_function_key(&self, kind: &ObjectKind, key: &PropertyKey) -> bool {
        matches!(kind, ObjectKind::Function(fd) if is_sloppy_function(&fd.code))
            && (*key == self.keys.caller || *key == self.keys.arguments)
    }

    /// Creates the pending `prototype` object of closure `f` (see
    /// [`Vm::proto_pending`]) and returns it.
    pub(crate) fn materialize_proto(&mut self, f: ObjRef) -> ObjRef {
        match self.materialize_proto_with(f, None) {
            Value::Object(p) => p,
            _ => f,
        }
    }

    /// The shapes of fresh closures and their prototype objects (see
    /// `Vm::closure_shapes`).
    fn closure_shapes(&mut self) -> (ShapeId, ShapeId, ShapeId) {
        if let Some(s) = self.closure_shapes {
            return s;
        }
        let k = self.keys.clone();
        let len = self.shapes.transition_to(0, &k.length, attrs::CONFIGURABLE);
        let plain = self.shapes.transition_to(len, &k.name, attrs::CONFIGURABLE);
        let ctor = self
            .shapes
            .transition_to(plain, &k.prototype, attrs::WRITABLE);
        let proto = self.shapes.transition_to(0, &k.constructor, attrs::WC);
        let s = (plain, ctor, proto);
        self.closure_shapes = Some(s);
        self.lazy_proto_shape = self.shapes.fork(plain);
        self.lazy_sloppy_shape = self.shapes.fork(plain);
        let args = self.shapes.transition_to(plain, &k.arguments, 0);
        let caller = self.shapes.transition_to(args, &k.caller, 0);
        let sloppy = self
            .shapes
            .transition_to(caller, &k.prototype, attrs::WRITABLE);
        self.sloppy_shapes = (args, caller, sloppy);
        s
    }

    /// SetFunctionName ([§10.2.9](https://tc39.es/ecma262/#sec-setfunctionname)).
    pub fn set_function_name(&mut self, f: ObjRef, key: &PropertyKey, prefix: Option<&str>) {
        // A method's closure is created with the name of its code, usually
        // the key it is defined with (`m() {}`): nothing to change then.
        if prefix.is_none()
            && let PropertyKey::String(s) = key
            && let Some(Value::String(cur)) =
                self.obj(f).props.get_data(&self.shapes, &self.keys.name)
            && (cur.ptr_eq(s) || cur == *s)
            && self.obj(f).props.attrs(&self.shapes, &self.keys.name) == Some(attrs::CONFIGURABLE)
        {
            return;
        }
        let mut name = match key {
            PropertyKey::Symbol(s) => {
                if s.0.private {
                    s.description().cloned().unwrap_or_else(JsStr::empty)
                } else {
                    match s.description() {
                        Some(d) => {
                            let mut v: Vec<u16> = "[".encode_utf16().collect();
                            v.extend_from_slice(d.units());
                            v.push(u16::from(b']'));
                            JsStr::from_vec(v)
                        }
                        None => JsStr::empty(),
                    }
                }
            }
            k => k.to_js_string(),
        };
        if let Some(p) = prefix {
            name = JsStr::from(format!("{p} ")).concat(&name);
        }
        self.define_value(f, "name", Value::String(name), attrs::CONFIGURABLE);
    }

    /// Sets `[[HomeObject]]`.
    pub(crate) fn set_home_object(&mut self, f: ObjRef, home: ObjRef) {
        if let ObjectKind::Function(fd) = &mut self.obj_mut(f).kind {
            fd.home = Some(home);
        }
    }

    /// DefineMethodProperty / accessor definition for object literals and classes.
    pub(crate) fn define_method_property(
        &mut self,
        o: ObjRef,
        key: PropertyKey,
        f: ObjRef,
        kind: MethodKind,
        enumerable: bool,
    ) -> JsResult<()> {
        self.set_home_object(f, o);
        let prefix = match kind {
            MethodKind::Method => None,
            MethodKind::Getter => Some("get"),
            MethodKind::Setter => Some("set"),
        };
        self.set_function_name(f, &key, prefix);
        let desc = match kind {
            MethodKind::Method => PropertyDescriptor {
                value: Some(Value::Object(f)),
                writable: Some(true),
                enumerable: Some(enumerable),
                configurable: Some(true),
                ..Default::default()
            },
            MethodKind::Getter => PropertyDescriptor {
                get: Some(Value::Object(f)),
                enumerable: Some(enumerable),
                configurable: Some(true),
                ..Default::default()
            },
            MethodKind::Setter => PropertyDescriptor {
                set: Some(Value::Object(f)),
                enumerable: Some(enumerable),
                configurable: Some(true),
                ..Default::default()
            },
        };
        self.define_property_or_throw(o, key, desc)
    }

    /// DefinePropertyOrThrow.
    pub fn define_property_or_throw(
        &mut self,
        o: ObjRef,
        key: PropertyKey,
        desc: PropertyDescriptor,
    ) -> JsResult<()> {
        let k = key.clone();
        if !self.define_own_property(o, key, desc)? {
            let k = k.to_js_string();
            return Err(self.type_error(&format!("Cannot redefine property: {k}")));
        }
        Ok(())
    }

    /// CreateDataProperty.
    pub fn create_data_property(
        &mut self,
        o: ObjRef,
        key: PropertyKey,
        v: Value,
    ) -> JsResult<bool> {
        self.define_own_property(o, key, PropertyDescriptor::data(v, attrs::WEC))
    }

    /// CreateDataPropertyOrThrow.
    pub fn create_data_property_or_throw(
        &mut self,
        o: ObjRef,
        key: PropertyKey,
        v: Value,
    ) -> JsResult<()> {
        // The key's text only for the error (formatting it for every
        // definition cost an allocation per array element in `map`).
        let k = key.clone();
        if !self.create_data_property(o, key, v)? {
            let k = k.to_js_string();
            return Err(self.type_error(&format!("Cannot define property {k}")));
        }
        Ok(())
    }

    /// Appends to an array literal under construction.
    pub(crate) fn array_push_raw(&mut self, a: ObjRef, v: Value) {
        let len = match self.obj_for_kind(a).kind {
            ObjectKind::Array { length, .. } => length,
            _ => return,
        };
        // A packed array (the literal being built): the value goes at the
        // end of its dense elements, which is what defining index `len`
        // does there (no realm setup is batching its properties, and an
        // Array never has a pending `prototype`).
        if self.shapes.building == 0 && len < u32::MAX - 1 {
            let ob = self.obj_for_kind(a);
            if ob.extensible
                && matches!(
                    ob.kind,
                    ObjectKind::Array {
                        length_writable: true,
                        ..
                    }
                )
                && ob.props.dense().is_some_and(|d| d.len() == len as usize)
            {
                let r = self.shapes.prims.raw_heap(&v);
                let ob = self.obj_mut_storing(a, &v);
                if let Some(d) = ob.props.dense_mut() {
                    d.push(r);
                    if let ObjectKind::Array { length, .. } = &mut ob.kind {
                        *length = len + 1;
                    }
                    return;
                }
            }
        }
        self.define_value(a, PropertyKey::Index(len), v, attrs::WEC);
        if let ObjectKind::Array { length, .. } = &mut self.obj_mut(a).kind {
            *length = len + 1;
        }
    }

    /// Appends all values of an iterable to an array literal.
    pub(crate) fn array_spread(&mut self, a: ObjRef, src: &Value) -> JsResult<()> {
        // A packed array iterated the built-in way (checked as
        // `GetIterator` checks it): its elements, which is all the
        // protocol would read, with no code run between the steps.
        if let Value::Object(s) = src
            && *s != a
            && self.spread_packed(a, *s)
        {
            return Ok(());
        }
        let (it, next) = self.get_iterator(src)?;
        loop {
            match self.iterator_step_value(&it, &next)? {
                Some(v) => self.array_push_raw(a, v),
                None => return Ok(()),
            }
        }
    }

    /// [`Vm::array_spread`] of the packed array `s` iterated the built-in
    /// way into the packed array literal `a`; `false` (nothing done) for
    /// anything else.
    fn spread_packed(&mut self, a: ObjRef, s: ObjRef) -> bool {
        let key = PropertyKey::Symbol(self.symbols.iterator.clone());
        if !self.array_iteration_is_builtin(s, &key) || self.shapes.building != 0 {
            return false;
        }
        let sob = self.obj(s);
        let ObjectKind::Array { length: n, .. } = sob.kind else {
            return false;
        };
        let Some(sd) = sob.props.dense() else {
            return false;
        };
        if sd.len() != n as usize || sd.contains(&RawValue::Empty) {
            return false;
        }
        let aob = self.obj_for_kind(a);
        let ObjectKind::Array {
            length: len,
            length_writable: true,
            ..
        } = aob.kind
        else {
            return false;
        };
        if !aob.extensible
            || !aob.props.dense().is_some_and(|d| d.len() == len as usize)
            || u64::from(len) + u64::from(n) >= u64::from(u32::MAX - 1)
        {
            return false;
        }
        let vals: Vec<RawValue> = sd.clone();
        // The elements are in heap storage already (strings are marked
        // escaped); the plain mutable borrow is the write barrier for any
        // of them (an old array is remembered whatever is stored).
        let ob = self.obj_mut(a);
        if let Some(d) = ob.props.dense_mut() {
            d.extend_from_slice(&vals);
            if let ObjectKind::Array { length, .. } = &mut ob.kind {
                *length = len + n;
            }
        }
        true
    }

    /// CopyDataProperties ([§7.3.25](https://tc39.es/ecma262/#sec-copydataproperties)).
    pub fn copy_data_properties(
        &mut self,
        target: ObjRef,
        src: &Value,
        excluded: &[PropertyKey],
    ) -> JsResult<()> {
        if src.is_nullish() {
            return Ok(());
        }
        let from = self.to_object(src)?;
        if excluded.is_empty() && self.clone_plain_into_empty(target, from, true, false) {
            return Ok(());
        }
        if self.copy_plain_data_properties(target, from, excluded)? {
            return Ok(());
        }
        let keys = self.own_property_keys(from)?;
        for k in keys {
            if excluded.contains(&k) {
                continue;
            }
            let enumerable = match self.ordinary_own_enumerable(from, &k) {
                Some(e) => e,
                None => self
                    .get_own_property(from, &k)?
                    .is_some_and(|d| d.enumerable == Some(true)),
            };
            if enumerable {
                let v = self.get(from, &k, &Value::Object(from))?;
                self.create_data_property_or_throw(target, k, v)?;
            }
        }
        Ok(())
    }

    /// Gives the empty object `to` the own properties of `from` at once:
    /// `from`'s shape (shapes are shared by every object with the same
    /// keys added in the same order) and a copy of its slot words, and,
    /// with `elements`, of its dense elements (else `from` must have
    /// none). What adding each property in order (CopyDataProperties, or
    /// `[[Set]]` for `Object.assign` with `assign`) would give, under these
    /// conditions: `from` is an ordinary object in shaped mode whose
    /// properties are all enumerable data properties (reading them runs no
    /// code; the copies are writable and configurable even where the source
    /// is frozen); `to` is another extensible ordinary object without
    /// properties; with `assign`, the prototype chain of `to` lets
    /// `[[Set]]` add each key (no setter, no read-only property on the
    /// way). Returns false (nothing done) otherwise.
    pub fn clone_plain_into_empty(
        &mut self,
        to: ObjRef,
        from: ObjRef,
        elements: bool,
        assign: bool,
    ) -> bool {
        if to == from {
            return false;
        }
        let t = self.obj(to);
        if !matches!(t.kind, ObjectKind::Ordinary)
            || !t.extensible
            || t.props.shape().is_none_or(|s| self.shapes.layout(s) != 0)
            || !t.props.dense().is_some_and(Vec::is_empty)
        {
            return false;
        }
        let proto = t.proto;
        let f = self.obj(from);
        if !matches!(f.kind, ObjectKind::Ordinary) {
            return false;
        }
        let (Some(shape), Some(dense)) = (f.props.shape(), f.props.dense()) else {
            return false;
        };
        if !elements && !dense.is_empty() {
            return false;
        }
        let props = self.shapes.shape_props(shape);
        if props.is_empty() && dense.is_empty() {
            return true;
        }
        if props
            .iter()
            .any(|(_, a)| a & (attrs::ENUMERABLE | attrs::ACCESSOR) != attrs::ENUMERABLE)
            || (assign && props.iter().any(|(k, _)| !self.chain_allows_add(proto, k)))
        {
            return false;
        }
        // The shape of the copies' attributes, with the slots in the same
        // places.
        let relaxed = props
            .iter()
            .any(|(_, a)| *a != attrs::WEC)
            .then(|| props.to_vec());
        let n = self.shapes.nslots(shape);
        let words: Vec<RawValue> = (0..n)
            .map(|i| f.props.slot_raw(i).unwrap_or(RawValue::Undefined))
            .collect();
        let elems = dense.clone();
        let shape = match relaxed {
            None => shape,
            Some(props) => props
                .iter()
                .fold(0, |s, (k, _)| self.shapes.transition_to(s, k, attrs::WEC)),
        };
        // A compact target with room: its words, in place.
        if elems.is_empty()
            && let Some((w, h)) = self.c_unforwarded(to)
            && n as usize <= oxide_js_gc::header::capacity(h)
        {
            let shape = self.shapes.with_proto(shape, proto);
            self.shapes.leave(oxide_js_gc::header::shape(h));
            for (i, r) in words.iter().enumerate() {
                self.c_store(w, i as u32, *r);
            }
            let space = self.heap.compact_mut();
            let hd = space.word(w);
            space.set_word(w, oxide_js_gc::header::with_shape(hd, shape));
            return true;
        }
        let fh = self.fat_mut(to);
        let Vm { heap, shapes, .. } = self;
        // The source's properties with the target's prototype.
        let shape = shapes.with_proto(shape, proto);
        let mut map = PropertyMap::from_shape(shapes, shape, &words);
        if !elems.is_empty()
            && let Some(d) = map.dense_mut()
        {
            *d = elems;
        }
        if let crate::heap::Cell::Object(t) = heap.get_mut(fh) {
            // The target leaves its (empty) shape.
            if let Some(s) = t.props.shape() {
                shapes.leave(s);
            }
            t.props = map;
        }
        true
    }

    /// A new ordinary object with %Object.prototype% and the properties of
    /// canonical shape `layout` (see [`crate::shape::Shapes::layout`]),
    /// which must all be data properties, with values `values`, in order:
    /// what defining them one by one on [`Vm::new_object`] gives. `None`
    /// (nothing done) when such an object would not be in shaped mode, or
    /// when literals make compact objects.
    pub fn new_record(
        &mut self,
        layout: crate::shape::ShapeId,
        values: &[Value],
    ) -> Option<ObjRef> {
        if self.compact_on {
            return None;
        }
        let proto = self.intrinsics().object_prototype;
        let Vm { heap, shapes, .. } = self;
        let shape = shapes.alloc_shape(layout, Some(proto), || heap.is_old(proto.0))?;
        // (Records are mostly small: their words on the stack.)
        const ON_STACK: usize = 16;
        let props = if values.len() <= ON_STACK {
            let mut words = [RawValue::Undefined; ON_STACK];
            for (w, v) in words.iter_mut().zip(values) {
                *w = shapes.prims.raw_heap(v);
            }
            PropertyMap::from_shape(shapes, shape, &words[..values.len()])
        } else {
            let mut words = shapes.bufs.raws.take(values.len());
            for v in values {
                words.push(shapes.prims.raw_heap(v));
            }
            let props = PropertyMap::from_shape(shapes, shape, &words);
            shapes.bufs.raws.give(words);
            props
        };
        let mut obj = JsObject::new(Some(proto), ObjectKind::Ordinary);
        obj.props = props;
        let h = heap.alloc_with(move || crate::heap::Cell::Object(obj));
        Some(self.allocated(h))
    }

    /// CopyDataProperties from an ordinary object in shaped mode without
    /// accessors (reading its properties runs no code, so its keys and
    /// values are taken at once) to an extensible ordinary object: keys
    /// the target lacks are added directly, others defined as usual.
    /// Returns false (nothing done) for other objects.
    fn copy_plain_data_properties(
        &mut self,
        target: ObjRef,
        from: ObjRef,
        excluded: &[PropertyKey],
    ) -> JsResult<bool> {
        let t = self.obj(target);
        if target == from || !matches!(t.kind, ObjectKind::Ordinary) || !t.extensible {
            return Ok(false);
        }
        let f = self.obj(from);
        if !matches!(f.kind, ObjectKind::Ordinary) {
            return Ok(false);
        }
        let (Some(shape), Some(dense)) = (f.props.shape(), f.props.dense()) else {
            return Ok(false);
        };
        let props = self.shapes.shape_props(shape);
        if props.iter().any(|(_, a)| a & attrs::ACCESSOR != 0) {
            return Ok(false);
        }
        // [[OwnPropertyKeys]] order: indices, strings, symbols.
        let mut list: Vec<(PropertyKey, Value)> = Vec::new();
        for (i, v) in dense.iter().enumerate() {
            if !v.is_empty() {
                let k = PropertyKey::Index(i as u32);
                if !excluded.contains(&k) {
                    list.push((k, self.shapes.prims.val(v)));
                }
            }
        }
        for symbols in [false, true] {
            for (pos, (k, a)) in props.iter().enumerate() {
                if k.is_symbol() != symbols || a & attrs::ENUMERABLE == 0 || excluded.contains(k) {
                    continue;
                }
                let i = self.shapes.shape_slot(shape, pos as u32);
                let v = f.props.slot_raw(i).unwrap_or(RawValue::Undefined);
                list.push((k.clone(), self.shapes.prims.val(&v)));
            }
        }
        for (k, v) in list {
            if self.obj(target).props.contains(&self.shapes, &k) {
                self.create_data_property_or_throw(target, k, v)?;
            } else {
                let fh = self.fat_mut(target);
                let Vm { heap, shapes, .. } = self;
                if let crate::heap::Cell::Object(t) = heap.get_mut(fh) {
                    t.props.add_absent(shapes, k, attrs::WEC, Slot::Data(v));
                }
            }
        }
        Ok(true)
    }

    /// `[[HomeObject]].[[GetPrototypeOf]]()` for a super reference.
    pub(crate) fn super_base(&mut self, home_fn: &Value) -> JsResult<Option<ObjRef>> {
        let home = match home_fn {
            Value::Object(f) => match &self.obj_for_kind(*f).kind {
                ObjectKind::Function(fd) => fd.home,
                _ => None,
            },
            _ => None,
        };
        let Some(home) = home else {
            return Err(self.throw_error(
                crate::vm::ErrorType::Syntax,
                "'super' keyword unexpected here",
            ));
        };
        self.get_prototype_of(home)
    }

    // ------------------------------------------------------------- classes

    /// ClassDefinitionEvaluation steps creating the constructor and prototype.
    pub(crate) fn create_class(
        &mut self,
        fi: usize,
        code: Rc<CodeBlock>,
        heritage: Option<Value>,
        name: Value,
    ) -> JsResult<(ObjRef, ObjRef)> {
        let i = self.intrinsics().clone();
        let (proto_parent, ctor_parent) = match heritage {
            None => (Some(i.object_prototype), i.function_prototype),
            Some(Value::Null) => (None, i.function_prototype),
            Some(h) => {
                if !self.is_constructor(&h) {
                    return Err(self.type_error("Class extends value is not a constructor or null"));
                }
                let Value::Object(ho) = h else { unreachable!() };
                if let ObjectKind::Function(fd) = &self.obj_for_kind(ho).kind
                    && fd.code.is_generator
                {
                    return Err(self.type_error("Class extends value is not a constructor or null"));
                }
                let pp = self.get(
                    ho,
                    &PropertyKey::from_static("prototype"),
                    &Value::Object(ho),
                )?;
                let pp = match pp {
                    Value::Object(p) => Some(p),
                    Value::Null => None,
                    _ => {
                        return Err(self.type_error(
                            "Class extends value does not have valid prototype property",
                        ));
                    }
                };
                (pp, ho)
            }
        };
        // The prototype and the constructor are built in dictionary mode
        // and get their shapes at `FinishClass`, once their methods are
        // defined: one prototype shape each, instead of one per method
        // along their prototype (`PropertyMap::building`). Nothing can
        // reach them before.
        let mut p = JsObject::new(proto_parent, ObjectKind::Ordinary);
        p.props = crate::shape::PropertyMap::building();
        let proto = self.alloc(p);
        let env = self.frames[fi].env;
        let sm = self.frames[fi].script_or_module;
        let length = code.length;
        let mut c = JsObject::new(
            Some(ctor_parent),
            ObjectKind::Function(Box::new(FunctionData {
                code,
                env,
                realm: self.realm,
                home: Some(proto),
                script_or_module: sm,
                class: None,
            })),
        );
        c.props = crate::shape::PropertyMap::building();
        let f = self.alloc(c);
        self.define_value(
            f,
            "length",
            Value::Number(f64::from(length)),
            attrs::CONFIGURABLE,
        );
        let key = match &name {
            Value::Symbol(s) => PropertyKey::Symbol(s.clone()),
            Value::String(s) => PropertyKey::String(s.clone()),
            other => {
                let s = self.to_string(other)?;
                PropertyKey::String(s)
            }
        };
        self.set_function_name(f, &key, None);
        self.define_value(f, "prototype", Value::Object(proto), 0);
        self.define_value(proto, "constructor", Value::Object(f), attrs::WC);
        Ok((f, proto))
    }

    pub(crate) fn define_private_method(
        &mut self,
        class: &Value,
        name: &Value,
        method: &Value,
        kind: u8,
        is_static: bool,
    ) -> JsResult<()> {
        let (Value::Object(c), Value::Symbol(n), Value::Object(m)) = (class, name, method) else {
            return Err(self.type_error("bad private method"));
        };
        let (c, m) = (*c, *m);
        let home = if is_static {
            c
        } else {
            self.obj(c)
                .props
                .get_data(&self.shapes, &PropertyKey::from_static("prototype"))
                .and_then(|p| p.as_object())
                .unwrap_or(c)
        };
        self.set_home_object(m, home);
        let prefix = match kind {
            1 => Some("get"),
            2 => Some("set"),
            _ => None,
        };
        self.set_function_name(m, &PropertyKey::Symbol(n.clone()), prefix);
        let element = match kind {
            1 => PrivateElement::Accessor(Some(m), None),
            2 => PrivateElement::Accessor(None, Some(m)),
            _ => PrivateElement::Method(m),
        };
        if is_static {
            add_private_method(self.obj_mut(c).privates.as_vec_mut(), n.clone(), element);
        } else if let ObjectKind::Function(fd) = &mut self.obj_mut(c).kind {
            add_private_method(&mut fd.class_mut().private_methods, n.clone(), element);
        }
        Ok(())
    }

    pub(crate) fn define_field(&mut self, o: &Value, key: &Value, v: Value) -> JsResult<()> {
        let Value::Object(o) = o else {
            return Err(self.type_error("fields on a non-object"));
        };
        let o = *o;
        if let Value::Symbol(s) = key
            && s.0.private
        {
            if self.obj(o).privates.iter().any(|(k, _)| k == s) {
                return Err(
                    self.type_error("Cannot initialize private field twice on the same object")
                );
            }
            // PrivateFieldAdd: not to non-extensible objects (a proxy's
            // own [[Extensible]] slot is not consulted).
            if !matches!(self.obj_for_kind(o).kind, ObjectKind::Proxy(_))
                && !self.is_extensible_raw(o)
            {
                return Err(
                    self.type_error("Cannot add a private field to a non-extensible object")
                );
            }
            self.obj_mut(o)
                .privates
                .push((s.clone(), PrivateElement::Field(v)));
            return Ok(());
        }
        let k = self.to_property_key(key)?;
        self.create_data_property_or_throw(o, k, v)
    }

    fn is_extensible_raw(&self, o: ObjRef) -> bool {
        self.obj(o).extensible
    }

    /// InitializeInstanceElements(O, constructor).
    pub(crate) fn initialize_instance_elements(&mut self, o: ObjRef, ctor: ObjRef) -> JsResult<()> {
        let (methods, fields) = match &self.obj_for_kind(ctor).kind {
            ObjectKind::Function(fd) => match &fd.class {
                Some(c) => (c.private_methods.clone(), c.fields),
                None => return Ok(()),
            },
            _ => return Ok(()),
        };
        for (name, el) in methods {
            if self.obj(o).privates.iter().any(|(k, _)| *k == name) {
                return Err(
                    self.type_error("Cannot initialize private methods twice on the same object")
                );
            }
            if !matches!(self.obj_for_kind(o).kind, ObjectKind::Proxy(_))
                && !self.is_extensible_raw(o)
            {
                return Err(
                    self.type_error("Cannot add a private method to a non-extensible object")
                );
            }
            self.obj_mut(o).privates.push((name, el));
        }
        if let Some(f) = fields {
            self.call(&Value::Object(f), Value::Object(o), &[])?;
        }
        Ok(())
    }

    fn private_find(
        &mut self,
        o: &Value,
        name: &Value,
    ) -> JsResult<(ObjRef, Symbol, Option<PrivateElement>)> {
        let Value::Object(obj) = o else {
            return Err(self.type_error("Cannot read private member from a non-object"));
        };
        let Value::Symbol(s) = name else {
            return Err(self.type_error("bad private name"));
        };
        let el = self
            .obj(*obj)
            .privates
            .iter()
            .find(|(k, _)| k == s)
            .map(|(_, e)| e.clone());
        Ok((*obj, s.clone(), el))
    }

    /// PrivateGet.
    pub(crate) fn private_get(&mut self, o: &Value, name: &Value) -> JsResult<Value> {
        let (_, s, el) = self.private_find(o, name)?;
        match el {
            None => Err(self.type_error(&format!(
                "Cannot read private member {} from an object whose class did not declare it",
                s.description()
                    .map(|d| d.to_rust_string())
                    .unwrap_or_default()
            ))),
            Some(PrivateElement::Field(v)) => Ok(v),
            Some(PrivateElement::Method(m)) => Ok(Value::Object(m)),
            Some(PrivateElement::Accessor(g, _)) => match g {
                Some(g) => self.call(&Value::Object(g), o.clone(), &[]),
                None => Err(self.type_error("'#x' was defined without a getter")),
            },
        }
    }

    /// PrivateSet.
    pub(crate) fn private_set(&mut self, o: &Value, name: &Value, v: Value) -> JsResult<()> {
        let (obj, s, el) = self.private_find(o, name)?;
        match el {
            None => Err(self.type_error(&format!(
                "Cannot write private member {} to an object whose class did not declare it",
                s.description()
                    .map(|d| d.to_rust_string())
                    .unwrap_or_default()
            ))),
            Some(PrivateElement::Field(_)) => {
                if let Some((_, e)) = self.obj_mut(obj).privates.iter_mut().find(|(k, _)| *k == s) {
                    *e = PrivateElement::Field(v);
                }
                Ok(())
            }
            Some(PrivateElement::Method(_)) => {
                Err(self.type_error("Private method is not writable"))
            }
            Some(PrivateElement::Accessor(_, st)) => match st {
                Some(st) => {
                    self.call(&Value::Object(st), o.clone(), &[v])?;
                    Ok(())
                }
                None => Err(self.type_error("'#x' was defined without a setter")),
            },
        }
    }

    /// Creates an arguments object for frame `fi`.
    pub(crate) fn create_arguments_object(&mut self, fi: usize, map: Option<Rc<[u32]>>) -> ObjRef {
        let mut args = self.shapes.bufs.values.take(self.frame_args(fi).len());
        self.frame_args_into(fi, 0, &mut args);
        let (env, func) = (Some(self.frames[fi].env), self.frames[fi].func);
        self.create_arguments_from(args, env, func, map)
    }

    /// Creates an arguments object with the values `args` (from
    /// `shapes.bufs.values`) of a frame with environment `env` and function
    /// `func` (mapped objects only).
    pub(crate) fn create_arguments_from(
        &mut self,
        args: Vec<Value>,
        env: Option<EnvRef>,
        func: Option<ObjRef>,
        map: Option<Rc<[u32]>>,
    ) -> ObjRef {
        let proto = self.intrinsics().object_prototype;
        // After the first one, build arguments objects directly in their
        // shape: `length`, `@@iterator`, `callee` (see below).
        let mapped = map.is_some();
        if let Some(shape) = self.arguments_shapes[usize::from(mapped)] {
            let n = args.len();
            let kind = match &map {
                Some(m) => ObjectKind::Arguments(Some(self.shapes.bufs.arguments(
                    crate::object::ArgumentsData {
                        env: env.expect("a mapped arguments object has an environment"),
                        len: n.min(m.len()) as u32,
                        map: m.clone(),
                    },
                ))),
                None => ObjectKind::Arguments(None),
            };
            let values = self.intrinsics().array_proto_values;
            // `callee`: a data property of a mapped object, the
            // %ThrowTypeError% accessor (two slot words: getter and
            // setter) of an unmapped one.
            let callee = if mapped {
                func.map_or(RawValue::Undefined, RawValue::Object)
            } else {
                RawValue::Object(self.intrinsics().throw_type_error)
            };
            let mut obj = JsObject::new(Some(proto), kind);
            let slots = [
                RawValue::Number(n as f64),
                RawValue::Object(values),
                callee,
                callee,
            ];
            let words = if mapped { 3 } else { 4 };
            obj.props = PropertyMap::from_shape(&mut self.shapes, shape, &slots[..words]);
            let mut raws = self.shapes.bufs.raws.take(args.len());
            for v in &args {
                raws.push(self.shapes.prims.raw_heap(v));
            }
            self.shapes.bufs.values.give(args);
            obj.props.elements = crate::shape::Elements::Dense(raws);
            return self.alloc(obj);
        }
        let kind = match &map {
            Some(m) => ObjectKind::Arguments(Some(self.shapes.bufs.arguments(
                crate::object::ArgumentsData {
                    env: env.expect("a mapped arguments object has an environment"),
                    len: args.len().min(m.len()) as u32,
                    map: m.clone(),
                },
            ))),
            None => ObjectKind::Arguments(None),
        };
        let o = self.alloc(JsObject::new(Some(proto), kind));
        for (i, a) in args.iter().enumerate() {
            self.define_value(o, PropertyKey::Index(i as u32), a.clone(), attrs::WEC);
        }
        self.define_value(o, "length", Value::Number(args.len() as f64), attrs::WC);
        let it = PropertyKey::Symbol(self.symbols.iterator.clone());
        let values = self.intrinsics().array_proto_values;
        self.define_value(o, it, Value::Object(values), attrs::WC);
        if map.is_some() {
            let f = func.map_or(Value::Undefined, Value::Object);
            self.define_value(o, "callee", f, attrs::WC);
        } else {
            let t = self.intrinsics().throw_type_error;
            self.define_accessor(o, "callee", Some(t), Some(t), 0);
        }
        if args.iter().all(|v| !matches!(v, Value::Empty)) {
            self.arguments_shapes[usize::from(mapped)] = self.obj(o).props.shape();
        }
        o
    }

    /// GetTemplateObject ([§13.2.8.4](https://tc39.es/ecma262/#sec-gettemplateobject)).
    pub(crate) fn get_template_object(&mut self, fi: usize, c: u32) -> ObjRef {
        let (site, raw, cooked) = match &self.frames[fi].code.consts[c as usize] {
            oxide_js_bytecode::Constant::Template { site, raw, cooked } => {
                (*site, raw.clone(), cooked.clone())
            }
            _ => (0, Vec::new(), Vec::new()),
        };
        let realm = self.frames[fi].realm as usize;
        if let Some(&o) = self.realms[realm].templates.get(&site) {
            return o;
        }
        let raw_arr = self.new_array(raw.into_iter().map(Value::String).collect());
        let cooked_arr = self.new_array(
            cooked
                .into_iter()
                .map(|c| c.map_or(Value::Undefined, Value::String))
                .collect(),
        );
        self.freeze_array(raw_arr);
        self.define_value(cooked_arr, "raw", Value::Object(raw_arr), 0);
        self.freeze_array(cooked_arr);
        self.realms[realm].templates.insert(site, cooked_arr);
        cooked_arr
    }

    fn freeze_array(&mut self, a: ObjRef) {
        let keys = self.ordinary_own_keys(a);
        self.obj_mut(a).props.make_sparse();
        for k in keys {
            if k.is_str("length") {
                continue;
            }
            if let Some(d) = self.ordinary_get_own(a, &k) {
                let v = d.value.unwrap_or_default();
                let en = if d.enumerable == Some(true) {
                    attrs::ENUMERABLE
                } else {
                    0
                };
                self.define_value(a, k, v, en);
            }
        }
        if let ObjectKind::Array {
            length_writable, ..
        } = &mut self.obj_mut(a).kind
        {
            *length_writable = false;
        }
        self.obj_mut(a).extensible = false;
    }
}

impl Vm {
    /// InstanceofOperator ([§13.10.2](https://tc39.es/ecma262/#sec-instanceofoperator)).
    pub fn instance_of(&mut self, v: &Value, target: &Value) -> JsResult<bool> {
        if !target.is_object() {
            return Err(self.type_error("Right-hand side of 'instanceof' is not an object"));
        }
        if let Value::Object(t) = target
            && let Some(r) = self.instance_of_cached(v.as_object(), *t)
        {
            return Ok(r);
        }
        // A function of a shape seen before without an own @@hasInstance,
        // inheriting from the %Function.prototype% seen then: its
        // @@hasInstance is the default (that property is non-writable and
        // non-configurable), no lookup needed.
        let fn_shape = match target {
            Value::Object(t) => {
                let ob = self.obj(*t);
                let func = matches!(ob.kind, ObjectKind::Function(_));
                match (func, ob.props.shape(), ob.proto) {
                    (true, Some(s), Some(p)) => {
                        if self.has_instance_default == Some((s, p)) {
                            self.note_instanceof_slot(*t, s, p);
                            return self.ordinary_has_instance(target, v);
                        }
                        Some((s, p))
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        let key = PropertyKey::Symbol(self.symbols.has_instance.clone());
        let h = self.get_method(target, &key)?;
        // The default %Function.prototype%[@@hasInstance] is
        // OrdinaryHasInstance: skip the native call.
        if let Value::Object(ho) = &h
            && self.intrinsics().extra.get("FunctionPrototypeHasInstance") == Some(ho)
        {
            if let (Some((s, p)), Value::Object(t)) = (fn_shape, target)
                && p == self.intrinsics().function_prototype
                && self.obj(*t).props.shape() == Some(s)
                && self.obj(*t).props.shaped_slot(&self.shapes, &key).is_none()
            {
                self.has_instance_default = Some((s, p));
                self.note_instanceof_slot(*t, s, p);
            }
            return self.ordinary_has_instance(target, v);
        }
        if !h.is_undefined() {
            let r = self.call(&h, target.clone(), std::slice::from_ref(v))?;
            return Ok(self.truthy(&r));
        }
        if !self.is_callable(target) {
            return Err(self.type_error("Right-hand side of 'instanceof' is not callable"));
        }
        self.ordinary_has_instance(target, v)
    }

    /// Records the slot of the `prototype` data property of function `t`
    /// of shape `s` (`Vm::instanceof_slots`), once `instance_of` found that
    /// functions of that shape have no own `@@hasInstance` and inherit
    /// the default one from `p`, the current realm's %Function.prototype%
    /// (its `@@hasInstance` is non-writable and non-configurable). A
    /// pending `prototype` (`Vm::proto_pending`) is not in the shape yet.
    fn note_instanceof_slot(&mut self, t: ObjRef, s: ShapeId, p: ObjRef) {
        if p != self.intrinsics().function_prototype
            || self.instanceof_slots.iter().any(|e| e.0 == s)
        {
            return;
        }
        let key = self.keys.prototype.clone();
        let Some((slot, a)) = self.obj(t).props.shaped_slot(&self.shapes, &key) else {
            return;
        };
        if a & attrs::ACCESSOR != 0 {
            return;
        }
        let i = usize::from(self.instanceof_next) % self.instanceof_slots.len();
        self.instanceof_slots[i] = (s, slot);
        self.instanceof_next = self.instanceof_next.wrapping_add(1);
    }

    /// `v instanceof t` without lookups (InstanceofOperator's common case):
    /// `t` an ordinary function of a shape in `Vm::instanceof_slots` that
    /// inherits from the current realm's %Function.prototype% (so its
    /// `@@hasInstance` is the default, OrdinaryHasInstance), whose
    /// `prototype` is an object, and a prototype chain of `v` (`None`: a
    /// primitive) without proxies. `None`: anything else; nothing was done
    /// (the walk observes nothing), the caller takes the general path.
    pub fn instance_of_cached(&self, v: Option<ObjRef>, t: ObjRef) -> Option<bool> {
        if self.c_unforwarded(t).is_some() {
            return None;
        }
        let ob = self.obj(t);
        if !matches!(ob.kind, ObjectKind::Function(_)) {
            return None;
        }
        let s = ob.props.shape()?;
        let &(_, slot) = self.instanceof_slots.iter().find(|e| e.0 == s)?;
        if ob.proto != Some(self.intrinsics().function_prototype) {
            return None;
        }
        let proto = ob.props.slot_raw(slot)?.as_object()?;
        let Some(mut o) = v else {
            return Some(false);
        };
        // Longer chains take the general path (it charges the budget).
        for _ in 0..1000 {
            let next = match self.c_unforwarded(o) {
                Some((w, _)) => self.c_proto(w),
                None => {
                    if matches!(self.obj_for_kind(o).kind, ObjectKind::Proxy(_)) {
                        return None;
                    }
                    self.obj(o).proto
                }
            };
            match next {
                None => return Some(false),
                Some(p) if p == proto => return Some(true),
                Some(p) => o = p,
            }
        }
        None
    }

    /// OrdinaryHasInstance.
    pub fn ordinary_has_instance(&mut self, c: &Value, o: &Value) -> JsResult<bool> {
        if !self.is_callable(c) {
            return Ok(false);
        }
        let Value::Object(co) = c else {
            return Ok(false);
        };
        if let ObjectKind::Bound(b) = &self.obj_for_kind(*co).kind {
            let t = Value::Object(b.target);
            // A chain of bound functions recurses once per link
            // (InstanceofOperator on the target looks @@hasInstance up
            // again): a RangeError, not a native stack overflow, on long
            // chains (mjsunit regress-542636068: 50000 links).
            self.check_stack()?;
            return self.instance_of(o, &t);
        }
        let Value::Object(mut obj) = o.clone() else {
            return Ok(false);
        };
        let key = self.keys.prototype.clone();
        let p = self.get(*co, &key, c)?;
        let Value::Object(p) = p else {
            return Err(self.type_error("Function has non-object prototype in instanceof check"));
        };
        loop {
            match self.get_prototype_of(obj)? {
                None => return Ok(false),
                Some(pp) if pp == p => return Ok(true),
                Some(pp) => obj = pp,
            }
            self.tick(1)?;
        }
    }
}

fn add_private_method(list: &mut Vec<(Symbol, PrivateElement)>, name: Symbol, el: PrivateElement) {
    if let Some((_, existing)) = list.iter_mut().find(|(k, _)| *k == name)
        && let (PrivateElement::Accessor(g, s), PrivateElement::Accessor(ng, ns)) =
            (existing.clone(), &el)
    {
        *existing = PrivateElement::Accessor(ng.or(g), ns.or(s));
        return;
    }
    list.push((name, el));
}

/// Whether functions of `code` are sloppy ordinary functions: not strict,
/// not arrows, methods, classes, generators or async functions. They have
/// own `arguments` and `caller` properties (see [`Vm::proto_pending`]).
fn is_sloppy_function(code: &CodeBlock) -> bool {
    code.kind == CodeKind::Normal
        && code.is_constructor
        && !code.strict
        && !code.is_generator
        && !code.is_async
}
