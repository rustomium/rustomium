//! DOM node wrappers ("reflectors", decision D-05).
//!
//! A node's JS wrapper is a host object whose payload
//! ([`EventTargetData::node`]) holds the node's [`NodeId`] and whose class
//! is the node's most derived interface.
//! The node stores the wrapper handle in its [`Reflector`] slot, so asking
//! for the same node twice yields the same object (`node === node`). The GC
//! hooks ([`super::gc`]) keep the two alive together.

use rustomium_dom::{NodeId, Reflector};

use super::{HostData, JsResult, ObjRef, ObjectKind, PropertyKey, Value, Vm, attrs};
use crate::dom::events::EventTargetData;
use crate::state::env;

/// The external id behind a host object: the node of a node wrapper, or
/// the document of a window ([`HostData::external`]).
#[inline]
pub fn external_of(h: &HostData) -> Option<u64> {
    match h.external {
        Some(e) => Some(e),
        None => h
            .payload::<EventTargetData>()
            .and_then(|p| p.node)
            .map(NodeId::to_bits),
    }
}

/// The wrapper of `id` (created on first use).
pub fn wrap_node(vm: &mut Vm, id: NodeId) -> ObjRef {
    // The common case, a node that has its wrapper, borrows the binding
    // state without touching its reference count and computes nothing
    // else (no interface lookup, no window search).
    let existing = match vm.embedder_ref::<crate::state::Env>() {
        Some(env) => {
            let dom = env.dom.borrow();
            if !dom.contains(id) {
                drop(dom);
                // Cannot happen for ids obtained from live wrappers; return
                // a detached placeholder instead of panicking.
                return vm.new_object();
            }
            dom.reflector(id)
        }
        None => None,
    };
    if let Some(Reflector(bits)) = existing {
        let o = ObjRef::from_bits(bits);
        if vm
            .host_data(o)
            .is_some_and(|h| external_of(h) == Some(id.to_bits()))
        {
            super::stats::hit("wrap:hit");
            return o;
        }
    }
    super::stats::hit("wrap:new");
    let env = env(vm);
    let (spec, doc) = {
        let dom = env.dom.borrow();
        if !dom.contains(id) {
            drop(dom);
            return vm.new_object();
        }
        (
            crate::dom::html::spec_for_node(&dom, id),
            dom.node_document(id),
        )
    };
    // Wrappers live in the realm of the node document's window.
    let saved = vm.realm;
    if let Some(realm) = crate::frames::window_realm_for_document(&env, doc) {
        vm.realm = realm;
    }
    let proto = super::interface_proto(vm, spec);
    let mut data = HostData::new(spec.class);
    data.payload = Some(Box::new(EventTargetData {
        node: Some(id),
        ..EventTargetData::default()
    }));
    let o = vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(data)));
    if super::install::has_unforgeables(spec) {
        super::install::define_unforgeables(vm, o, spec);
    }
    vm.realm = saved;
    env.dom
        .borrow_mut()
        .set_reflector(id, Some(Reflector(o.to_bits())));
    env.young_wrappers.borrow_mut().push(id);
    o
}

/// Creates the wrapper of a node that was just created by a constructor
/// with an explicit prototype (`new Text()`, subclassing).
pub fn wrap_node_with_proto(vm: &mut Vm, id: NodeId, proto: ObjRef) -> ObjRef {
    let o = wrap_node(vm, id);
    vm.set_proto_raw(o, Some(proto));
    o
}

/// The node behind a wrapper.
pub fn node_of_object(vm: &mut Vm, o: ObjRef) -> JsResult<NodeId> {
    match vm.host_data(o).and_then(external_of) {
        Some(e) => Ok(NodeId::from_bits(e)),
        None => Err(vm.type_error("Illegal invocation")),
    }
}

/// The node behind a value, if it is a node wrapper.
pub fn node_of_value(vm: &Vm, v: &Value) -> Option<NodeId> {
    let Value::Object(o) = v else { return None };
    let h = vm.host_data(*o)?;
    if !h.class.is_a(&crate::generated::NODE_CLASS) {
        return None;
    }
    external_of(h).map(NodeId::from_bits)
}

/// A per-wrapper cache for `[SameObject]` attributes (`classList`,
/// `childNodes`, …): returns the cached value of `key` on node `id`'s
/// wrapper, creating it with `make` on first use.
pub fn cached(
    vm: &mut Vm,
    id: NodeId,
    key: &str,
    make: impl FnOnce(&mut Vm) -> JsResult<Value>,
) -> JsResult<Value> {
    let w = wrap_node(vm, id);
    vm.root(&Value::Object(w));
    let cache = match vm.host_data(w).and_then(|h| h.slots.first().cloned()) {
        Some(Value::Object(c)) => c,
        _ => {
            let c = vm.new_object_with(None, ObjectKind::Ordinary);
            if let Some(h) = vm.host_data_mut(w) {
                if h.slots.is_empty() {
                    h.slots.push(Value::Object(c));
                } else {
                    h.slots[0] = Value::Object(c);
                }
            }
            c
        }
    };
    super::stats::hit("wrap:cached");
    let k = PropertyKey::from_static(key);
    if let Some(v) = vm.ordinary_get_own(cache, &k).and_then(|d| d.value) {
        return Ok(v);
    }
    let v = make(vm)?;
    vm.define_value(cache, k, v.clone(), attrs::WEC);
    Ok(v)
}
