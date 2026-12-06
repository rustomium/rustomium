//! Object handles: [`Object`], [`Array`], [`Function`], [`Promise`], and
//! property keys / descriptors.

use std::fmt;
use std::rc::Rc;

use oxide_js_vm::object::{ObjectKind, PromiseState as RawPromiseState};
use oxide_js_vm::{ObjRef, PropertyDescriptor, Value as RawValue, Vm};

use crate::context::{Context, Fail, enter, from_raw, to_raw};
use crate::error::JsError;
use crate::handle::{Registry, Root, root};
use crate::value::{FromJs, IntoJs, JsString, Symbol, Value};

/// A property key: a string, an array index or a symbol.
///
/// Converts from `&str`, `String`, [`JsString`], `u32` and [`Symbol`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PropertyKey {
    /// A string key (non-index).
    String(JsString),
    /// An array index (`0 ..= 2^32 - 2`).
    Index(u32),
    /// A symbol key.
    Symbol(Symbol),
}

impl PropertyKey {
    pub(crate) fn to_raw(&self) -> oxide_js_vm::PropertyKey {
        match self {
            PropertyKey::String(s) => oxide_js_vm::PropertyKey::from(s.0.clone()),
            PropertyKey::Index(i) => oxide_js_vm::PropertyKey::from(*i),
            PropertyKey::Symbol(s) => oxide_js_vm::PropertyKey::Symbol(s.0.clone()),
        }
    }

    pub(crate) fn from_raw(k: oxide_js_vm::PropertyKey) -> PropertyKey {
        match k {
            oxide_js_vm::PropertyKey::Index(i) => PropertyKey::Index(i),
            oxide_js_vm::PropertyKey::String(s) => PropertyKey::String(JsString(s)),
            oxide_js_vm::PropertyKey::Symbol(s) => PropertyKey::Symbol(Symbol(s)),
        }
    }

    fn from_raw_str(s: oxide_js_vm::JsStr) -> PropertyKey {
        PropertyKey::from_raw(oxide_js_vm::PropertyKey::from(s))
    }
}

impl From<&str> for PropertyKey {
    fn from(s: &str) -> PropertyKey {
        PropertyKey::from_raw_str(oxide_js_vm::JsStr::from(s))
    }
}

impl From<String> for PropertyKey {
    fn from(s: String) -> PropertyKey {
        PropertyKey::from_raw_str(oxide_js_vm::JsStr::from(s))
    }
}

impl From<&String> for PropertyKey {
    fn from(s: &String) -> PropertyKey {
        PropertyKey::from(s.as_str())
    }
}

impl From<JsString> for PropertyKey {
    fn from(s: JsString) -> PropertyKey {
        PropertyKey::from_raw_str(s.0)
    }
}

impl From<u32> for PropertyKey {
    fn from(i: u32) -> PropertyKey {
        PropertyKey::from_raw(oxide_js_vm::PropertyKey::from(i))
    }
}

impl From<Symbol> for PropertyKey {
    fn from(s: Symbol) -> PropertyKey {
        PropertyKey::Symbol(s)
    }
}

impl fmt::Display for PropertyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PropertyKey::String(s) => fmt::Display::fmt(s, f),
            PropertyKey::Index(i) => write!(f, "{i}"),
            PropertyKey::Symbol(s) => write!(f, "{s:?}"),
        }
    }
}

/// A property definition for [`Object::define_property`].
///
/// ```
/// use oxide_js::{Property, Runtime};
///
/// let mut rt = Runtime::new();
/// let g = rt.global();
/// g.define_property(&mut rt, "VERSION", Property::value("1.0").enumerable(true))
///     .unwrap();
/// // Not writable: assignment fails silently in sloppy mode.
/// assert_eq!(rt.eval("VERSION = 'x'; VERSION").unwrap().as_string().unwrap(), "1.0");
/// ```
#[derive(Clone, Debug)]
pub struct Property {
    value: Option<Value>,
    getter: Option<Function>,
    setter: Option<Function>,
    writable: bool,
    enumerable: bool,
    configurable: bool,
}

impl Property {
    /// A data property (not writable, enumerable or configurable unless
    /// enabled with the builder methods).
    pub fn value(value: impl Into<Value>) -> Property {
        Property {
            value: Some(value.into()),
            getter: None,
            setter: None,
            writable: false,
            enumerable: false,
            configurable: false,
        }
    }

    /// An accessor property.
    pub fn accessor(getter: Option<Function>, setter: Option<Function>) -> Property {
        Property {
            value: None,
            getter,
            setter,
            writable: false,
            enumerable: false,
            configurable: false,
        }
    }

    /// Sets `[[Writable]]` (data properties).
    pub fn writable(mut self, on: bool) -> Property {
        self.writable = on;
        self
    }

    /// Sets `[[Enumerable]]`.
    pub fn enumerable(mut self, on: bool) -> Property {
        self.enumerable = on;
        self
    }

    /// Sets `[[Configurable]]`.
    pub fn configurable(mut self, on: bool) -> Property {
        self.configurable = on;
        self
    }

    fn to_raw(&self, reg: &Rc<Registry>) -> PropertyDescriptor {
        let fun = |f: &Option<Function>| {
            Some(
                f.as_ref()
                    .map_or(RawValue::Undefined, |f| RawValue::Object(f.0.raw(reg))),
            )
        };
        match &self.value {
            Some(v) => PropertyDescriptor {
                value: Some(to_raw(reg, v)),
                writable: Some(self.writable),
                get: None,
                set: None,
                enumerable: Some(self.enumerable),
                configurable: Some(self.configurable),
            },
            None => PropertyDescriptor {
                value: None,
                writable: None,
                get: fun(&self.getter),
                set: fun(&self.setter),
                enumerable: Some(self.enumerable),
                configurable: Some(self.configurable),
            },
        }
    }
}

/// A rooted handle to a JavaScript object.
///
/// Cloning the handle is cheap (reference counted); the object is kept alive
/// until every clone is dropped. Handles belong to the runtime that created
/// them: using one with another runtime panics.
///
/// Values held in Rust (in closures, host class data, collections) are GC
/// roots: a reference cycle that goes through such a handle is never
/// collected while the handle exists.
#[derive(Clone)]
pub struct Object(pub(crate) Rc<Root>);

impl fmt::Debug for Object {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Object({:?})", self.0.obj)
    }
}

impl PartialEq for Object {
    /// Identity (`===`).
    fn eq(&self, other: &Object) -> bool {
        Rc::ptr_eq(&self.0.registry, &other.0.registry) && self.0.obj == other.0.obj
    }
}

impl Eq for Object {}

impl Object {
    pub(crate) fn from_ref(vm: &mut Vm, reg: &Rc<Registry>, o: ObjRef) -> Object {
        Object(root(vm, reg, o))
    }

    /// The engine reference, checking that the handle belongs to `reg`.
    pub(crate) fn raw(&self, reg: &Rc<Registry>) -> ObjRef {
        assert!(
            Rc::ptr_eq(&self.0.registry, reg),
            "oxide-js: a value of one Runtime was used with another Runtime"
        );
        self.0.obj
    }

    /// The underlying engine reference (for the unstable [`raw`](crate::raw)
    /// API). It stays valid while this handle is alive.
    pub fn as_raw(&self) -> ObjRef {
        self.0.obj
    }

    /// Wraps an engine reference into a rooted handle (unstable
    /// [`raw`](crate::raw) API). `obj` must be a live object of `cx`'s
    /// runtime.
    pub fn from_raw(cx: &mut impl Context, obj: ObjRef) -> Object {
        let (vm, reg) = cx.parts();
        Object::from_ref(vm, reg, obj)
    }

    /// A new empty object (`{}`).
    pub fn new(cx: &mut impl Context) -> Object {
        let (vm, reg) = cx.parts();
        reg.drain(vm);
        let mark = vm.root_stack_mark();
        let o = vm.new_object();
        let h = Object::from_ref(vm, reg, o);
        vm.truncate_roots(mark);
        h
    }

    /// `obj[key]`.
    pub fn get(
        &self,
        cx: &mut impl Context,
        key: impl Into<PropertyKey>,
    ) -> Result<Value, JsError> {
        let key = key.into().to_raw();
        enter(cx, |vm, reg| {
            let o = self.raw(reg);
            let v = vm.get(o, &key, &RawValue::Object(o))?;
            Ok(from_raw(vm, reg, v))
        })
    }

    /// `obj[key]` converted to `T` (see [`FromJs`]).
    pub fn get_as<T: FromJs>(
        &self,
        cx: &mut impl Context,
        key: impl Into<PropertyKey>,
    ) -> Result<T, JsError> {
        let v = self.get(cx, key)?;
        T::from_js(cx, v)
    }

    /// `obj[key] = value` (throws like strict-mode assignment when the
    /// property is read-only).
    pub fn set(
        &self,
        cx: &mut impl Context,
        key: impl Into<PropertyKey>,
        value: impl IntoJs,
    ) -> Result<(), JsError> {
        let key = key.into().to_raw();
        let value = value.into_js(cx)?;
        enter(cx, |vm, reg| {
            let o = self.raw(reg);
            let v = to_raw(reg, &value);
            vm.set_prop(o, key, v, true)?;
            Ok(())
        })
    }

    /// `delete obj[key]`; false if the property is non-configurable.
    pub fn delete(
        &self,
        cx: &mut impl Context,
        key: impl Into<PropertyKey>,
    ) -> Result<bool, JsError> {
        let key = key.into().to_raw();
        enter(cx, |vm, reg| Ok(vm.delete(self.raw(reg), &key)?))
    }

    /// `key in obj` (own or inherited).
    pub fn has(&self, cx: &mut impl Context, key: impl Into<PropertyKey>) -> Result<bool, JsError> {
        let key = key.into().to_raw();
        enter(cx, |vm, reg| Ok(vm.has_property(self.raw(reg), &key)?))
    }

    /// Whether `obj` has an own property `key`.
    pub fn has_own(
        &self,
        cx: &mut impl Context,
        key: impl Into<PropertyKey>,
    ) -> Result<bool, JsError> {
        let key = key.into().to_raw();
        enter(cx, |vm, reg| {
            Ok(vm.get_own_property(self.raw(reg), &key)?.is_some())
        })
    }

    /// The own enumerable string keys, in property order (`Object.keys`).
    pub fn keys(&self, cx: &mut impl Context) -> Result<Vec<String>, JsError> {
        enter(cx, |vm, reg| {
            let o = self.raw(reg);
            let mut out = Vec::new();
            for k in vm.own_property_keys(o)? {
                if k.is_symbol() {
                    continue;
                }
                if vm
                    .get_own_property(o, &k)?
                    .is_some_and(|d| d.enumerable == Some(true))
                {
                    out.push(k.to_js_string().to_rust_string());
                }
            }
            Ok(out)
        })
    }

    /// All own property keys (strings, indices and symbols;
    /// `Reflect.ownKeys`).
    pub fn own_keys(&self, cx: &mut impl Context) -> Result<Vec<PropertyKey>, JsError> {
        enter(cx, |vm, reg| {
            let keys = vm.own_property_keys(self.raw(reg))?;
            Ok(keys.into_iter().map(PropertyKey::from_raw).collect())
        })
    }

    /// `Object.defineProperty(obj, key, …)`; throws a `TypeError` if the
    /// property cannot be (re)defined.
    pub fn define_property(
        &self,
        cx: &mut impl Context,
        key: impl Into<PropertyKey>,
        property: Property,
    ) -> Result<(), JsError> {
        let key = key.into().to_raw();
        enter(cx, |vm, reg| {
            let desc = property.to_raw(reg);
            vm.define_property_or_throw(self.raw(reg), key, desc)?;
            Ok(())
        })
    }

    /// The prototype (`Object.getPrototypeOf`).
    pub fn prototype(&self, cx: &mut impl Context) -> Result<Option<Object>, JsError> {
        enter(cx, |vm, reg| {
            let p = vm.get_prototype_of(self.raw(reg))?;
            Ok(p.map(|p| Object::from_ref(vm, reg, p)))
        })
    }

    /// Sets the prototype (`Object.setPrototypeOf`).
    pub fn set_prototype(
        &self,
        cx: &mut impl Context,
        proto: Option<&Object>,
    ) -> Result<(), JsError> {
        enter(cx, |vm, reg| {
            let p = proto.map(|p| p.raw(reg));
            if !vm.set_prototype_of(self.raw(reg), p)? {
                return Err(Fail::Throw(vm.type_error("cannot set prototype")));
            }
            Ok(())
        })
    }

    /// Calls the method `obj[name](...args)`.
    pub fn call_method(
        &self,
        cx: &mut impl Context,
        name: impl Into<PropertyKey>,
        args: &[Value],
    ) -> Result<Value, JsError> {
        let f = self.get(cx, name)?;
        let f = Function::from_js(cx, f)?;
        f.call(cx, self, args)
    }

    /// Whether the object is callable.
    pub fn is_function(&self) -> bool {
        self.0.flags & crate::handle::IS_CALLABLE != 0
    }

    /// Whether the object is an array (`Array.isArray`, without proxies).
    pub fn is_array(&self) -> bool {
        self.0.flags & crate::handle::IS_ARRAY != 0
    }

    /// Whether the object is a promise.
    pub fn is_promise(&self) -> bool {
        self.0.flags & crate::handle::IS_PROMISE != 0
    }

    /// This object as a [`Function`], if it is callable.
    pub fn as_function(&self) -> Option<Function> {
        self.is_function().then(|| Function(self.clone()))
    }

    /// This object as an [`Array`], if it is one.
    pub fn as_array(&self) -> Option<Array> {
        self.is_array().then(|| Array(self.clone()))
    }

    /// This object as a [`Promise`], if it is one.
    pub fn as_promise(&self) -> Option<Promise> {
        self.is_promise().then(|| Promise(self.clone()))
    }
}

/// A JavaScript array.
///
/// ```
/// use oxide_js::{Array, Runtime, Value};
///
/// let mut rt = Runtime::new();
/// let a = Array::from_values(&mut rt, [Value::from(1), Value::from("two")]);
/// a.push(&mut rt, true).unwrap();
/// assert_eq!(a.len(&mut rt).unwrap(), 3);
/// rt.global().set(&mut rt, "a", &a).unwrap();
/// assert_eq!(rt.eval("JSON.stringify(a)").unwrap().as_string().unwrap(), r#"[1,"two",true]"#);
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Array(pub(crate) Object);

impl Array {
    /// A new empty array.
    pub fn new(cx: &mut impl Context) -> Array {
        Array::from_values(cx, [])
    }

    /// A new array holding `values`.
    pub fn from_values<C: Context>(cx: &mut C, values: impl IntoIterator<Item = Value>) -> Array {
        let (vm, reg) = cx.parts();
        reg.drain(vm);
        let items: Vec<RawValue> = values.into_iter().map(|v| to_raw(reg, &v)).collect();
        let mark = vm.root_stack_mark();
        let a = vm.new_array(items);
        let h = Object::from_ref(vm, reg, a);
        vm.truncate_roots(mark);
        Array(h)
    }

    /// The `length`.
    pub fn len(&self, cx: &mut impl Context) -> Result<u32, JsError> {
        let n = self.0.get(cx, "length")?.to_number(cx)?;
        Ok(n as u32)
    }

    /// Whether the length is 0.
    pub fn is_empty(&self, cx: &mut impl Context) -> Result<bool, JsError> {
        Ok(self.len(cx)? == 0)
    }

    /// Appends a value (`push`).
    pub fn push(&self, cx: &mut impl Context, value: impl IntoJs) -> Result<(), JsError> {
        let len = self.len(cx)?;
        self.0.set(cx, len, value)
    }

    /// The elements, in order.
    pub fn to_vec(&self, cx: &mut impl Context) -> Result<Vec<Value>, JsError> {
        Vec::<Value>::from_js(cx, Value::Object(self.0.clone()))
    }
}

/// A callable JavaScript object.
///
/// ```
/// use oxide_js::{Function, Runtime, Value};
///
/// let mut rt = Runtime::new();
/// let f: Function = rt.eval("(a, b) => a * b").unwrap().try_into().unwrap();
/// let r = f.call(&mut rt, Value::Undefined, &[6.into(), 7.into()]).unwrap();
/// assert_eq!(r.as_number(), Some(42.0));
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Function(pub(crate) Object);

impl Function {
    /// Calls the function with `this` and `args`.
    pub fn call(
        &self,
        cx: &mut impl Context,
        this: impl Into<Value>,
        args: &[Value],
    ) -> Result<Value, JsError> {
        let this = this.into();
        enter(cx, |vm, reg| {
            let f = RawValue::Object(self.0.raw(reg));
            let this = to_raw(reg, &this);
            let args: Vec<RawValue> = args.iter().map(|a| to_raw(reg, a)).collect();
            let v = vm.call(&f, this, &args)?;
            Ok(from_raw(vm, reg, v))
        })
    }

    /// `new f(...args)`.
    pub fn construct(&self, cx: &mut impl Context, args: &[Value]) -> Result<Object, JsError> {
        enter(cx, |vm, reg| {
            let f = RawValue::Object(self.0.raw(reg));
            let args: Vec<RawValue> = args.iter().map(|a| to_raw(reg, a)).collect();
            match vm.construct(&f, &args, None)? {
                RawValue::Object(o) => Ok(Object::from_ref(vm, reg, o)),
                _ => Err(Fail::Throw(
                    vm.type_error("constructor did not return an object"),
                )),
            }
        })
    }
}

/// The state of a [`Promise`].
#[derive(Clone, Debug)]
pub enum PromiseState {
    /// Not settled yet.
    Pending,
    /// Fulfilled with a value.
    Fulfilled(Value),
    /// Rejected with a reason.
    Rejected(Value),
}

/// A JavaScript promise.
///
/// Settle promises created in Rust through their [`Resolvers`]; reactions
/// run when the job queue is drained ([`Runtime::run_jobs`](crate::Runtime::run_jobs),
/// [`Runtime::await_promise`](crate::Runtime::await_promise)).
///
/// ```
/// use oxide_js::{Promise, PromiseState, Runtime};
///
/// let mut rt = Runtime::new();
/// let (promise, resolvers) = Promise::new(&mut rt);
/// rt.global().set(&mut rt, "p", &promise).unwrap();
/// let doubled: oxide_js::Promise = rt.eval("p.then(x => x * 2)").unwrap().try_into().unwrap();
/// resolvers.resolve(&mut rt, 21).unwrap();
/// assert_eq!(rt.await_promise(&doubled).unwrap().as_number(), Some(42.0));
/// assert!(matches!(promise.state(&mut rt), PromiseState::Fulfilled(_)));
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Promise(pub(crate) Object);

/// The `resolve` / `reject` functions of a promise created with
/// [`Promise::new`].
#[derive(Clone, Debug)]
pub struct Resolvers {
    /// The resolve function.
    pub resolve_fn: Function,
    /// The reject function.
    pub reject_fn: Function,
}

impl Resolvers {
    /// Resolves the promise with `value` (a thenable is followed).
    pub fn resolve(&self, cx: &mut impl Context, value: impl IntoJs) -> Result<(), JsError> {
        let v = value.into_js(cx)?;
        self.resolve_fn.call(cx, Value::Undefined, &[v]).map(drop)
    }

    /// Rejects the promise with `reason`.
    pub fn reject(&self, cx: &mut impl Context, reason: impl IntoJs) -> Result<(), JsError> {
        let v = reason.into_js(cx)?;
        self.reject_fn.call(cx, Value::Undefined, &[v]).map(drop)
    }

    /// Rejects the promise with an error object built from `error` (e.g.
    /// `JsError::type_error("…")`).
    pub fn reject_error(&self, cx: &mut impl Context, error: JsError) -> Result<(), JsError> {
        let reason = crate::error_value(cx, error);
        self.reject(cx, reason)
    }
}

impl Promise {
    /// A new pending promise and its resolving functions.
    pub fn new(cx: &mut impl Context) -> (Promise, Resolvers) {
        let (vm, reg) = cx.parts();
        reg.drain(vm);
        let mark = vm.root_stack_mark();
        let (p, res, rej) = vm.new_intrinsic_capability();
        let wrap = |vm: &mut Vm, v: RawValue| match v {
            RawValue::Object(o) => Object::from_ref(vm, reg, o),
            _ => unreachable!("promise capability values are objects"),
        };
        let p = wrap(vm, p);
        let res = wrap(vm, res);
        let rej = wrap(vm, rej);
        vm.truncate_roots(mark);
        (
            Promise(p),
            Resolvers {
                resolve_fn: Function(res),
                reject_fn: Function(rej),
            },
        )
    }

    /// `Promise.resolve(value)`.
    pub fn resolved(cx: &mut impl Context, value: impl IntoJs) -> Result<Promise, JsError> {
        let (p, r) = Promise::new(cx);
        r.resolve(cx, value)?;
        Ok(p)
    }

    /// `Promise.reject(reason)`.
    pub fn rejected(cx: &mut impl Context, reason: impl IntoJs) -> Result<Promise, JsError> {
        let (p, r) = Promise::new(cx);
        r.reject(cx, reason)?;
        Ok(p)
    }

    /// The current state.
    pub fn state(&self, cx: &mut impl Context) -> PromiseState {
        let (vm, reg) = cx.parts();
        let state = match &vm.obj_for_kind(self.0.raw(reg)).kind {
            ObjectKind::Promise(d) => d.state.clone(),
            _ => RawPromiseState::Pending,
        };
        match state {
            RawPromiseState::Pending => PromiseState::Pending,
            RawPromiseState::Fulfilled(v) => PromiseState::Fulfilled(from_raw(vm, reg, v)),
            RawPromiseState::Rejected(v) => PromiseState::Rejected(from_raw(vm, reg, v)),
        }
    }

    /// `promise.then(on_fulfilled, on_rejected)`.
    pub fn then(
        &self,
        cx: &mut impl Context,
        on_fulfilled: Option<&Function>,
        on_rejected: Option<&Function>,
    ) -> Result<Promise, JsError> {
        let args = [
            on_fulfilled.map_or(Value::Undefined, Value::from),
            on_rejected.map_or(Value::Undefined, Value::from),
        ];
        let r = self.0.call_method(cx, "then", &args)?;
        Promise::from_js(cx, r)
    }
}

// The wrapper types check their kind in `FromJs` (which has the engine);
// `TryFrom<Value>` only checks that the value is an object.
macro_rules! checked_wrapper {
    ($t:ident, $what:literal, $check:ident) => {
        impl std::ops::Deref for $t {
            type Target = Object;
            fn deref(&self) -> &Object {
                &self.0
            }
        }

        impl From<$t> for Object {
            fn from(v: $t) -> Object {
                v.0
            }
        }

        impl TryFrom<Value> for $t {
            type Error = JsError;
            /// Checks the object's kind (the handle knows its runtime).
            fn try_from(v: Value) -> Result<$t, JsError> {
                match v {
                    Value::Object(o) => {
                        if o.0.flags & crate::handle::$check != 0 {
                            Ok($t(o))
                        } else {
                            Err(JsError::type_error(concat!("expected ", $what)))
                        }
                    }
                    v => Err(v.expected($what)),
                }
            }
        }
    };
}

checked_wrapper!(Array, "an array", IS_ARRAY);
checked_wrapper!(Function, "a function", IS_CALLABLE);
checked_wrapper!(Promise, "a promise", IS_PROMISE);
