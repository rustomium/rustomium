//! The binding runtime used by the generated glue and the hand-written
//! implementations: `this` checks, WebIDL conversions ([`conv`]), content
//! attribute reflection ([`reflect`]), legacy platform objects with
//! indexed / named properties ([`legacy`]), interface object installation
//! ([`install`]), DOM node wrappers ([`wrap`]) and GC integration ([`gc`]).

pub mod conv;
pub mod gc;
pub mod install;
pub mod legacy;
pub mod reflect;
pub mod stats;
pub mod wrap;

pub use oxide_js::vm::object::ObjectKind;
pub use oxide_js::vm::shape::attrs;
pub use oxide_js::vm::{
    CallCtx, ErrorType, HostClass, HostData, HostExotic, HostNamed, HostPayload, JsResult, JsStr,
    NativeFn, ObjRef, PropertyDescriptor, PropertyKey, Throw, Value, Vm,
};
pub use rustomium_dom::NodeId;

pub use crate::dom::custom_elements::{ce_reactions, html_constructor};
pub use crate::dom::events;
pub use wrap::{node_of_object, wrap_node};

use crate::state::{Env, env};

/// How an interface is exposed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecKind {
    /// A regular interface (interface object + prototype).
    Interface,
    /// A namespace object (e.g. `console`).
    Namespace,
    /// A callback interface (an interface object only if it has constants).
    CallbackInterface,
}

/// An attribute of an interface.
#[derive(Debug, Clone, Copy)]
pub struct AttrSpec {
    /// Name.
    pub name: &'static str,
    /// Getter.
    pub get: Option<NativeFn>,
    /// Setter (`None` for readonly attributes).
    pub set: Option<NativeFn>,
    /// `[LegacyUnforgeable]`: defined on instances, non-configurable.
    pub unforgeable: bool,
}

/// A regular or static operation.
#[derive(Debug, Clone, Copy)]
pub struct OpSpec {
    /// Name.
    pub name: &'static str,
    /// Behaviour.
    pub f: NativeFn,
    /// `length`.
    pub length: u32,
    /// `[LegacyUnforgeable]`.
    pub unforgeable: bool,
}

/// Iteration support of an interface.
#[derive(Debug, Clone, Copy)]
pub enum Iterable {
    /// Not iterable.
    None,
    /// `iterable<V>` over indexed properties (Array.prototype methods).
    Indexed,
    /// Indexed getter without an iterable declaration: `@@iterator` only.
    IndexedSymbolOnly,
    /// `iterable<K, V>`.
    Pairs {
        /// `entries` (also `@@iterator`).
        entries: NativeFn,
        /// `keys`.
        keys: NativeFn,
        /// `values`.
        values: NativeFn,
        /// `forEach`.
        for_each: NativeFn,
    },
}

/// A generated interface description.
#[derive(Debug)]
pub struct InterfaceSpec {
    /// Interface name.
    pub name: &'static str,
    /// Kind.
    pub kind: SpecKind,
    /// Host class of instances.
    pub class: &'static HostClass,
    /// Inherited interface.
    pub parent: Option<&'static InterfaceSpec>,
    /// Realm intrinsic key of the prototype object.
    pub proto_key: &'static str,
    /// Realm intrinsic key of the interface object.
    pub ctor_key: &'static str,
    /// Constructor behaviour (`None` = "Illegal constructor").
    pub constructor: Option<NativeFn>,
    /// Interface object `length`.
    pub ctor_length: u32,
    /// Constants.
    pub constants: &'static [(&'static str, f64)],
    /// Regular attributes.
    pub attributes: &'static [AttrSpec],
    /// Regular operations.
    pub operations: &'static [OpSpec],
    /// Static attributes.
    pub static_attributes: &'static [AttrSpec],
    /// Static operations.
    pub static_operations: &'static [OpSpec],
    /// Iteration support.
    pub iterable: Iterable,
    /// `[Global]`: members live on the global object.
    pub global: bool,
    /// `[LegacyNoInterfaceObject]`.
    pub no_interface_object: bool,
    /// `[LegacyWindowAlias]` names.
    pub aliases: &'static [&'static str],
    /// `[Unscopable]` member names.
    pub unscopables: &'static [&'static str],
}

/// Conversion of Rust values returned by implementations to JS values.
pub trait IntoJs {
    /// Converts `self`.
    fn into_js(self, vm: &mut Vm) -> Value;
}

impl IntoJs for () {
    fn into_js(self, _vm: &mut Vm) -> Value {
        Value::Undefined
    }
}

impl IntoJs for bool {
    fn into_js(self, _vm: &mut Vm) -> Value {
        Value::Bool(self)
    }
}

macro_rules! num_into_js {
    ($($t:ty),*) => {$(
        impl IntoJs for $t {
            fn into_js(self, _vm: &mut Vm) -> Value {
                Value::Number(self as f64)
            }
        }
    )*};
}
num_into_js!(i8, u8, i16, u16, i32, u32, i64, u64, f64);

impl IntoJs for String {
    fn into_js(self, _vm: &mut Vm) -> Value {
        Value::String(JsStr::from(self.as_str()))
    }
}

impl IntoJs for &str {
    fn into_js(self, _vm: &mut Vm) -> Value {
        Value::String(JsStr::from(self))
    }
}

impl IntoJs for JsStr {
    fn into_js(self, _vm: &mut Vm) -> Value {
        Value::String(self)
    }
}

impl IntoJs for Value {
    fn into_js(self, _vm: &mut Vm) -> Value {
        self
    }
}

impl IntoJs for ObjRef {
    fn into_js(self, _vm: &mut Vm) -> Value {
        Value::Object(self)
    }
}

impl IntoJs for NodeId {
    fn into_js(self, vm: &mut Vm) -> Value {
        Value::Object(wrap_node(vm, self))
    }
}

impl<T: IntoJs> IntoJs for Option<T> {
    fn into_js(self, vm: &mut Vm) -> Value {
        match self {
            Some(v) => v.into_js(vm),
            None => Value::Null,
        }
    }
}

impl<T: IntoJs> IntoJs for Vec<T> {
    fn into_js(self, vm: &mut Vm) -> Value {
        let mut values = Vec::with_capacity(self.len());
        for v in self {
            let v = v.into_js(vm);
            vm.root(&v);
            values.push(v);
        }
        Value::Object(vm.new_array(values))
    }
}

impl<T: IntoJs> IntoJs for Vec<(String, T)> {
    fn into_js(self, vm: &mut Vm) -> Value {
        let o = vm.new_object();
        for (k, v) in self {
            let v = v.into_js(vm);
            define_data(vm, o, &k, v);
        }
        Value::Object(o)
    }
}

/// Defines an enumerable, writable, configurable data property.
pub fn define_data(vm: &mut Vm, o: ObjRef, name: &str, v: Value) {
    vm.define_value(o, PropertyKey::from_static(name), v, attrs::WEC);
}

/// `throw new TypeError(msg)`.
pub fn type_error(vm: &mut Vm, msg: &str) -> Throw {
    vm.type_error(msg)
}

/// The legacy `code` of a DOMException name.
pub fn dom_exception_code(name: &str) -> u16 {
    match name {
        "IndexSizeError" => 1,
        "DOMStringSizeError" => 2,
        "HierarchyRequestError" => 3,
        "WrongDocumentError" => 4,
        "InvalidCharacterError" => 5,
        "NoDataAllowedError" => 6,
        "NoModificationAllowedError" => 7,
        "NotFoundError" => 8,
        "NotSupportedError" => 9,
        "InUseAttributeError" => 10,
        "InvalidStateError" => 11,
        "SyntaxError" => 12,
        "InvalidModificationError" => 13,
        "NamespaceError" => 14,
        "InvalidAccessError" => 15,
        "ValidationError" => 16,
        "TypeMismatchError" => 17,
        "SecurityError" => 18,
        "NetworkError" => 19,
        "AbortError" => 20,
        "URLMismatchError" => 21,
        "QuotaExceededError" => 22,
        "TimeoutError" => 23,
        "InvalidNodeTypeError" => 24,
        "DataCloneError" => 25,
        _ => 0,
    }
}

/// Creates a `DOMException` object.
pub fn make_dom_exception(vm: &mut Vm, name: &str, message: &str) -> Value {
    crate::dom::exception::create(vm, None, message, name)
}

/// Creates a throw completion of a new `DOMException`.
pub fn dom_exception(vm: &mut Vm, name: &str, message: &str) -> Throw {
    Throw::Value(make_dom_exception(vm, name, message))
}

/// Converts a DOM mutation error to a `DOMException`.
pub fn dom_error(vm: &mut Vm, e: rustomium_dom::DomException) -> Throw {
    let msg = match e {
        rustomium_dom::DomException::HierarchyRequestError => {
            "The operation would yield an incorrect node tree."
        }
        rustomium_dom::DomException::NotFoundError => "The object can not be found here.",
        rustomium_dom::DomException::NotSupportedError => "The operation is not supported.",
    };
    dom_exception(vm, &e.to_string(), msg)
}

/// The exception thrown by generated defaults for unimplemented members.
pub fn not_implemented(vm: &mut Vm, what: &str) -> Throw {
    dom_exception(
        vm,
        "NotSupportedError",
        &format!("{what} is not implemented"),
    )
}

/// Called by generated defaults of unimplemented node attributes, which
/// return a default value: warns once per member on the console.
pub fn unimplemented(vm: &mut Vm, what: &'static str) {
    let env = env(vm);
    let first = env.state.borrow_mut().unimplemented.insert(what);
    if first {
        crate::dom::window::console_message(
            vm,
            "warn",
            &format!("{what} is not implemented (a default value is used)"),
        );
    }
}

fn illegal_invocation(vm: &mut Vm, class: &'static HostClass, this: &Value) -> Throw {
    let what = match this {
        Value::Object(o) => match vm.host_data(*o) {
            Some(h) => h.class.name.to_owned(),
            None => "a non-platform object".to_owned(),
        },
        other => other.type_name().to_owned(),
    };
    vm.type_error(&format!(
        "Illegal invocation: expected a {}, got {what}",
        class.name
    ))
}

/// Whether `o` is a host object implementing `class` (or a subclass).
pub fn implements(vm: &Vm, o: ObjRef, class: &'static HostClass) -> bool {
    vm.host_data(o).is_some_and(|h| h.class.is_a(class))
}

/// Checks that `this` is a node wrapper implementing `class`.
pub fn this_node(vm: &mut Vm, this: &Value, class: &'static HostClass) -> JsResult<NodeId> {
    if let Value::Object(o) = this
        && let Some(h) = vm.host_data(*o)
        && h.class.is_a(class)
        && let Some(e) = wrap::external_of(h)
    {
        let id = NodeId::from_bits(e);
        // The binding state is borrowed, not cloned: this runs on every
        // call of a DOM member.
        if vm
            .embedder_ref::<Env>()
            .is_some_and(|env| env.dom.borrow().contains(id))
        {
            return Ok(id);
        }
    }
    Err(illegal_invocation(vm, class, this))
}

/// Checks that `this` is a host object implementing `class`.
pub fn this_object(vm: &mut Vm, this: &Value, class: &'static HostClass) -> JsResult<ObjRef> {
    // WebIDL: an undefined/null `this` means the current global object.
    let global;
    let this = if this.is_nullish() {
        global = Value::Object(vm.current_realm().global);
        &global
    } else {
        this
    };
    if let Value::Object(o) = this
        && implements(vm, *o, class)
    {
        return Ok(*o);
    }
    Err(illegal_invocation(vm, class, this))
}

/// Like [`this_object`], but `undefined`/`null` mean the current global
/// object (members of `[Global]` interfaces called as plain functions).
pub fn this_global(vm: &mut Vm, this: &Value, class: &'static HostClass) -> JsResult<ObjRef> {
    if this.is_nullish() {
        let g = vm.current_realm().global;
        return this_object(vm, &Value::Object(g), class);
    }
    this_object(vm, this, class)
}

/// The prototype for a constructed object: `newTarget.prototype` if it is
/// an object, else the realm's interface prototype.
pub fn proto_from_new_target(
    vm: &mut Vm,
    new_target: ObjRef,
    spec: &'static InterfaceSpec,
) -> JsResult<ObjRef> {
    let p = vm.get_prop(new_target, "prototype")?;
    if let Value::Object(p) = p {
        return Ok(p);
    }
    let realm = vm.get_function_realm(new_target)?;
    let saved = vm.realm;
    vm.realm = realm;
    let proto = interface_proto(vm, spec);
    vm.realm = saved;
    Ok(proto)
}

/// The current realm's prototype object of an interface.
pub fn interface_proto(vm: &Vm, spec: &InterfaceSpec) -> ObjRef {
    vm.intrinsic(spec.proto_key)
        .unwrap_or(vm.intrinsics().object_prototype)
}

/// `[PutForwards=fwd]`: `this[attr][fwd] = v`.
pub fn put_forwards(
    vm: &mut Vm,
    this: &Value,
    attr: &str,
    fwd: &str,
    v: &Value,
) -> JsResult<Value> {
    let target = vm.get_v(this, &PropertyKey::from_static(attr))?;
    if !target.is_object() {
        return Err(vm.type_error(&format!("'{attr}' is not an object")));
    }
    vm.set_v(&target, PropertyKey::from_static(fwd), v.clone(), true)?;
    Ok(Value::Undefined)
}

/// `[Replaceable]`: defines an own data property on `this`.
pub fn replaceable_set(vm: &mut Vm, this: &Value, attr: &str, v: &Value) -> JsResult<Value> {
    let this = if this.is_nullish() {
        Value::Object(vm.current_realm().global)
    } else {
        this.clone()
    };
    let Value::Object(o) = this else {
        return Err(vm.type_error("Illegal invocation"));
    };
    vm.create_data_property_or_throw(o, PropertyKey::from_static(attr), v.clone())?;
    Ok(Value::Undefined)
}

/// The host object behind `this` for event handler attributes.
fn event_target_object(vm: &mut Vm, this: &Value, class: &'static HostClass) -> JsResult<ObjRef> {
    // `SVGElement` and `MathMLElement` have the functions of `HTMLElement`
    // (`dom::svg::copy_html_members`).
    let class = if std::ptr::eq(class, &crate::generated::HTML_ELEMENT_CLASS) {
        &crate::generated::ELEMENT_CLASS
    } else {
        class
    };
    this_global(vm, this, class)
}

/// Getter of an event handler IDL attribute (`onclick`, …).
pub fn event_handler_get(
    vm: &mut Vm,
    this: &Value,
    class: &'static HostClass,
    event: &str,
) -> JsResult<Value> {
    let o = event_target_object(vm, this, class)?;
    let o = crate::dom::events::forwarded_handler_target(vm, o, event);
    Ok(crate::dom::events::get_event_handler(vm, o, event))
}

/// Setter of an event handler IDL attribute.
pub fn event_handler_set(
    vm: &mut Vm,
    this: &Value,
    class: &'static HostClass,
    event: &str,
    v: &Value,
) -> JsResult<Value> {
    let o = event_target_object(vm, this, class)?;
    let o = crate::dom::events::forwarded_handler_target(vm, o, event);
    let handler = if v.is_object() {
        v.clone()
    } else {
        Value::Null
    };
    crate::dom::events::set_event_handler(vm, o, event, handler);
    Ok(Value::Undefined)
}

/// Kinds of pair iterators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IterKind {
    /// `[key, value]` pairs.
    Entries,
    /// Keys.
    Keys,
    /// Values.
    Values,
}

/// Creates an iterator over a snapshot of `pairs` (pair iterators).
pub fn make_pair_iterator(vm: &mut Vm, pairs: Vec<(Value, Value)>, kind: IterKind) -> Value {
    let mut items = Vec::with_capacity(pairs.len());
    for (k, v) in pairs {
        let item = match kind {
            IterKind::Keys => k,
            IterKind::Values => v,
            IterKind::Entries => Value::Object(vm.new_array(vec![k, v])),
        };
        vm.root(&item);
        items.push(item);
    }
    let arr = vm.new_array(items);
    let values = Value::Object(vm.intrinsics().array_proto_values);
    vm.call(&values, Value::Object(arr), &[])
        .unwrap_or(Value::Undefined)
}

/// `forEach(callback, thisArg)` over a snapshot of pairs.
pub fn pair_for_each(vm: &mut Vm, c: &CallCtx<'_>, pairs: Vec<(Value, Value)>) -> JsResult<Value> {
    let cb = c.arg(0);
    if !vm.is_callable(&cb) {
        return Err(vm.type_error("forEach callback is not a function"));
    }
    for (k, v) in pairs {
        vm.call(&cb, c.arg(1), &[v, k, c.this.clone()])?;
    }
    Ok(Value::Undefined)
}

/// Shorthand: the binding state.
pub fn state(vm: &Vm) -> std::rc::Rc<Env> {
    env(vm)
}
