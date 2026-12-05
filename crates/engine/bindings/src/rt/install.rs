//! Creation of interface objects, interface prototype objects and
//! namespace objects in a realm (<https://webidl.spec.whatwg.org/#es-interfaces>).

use super::{
    AttrSpec, CallCtx, InterfaceSpec, Iterable, JsResult, ObjRef, ObjectKind, OpSpec, PropertyKey,
    SpecKind, Value, Vm, attrs,
};
use oxide_js::vm::JsStr;

fn illegal_constructor(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Err(vm.type_error("Illegal constructor"))
}

fn define_attr(vm: &mut Vm, target: ObjRef, a: &AttrSpec, configurable: bool) {
    let get = a
        .get
        .map(|g| vm.new_native(JsStr::from(format!("get {}", a.name)), 0, g, false));
    let set = a
        .set
        .map(|s| vm.new_native(JsStr::from(format!("set {}", a.name)), 1, s, false));
    let mut flags = attrs::ENUMERABLE;
    if configurable {
        flags |= attrs::CONFIGURABLE;
    }
    vm.define_accessor(target, PropertyKey::from_static(a.name), get, set, flags);
}

fn define_op(vm: &mut Vm, target: ObjRef, o: &OpSpec, configurable: bool) {
    let f = vm.new_native(PropertyKey::from_static(o.name), o.length, o.f, false);
    let flags = if configurable {
        attrs::WEC
    } else {
        attrs::ENUMERABLE
    };
    vm.define_value(
        target,
        PropertyKey::from_static(o.name),
        Value::Object(f),
        flags,
    );
}

fn define_consts(vm: &mut Vm, target: ObjRef, spec: &InterfaceSpec) {
    for (name, v) in spec.constants {
        vm.define_value(
            target,
            PropertyKey::from_static(name),
            Value::Number(*v),
            attrs::ENUMERABLE,
        );
    }
}

fn define_global(vm: &mut Vm, global: ObjRef, name: &str, v: ObjRef) {
    vm.define_value(
        global,
        PropertyKey::from_static(name),
        Value::Object(v),
        attrs::WRITABLE | attrs::CONFIGURABLE,
    );
}

/// Defines the `[LegacyUnforgeable]` members of `spec` and its ancestors on
/// an instance.
pub fn define_unforgeables(vm: &mut Vm, obj: ObjRef, spec: &InterfaceSpec) {
    let mut cur = Some(spec);
    while let Some(s) = cur {
        for a in s.attributes.iter().filter(|a| a.unforgeable) {
            define_attr(vm, obj, a, false);
        }
        for o in s.operations.iter().filter(|o| o.unforgeable) {
            define_op(vm, obj, o, false);
        }
        cur = s.parent;
    }
}

/// Whether `spec` or an ancestor has `[LegacyUnforgeable]` members.
///
/// Asked for every new node wrapper; the answer is remembered per
/// interface (specs are static), since the walk visits every attribute
/// and operation of the interface and its ancestors.
pub fn has_unforgeables(spec: &'static InterfaceSpec) -> bool {
    thread_local! {
        static KNOWN: std::cell::RefCell<std::collections::HashMap<usize, bool>> =
            std::cell::RefCell::new(std::collections::HashMap::new());
    }
    let key = std::ptr::from_ref(spec) as usize;
    if let Some(v) = KNOWN.with_borrow(|m| m.get(&key).copied()) {
        return v;
    }
    let v = scan_unforgeables(spec);
    KNOWN.with_borrow_mut(|m| m.insert(key, v));
    v
}

fn scan_unforgeables(spec: &InterfaceSpec) -> bool {
    let mut cur = Some(spec);
    while let Some(s) = cur {
        if s.attributes.iter().any(|a| a.unforgeable) || s.operations.iter().any(|o| o.unforgeable)
        {
            return true;
        }
        cur = s.parent;
    }
    false
}

/// Installs one interface in the current realm, defining its global
/// property on `global`.
pub fn install_interface(vm: &mut Vm, global: ObjRef, spec: &'static InterfaceSpec) {
    let tag = PropertyKey::Symbol(vm.symbols.to_string_tag.clone());
    match spec.kind {
        SpecKind::Namespace => {
            let o = vm.new_object();
            vm.define_value(o, tag, Value::str(spec.name), attrs::CONFIGURABLE);
            for a in spec.attributes {
                define_attr(vm, o, a, true);
            }
            for op in spec.operations.iter().chain(spec.static_operations) {
                define_op(vm, o, op, true);
            }
            define_global(vm, global, spec.name, o);
            vm.intrinsics_mut().extra.insert(spec.ctor_key, o);
            return;
        }
        SpecKind::CallbackInterface => {
            if spec.constants.is_empty() {
                return;
            }
            let f = vm.new_native(spec.name, 0, illegal_constructor, false);
            define_consts(vm, f, spec);
            define_global(vm, global, spec.name, f);
            vm.intrinsics_mut().extra.insert(spec.ctor_key, f);
            return;
        }
        SpecKind::Interface => {}
    }
    let parent_proto = match spec.parent {
        Some(p) => super::interface_proto(vm, p),
        None if spec.name == "DOMException" => vm.intrinsics().error_prototype,
        None => vm.intrinsics().object_prototype,
    };
    let proto = vm.new_object_with(Some(parent_proto), ObjectKind::Ordinary);
    let parent_ctor = spec
        .parent
        .and_then(|p| vm.intrinsic(p.ctor_key))
        .unwrap_or(vm.intrinsics().function_prototype);
    let ctor = vm.new_native(
        spec.name,
        spec.ctor_length,
        spec.constructor.unwrap_or(illegal_constructor),
        true,
    );
    vm.set_proto_raw(ctor, Some(parent_ctor));
    vm.define_value(ctor, "prototype", Value::Object(proto), 0);
    vm.define_value(proto, "constructor", Value::Object(ctor), attrs::WC);
    vm.define_value(proto, tag, Value::str(spec.name), attrs::CONFIGURABLE);
    define_consts(vm, ctor, spec);
    define_consts(vm, proto, spec);
    let member_target = if spec.global { global } else { proto };
    for a in spec.attributes {
        if a.unforgeable {
            if spec.global {
                define_attr(vm, global, a, false);
            }
            continue;
        }
        define_attr(vm, member_target, a, true);
    }
    for o in spec.operations {
        if o.unforgeable {
            if spec.global {
                define_op(vm, global, o, false);
            }
            continue;
        }
        define_op(vm, member_target, o, true);
    }
    for a in spec.static_attributes {
        define_attr(vm, ctor, a, true);
    }
    for o in spec.static_operations {
        define_op(vm, ctor, o, true);
    }
    let iter_key = PropertyKey::Symbol(vm.symbols.iterator.clone());
    match spec.iterable {
        Iterable::None => {}
        Iterable::Indexed | Iterable::IndexedSymbolOnly => {
            let values = vm.intrinsics().array_proto_values;
            vm.define_value(proto, iter_key, Value::Object(values), attrs::WC);
            if matches!(spec.iterable, Iterable::Indexed) {
                let ap = vm.intrinsics().array_prototype;
                for name in ["entries", "keys", "forEach"] {
                    let f = vm.get_prop(ap, name).unwrap_or_default();
                    vm.define_value(proto, name, f, attrs::WEC);
                }
                vm.define_value(proto, "values", Value::Object(values), attrs::WEC);
            }
        }
        Iterable::Pairs {
            entries,
            keys,
            values,
            for_each,
        } => {
            let e = vm.new_native("entries", 0, entries, false);
            vm.define_value(proto, "entries", Value::Object(e), attrs::WEC);
            vm.define_value(proto, iter_key, Value::Object(e), attrs::WC);
            let k = vm.new_native("keys", 0, keys, false);
            vm.define_value(proto, "keys", Value::Object(k), attrs::WEC);
            let v = vm.new_native("values", 0, values, false);
            vm.define_value(proto, "values", Value::Object(v), attrs::WEC);
            let f = vm.new_native("forEach", 1, for_each, false);
            vm.define_value(proto, "forEach", Value::Object(f), attrs::WEC);
        }
    }
    if !spec.unscopables.is_empty() {
        let key = PropertyKey::Symbol(vm.symbols.unscopables.clone());
        let existing = vm.ordinary_get_own(proto, &key).and_then(|d| d.value);
        let u = match existing {
            Some(Value::Object(u)) => u,
            _ => vm.new_object_with(None, ObjectKind::Ordinary),
        };
        for name in spec.unscopables {
            vm.define_value(
                u,
                PropertyKey::from_static(name),
                Value::Bool(true),
                attrs::WEC,
            );
        }
        vm.define_value(proto, key, Value::Object(u), attrs::CONFIGURABLE);
    }
    vm.intrinsics_mut().extra.insert(spec.proto_key, proto);
    vm.intrinsics_mut().extra.insert(spec.ctor_key, ctor);
    if !spec.no_interface_object {
        define_global(vm, global, spec.name, ctor);
        for alias in spec.aliases {
            define_global(vm, global, alias, ctor);
        }
    }
}

/// Installs every interface of `specs` (parents first).
pub fn install_all(vm: &mut Vm, global: ObjRef, specs: &[&'static InterfaceSpec]) {
    for spec in specs {
        install_interface(vm, global, spec);
    }
    // Unscopables of ancestors are inherited through the prototype chain,
    // but WebIDL merges them into each prototype's own object.
    for spec in specs {
        if spec.unscopables.is_empty() || spec.kind != SpecKind::Interface {
            continue;
        }
    }
}
