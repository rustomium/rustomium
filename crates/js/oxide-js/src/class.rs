//! Host classes: Rust structs exposed to JavaScript as classes.

use std::any::TypeId;
use std::cell::RefCell;
use std::marker::PhantomData;
use std::rc::Rc;

use oxide_js_vm::object::{HostClass, HostData, HostPayload, JsObject};
use oxide_js_vm::shape::attrs;
use oxide_js_vm::{ObjRef, ObjectKind, PropertyKey as RawKey, Value as RawValue, Vm};

use crate::context::{CallContext, Context};
use crate::error::JsError;
use crate::handle::Registry;
use crate::native::{NativeImpl, erase, make_native};
use crate::object::{Function, Object};
use crate::value::{IntoJs, Value};

/// The payload of a host class instance.
struct HostBox<T: 'static> {
    value: Rc<RefCell<T>>,
}

impl<T: 'static> std::fmt::Debug for HostBox<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HostBox<{}>", std::any::type_name::<T>())
    }
}

impl<T: 'static> HostPayload for HostBox<T> {}

static INSTANCE_CLASS: HostClass = HostClass {
    name: "RustObject",
    parent: None,
    exotic: None,
};

fn host_value<T: 'static>(vm: &Vm, o: ObjRef) -> Option<Rc<RefCell<T>>> {
    vm.host_data(o)?
        .payload::<HostBox<T>>()
        .map(|b| b.value.clone())
}

fn new_instance<T: 'static>(vm: &mut Vm, proto: ObjRef, value: Rc<RefCell<T>>) -> ObjRef {
    let mut data = HostData::new(&INSTANCE_CLASS);
    data.payload = Some(Box::new(HostBox { value }));
    vm.alloc(JsObject::new(Some(proto), ObjectKind::Host(Box::new(data))))
}

impl Object {
    /// The Rust value of a host class instance (see [`Class`]), if this
    /// object is an instance of a class for `T`.
    ///
    /// The value is shared with the JavaScript object; borrowing it while a
    /// method of the same object runs fails (methods report that as a
    /// `TypeError`, direct `borrow_mut` calls panic).
    pub fn host_data<T: 'static>(&self, cx: &mut impl Context) -> Option<Rc<RefCell<T>>> {
        let (vm, reg) = cx.parts();
        host_value::<T>(vm, self.raw(reg))
    }
}

type Method<T> = Rc<dyn Fn(&mut CallContext<'_>, &mut T) -> Result<Value, JsError>>;
type Setter<T> = Rc<dyn Fn(&mut CallContext<'_>, &mut T, Value) -> Result<(), JsError>>;
type Ctor<T> = Rc<dyn Fn(&mut CallContext<'_>) -> Result<T, JsError>>;

struct Accessor<T: 'static> {
    name: String,
    get: Option<Method<T>>,
    set: Option<Setter<T>>,
}

/// Builds a [`Class`]; see [`Class::builder`].
pub struct ClassBuilder<T: 'static> {
    name: String,
    length: u32,
    ctor: Option<Ctor<T>>,
    methods: Vec<(String, u32, Method<T>)>,
    accessors: Vec<Accessor<T>>,
    statics: Vec<(String, u32, Rc<NativeImpl>)>,
}

impl<T: 'static> std::fmt::Debug for ClassBuilder<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClassBuilder")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// A Rust type `T` exposed to JavaScript as a class.
///
/// Instances are JavaScript objects that own a `T` (shared as
/// `Rc<RefCell<T>>`). Methods and accessors receive `&mut T`. Instances can
/// be created from JavaScript with `new` (if the class has a
/// [`constructor`](ClassBuilder::constructor)) or from Rust with
/// [`Class::instance`]; JavaScript subclasses (`class B extends A`) work.
///
/// ```
/// use oxide_js::{Class, Runtime};
///
/// struct Counter {
///     count: i32,
/// }
///
/// let mut rt = Runtime::new();
/// let class = Class::<Counter>::builder("Counter")
///     .constructor(|cx| Ok(Counter { count: cx.arg::<Option<i32>>(0)?.unwrap_or(0) }))
///     .method("increment", |_cx, this| {
///         this.count += 1;
///         Ok(this.count)
///     })
///     .getter("count", |_cx, this| Ok(this.count))
///     .build(&mut rt)
///     .unwrap();
/// rt.global().set(&mut rt, "Counter", class.constructor()).unwrap();
///
/// let n = rt.eval("const c = new Counter(10); c.increment(); c.count").unwrap();
/// assert_eq!(n.as_number(), Some(11.0));
///
/// // The Rust side sees the same data.
/// let c: oxide_js::Object = rt.eval("c").unwrap().try_into().unwrap();
/// assert_eq!(c.host_data::<Counter>(&mut rt).unwrap().borrow().count, 11);
/// ```
pub struct Class<T: 'static> {
    constructor: Function,
    prototype: Object,
    _type: PhantomData<fn() -> T>,
}

impl<T: 'static> Clone for Class<T> {
    fn clone(&self) -> Self {
        Class {
            constructor: self.constructor.clone(),
            prototype: self.prototype.clone(),
            _type: PhantomData,
        }
    }
}

impl<T: 'static> std::fmt::Debug for Class<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Class")
            .field("type", &std::any::type_name::<T>())
            .field("constructor", &self.constructor)
            .finish()
    }
}

fn this_value<T: 'static>(cx: &CallContext<'_>, class: &str) -> Result<Rc<RefCell<T>>, JsError> {
    match &cx.this {
        RawValue::Object(o) => host_value::<T>(cx.vm, *o),
        _ => None,
    }
    .ok_or_else(|| JsError::type_error(format!("Illegal invocation: `this` is not a {class}")))
}

fn wrap_method<T: 'static>(class: Rc<str>, m: Method<T>) -> Rc<NativeImpl> {
    Rc::new(move |cx: &mut CallContext<'_>| {
        let cell = this_value::<T>(cx, &class)?;
        let mut this = cell.try_borrow_mut().map_err(|_| {
            JsError::type_error(format!(
                "{class} object is already in use (re-entrant call)"
            ))
        })?;
        m(cx, &mut this)
    })
}

fn wrap_setter<T: 'static>(class: Rc<str>, s: Setter<T>) -> Rc<NativeImpl> {
    Rc::new(move |cx: &mut CallContext<'_>| {
        let cell = this_value::<T>(cx, &class)?;
        let v = cx.arg_value(0);
        let mut this = cell.try_borrow_mut().map_err(|_| {
            JsError::type_error(format!(
                "{class} object is already in use (re-entrant call)"
            ))
        })?;
        s(cx, &mut this, v)?;
        Ok(Value::Undefined)
    })
}

impl<T: 'static> Class<T> {
    /// Starts building a class named `name`.
    pub fn builder(name: &str) -> ClassBuilder<T> {
        ClassBuilder {
            name: name.to_owned(),
            length: 0,
            ctor: None,
            methods: Vec::new(),
            accessors: Vec::new(),
            statics: Vec::new(),
        }
    }

    /// The class registered for `T` in `cx`'s runtime by
    /// [`ClassBuilder::build`], if any.
    pub fn lookup(cx: &mut impl Context) -> Option<Class<T>> {
        let (vm, reg) = cx.parts();
        let (c, p) = *reg.classes.borrow().get(&TypeId::of::<T>())?;
        Some(Class {
            constructor: Function(Object::from_ref(vm, reg, c)),
            prototype: Object::from_ref(vm, reg, p),
            _type: PhantomData,
        })
    }

    /// The constructor function (define it as a global to make the class
    /// visible to scripts).
    pub fn constructor(&self) -> &Function {
        &self.constructor
    }

    /// The prototype object holding the methods.
    pub fn prototype(&self) -> &Object {
        &self.prototype
    }

    /// Wraps `value` in a new instance of the class.
    pub fn instance(&self, cx: &mut impl Context, value: T) -> Object {
        let (vm, reg) = cx.parts();
        reg.drain(vm);
        let mark = vm.root_stack_mark();
        let o = new_instance(vm, self.prototype.raw(reg), Rc::new(RefCell::new(value)));
        let h = Object::from_ref(vm, reg, o);
        vm.truncate_roots(mark);
        h
    }
}

impl<T: 'static> ClassBuilder<T> {
    /// Makes the class constructible from JavaScript: `new Name(...)` calls
    /// `f` to create the Rust value. Without a constructor, `new` throws a
    /// `TypeError` and instances come only from [`Class::instance`].
    pub fn constructor<F>(mut self, f: F) -> Self
    where
        F: Fn(&mut CallContext<'_>) -> Result<T, JsError> + 'static,
    {
        self.ctor = Some(Rc::new(f));
        self
    }

    /// The constructor's `length` (declared parameter count; default 0).
    pub fn length(mut self, length: u32) -> Self {
        self.length = length;
        self
    }

    /// Adds a method on the prototype.
    pub fn method<F, R>(mut self, name: &str, f: F) -> Self
    where
        F: Fn(&mut CallContext<'_>, &mut T) -> Result<R, JsError> + 'static,
        R: IntoJs,
    {
        let m: Method<T> = Rc::new(move |cx, this| f(cx, this)?.into_js(cx));
        self.methods.push((name.to_owned(), 0, m));
        self
    }

    fn accessor(&mut self, name: &str) -> &mut Accessor<T> {
        if let Some(i) = self.accessors.iter().position(|a| a.name == name) {
            return &mut self.accessors[i];
        }
        self.accessors.push(Accessor {
            name: name.to_owned(),
            get: None,
            set: None,
        });
        self.accessors.last_mut().expect("just pushed")
    }

    /// Adds a getter on the prototype.
    pub fn getter<F, R>(mut self, name: &str, f: F) -> Self
    where
        F: Fn(&mut CallContext<'_>, &mut T) -> Result<R, JsError> + 'static,
        R: IntoJs,
    {
        let m: Method<T> = Rc::new(move |cx, this| f(cx, this)?.into_js(cx));
        self.accessor(name).get = Some(m);
        self
    }

    /// Adds a setter on the prototype (the assigned value is passed as a
    /// [`Value`]).
    pub fn setter<F>(mut self, name: &str, f: F) -> Self
    where
        F: Fn(&mut CallContext<'_>, &mut T, Value) -> Result<(), JsError> + 'static,
    {
        self.accessor(name).set = Some(Rc::new(f));
        self
    }

    /// Adds a static method on the constructor.
    pub fn static_method<F, R>(mut self, name: &str, f: F) -> Self
    where
        F: Fn(&mut CallContext<'_>) -> Result<R, JsError> + 'static,
        R: IntoJs,
    {
        self.statics.push((name.to_owned(), 0, erase(f)));
        self
    }

    /// Creates the constructor and prototype in `cx`'s runtime and registers
    /// the class for `T` (see [`Class::lookup`]).
    pub fn build(self, cx: &mut impl Context) -> Result<Class<T>, JsError> {
        let (vm, reg) = cx.parts();
        reg.drain(vm);
        let mark = vm.root_stack_mark();
        let class = build_in(vm, reg, self);
        vm.truncate_roots(mark);
        Ok(class)
    }
}

fn build_in<T: 'static>(vm: &mut Vm, reg: &Rc<Registry>, b: ClassBuilder<T>) -> Class<T> {
    let class_name: Rc<str> = Rc::from(b.name.as_str());
    let proto = vm.new_object();
    let proto_handle = Object::from_ref(vm, reg, proto);

    let ctor_impl: Rc<NativeImpl> = {
        let class_name = class_name.clone();
        let user = b.ctor.clone();
        let proto_handle = proto_handle.clone();
        Rc::new(move |cx: &mut CallContext<'_>| {
            let Some(new_target) = cx.new_target else {
                return Err(JsError::type_error(format!(
                    "Class constructor {class_name} cannot be invoked without 'new'"
                )));
            };
            let Some(user) = &user else {
                return Err(JsError::type_error(format!(
                    "Illegal constructor: {class_name}"
                )));
            };
            let value = user(cx)?;
            // Honour subclassing: the prototype comes from new.target.
            let p = cx.vm.get(
                new_target,
                &RawKey::from_static("prototype"),
                &RawValue::Object(new_target),
            );
            let proto = match p {
                Ok(RawValue::Object(p)) => p,
                Ok(_) => proto_handle.raw(&cx.reg),
                Err(t) => return Err(crate::context::throw_to_error(cx.vm, &cx.reg, t)),
            };
            let o = new_instance(cx.vm, proto, Rc::new(RefCell::new(value)));
            Ok(Value::Object(Object::from_ref(cx.vm, &cx.reg, o)))
        })
    };
    let ctor = make_native(vm, reg, &b.name, b.length, true, ctor_impl);
    vm.define_value(ctor, "prototype", RawValue::Object(proto), 0);
    vm.define_value(proto, "constructor", RawValue::Object(ctor), attrs::WC);
    let tag = RawKey::Symbol(vm.symbols.to_string_tag.clone());
    vm.define_value(proto, tag, RawValue::str(&b.name), attrs::CONFIGURABLE);

    for (name, length, m) in b.methods {
        let f = make_native(
            vm,
            reg,
            &name,
            length,
            false,
            wrap_method(class_name.clone(), m),
        );
        vm.define_value(proto, name.as_str(), RawValue::Object(f), attrs::WC);
    }
    for a in b.accessors {
        let get = a.get.map(|m| {
            let name = format!("get {}", a.name);
            make_native(vm, reg, &name, 0, false, wrap_method(class_name.clone(), m))
        });
        let set = a.set.map(|s| {
            let name = format!("set {}", a.name);
            make_native(vm, reg, &name, 1, false, wrap_setter(class_name.clone(), s))
        });
        vm.define_accessor(proto, a.name.as_str(), get, set, attrs::CONFIGURABLE);
    }
    for (name, length, f) in b.statics {
        let f = make_native(vm, reg, &name, length, false, f);
        vm.define_value(ctor, name.as_str(), RawValue::Object(f), attrs::WC);
    }

    // Registered classes live as long as the runtime.
    vm.persistent.add(RawValue::Object(ctor));
    vm.persistent.add(RawValue::Object(proto));
    reg.classes
        .borrow_mut()
        .insert(TypeId::of::<T>(), (ctor, proto));
    Class {
        constructor: Function(Object::from_ref(vm, reg, ctor)),
        prototype: proto_handle,
        _type: PhantomData,
    }
}
