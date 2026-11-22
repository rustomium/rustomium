//! `MutationObserver` and `MutationRecord`.
//!
//! <https://dom.spec.whatwg.org/#mutation-observers>

use rustomium_dom::NodeId;

use crate::Imp;
use crate::dom::node::with_dom;
use crate::generated::{
    MUTATION_OBSERVER_CLASS, MUTATION_RECORD_CLASS, MUTATION_RECORD_SPEC, MutationObserverMethods,
    MutationRecordMethods, dicts,
};
use crate::rt::{self, CallCtx, HostData, HostPayload, JsResult, ObjRef, ObjectKind, Value, Vm};
use crate::state::env;

#[derive(Debug, Clone, Default)]
struct Options {
    child_list: bool,
    attributes: bool,
    character_data: bool,
    subtree: bool,
    attribute_old_value: bool,
    character_data_old_value: bool,
    attribute_filter: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
struct Registration {
    target: NodeId,
    options: Options,
    /// For transient registrations: the registration's original target.
    transient_source: Option<NodeId>,
}

/// Payload of `MutationObserver` objects.
#[derive(Debug)]
pub struct ObserverData {
    callback: Value,
    records: Vec<Value>,
    registrations: Vec<Registration>,
}

impl HostPayload for ObserverData {
    fn trace(&self, mark: &mut dyn FnMut(&Value)) {
        mark(&self.callback);
        for r in &self.records {
            mark(r);
        }
    }
}

/// Payload of `MutationRecord` objects.
#[derive(Debug)]
pub struct RecordData {
    kind: &'static str,
    target: NodeId,
    added: Vec<NodeId>,
    removed: Vec<NodeId>,
    prev: Option<NodeId>,
    next: Option<NodeId>,
    name: Option<String>,
    namespace: Option<String>,
    old_value: Option<String>,
}

impl HostPayload for RecordData {
    fn externals(&self, report: &mut dyn FnMut(u64)) {
        report(self.target.to_bits());
        for n in self
            .added
            .iter()
            .chain(&self.removed)
            .chain(&self.prev)
            .chain(&self.next)
        {
            report(n.to_bits());
        }
    }
}

fn observers(vm: &Vm) -> Vec<ObjRef> {
    env(vm)
        .state
        .borrow()
        .mutation_observers
        .iter()
        .filter_map(|(o, _)| o.as_object())
        .collect()
}

/// Mirrors the targets of `o`'s (non-transient) registrations into the
/// binding state, where the GC hooks find them: an observer stays alive
/// while a node it observes does (see `rt::gc`).
fn sync_targets(vm: &Vm, o: ObjRef) {
    let targets: Vec<NodeId> = data(vm, o)
        .map(|d| {
            d.registrations
                .iter()
                .filter(|r| r.transient_source.is_none())
                .map(|r| r.target)
                .collect()
        })
        .unwrap_or_default();
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    if let Some(e) = st
        .mutation_observers
        .iter_mut()
        .find(|(v, _)| v.as_object() == Some(o))
    {
        e.1 = targets;
    }
}

fn data(vm: &Vm, o: ObjRef) -> Option<&ObserverData> {
    vm.host_data(o)?.payload::<ObserverData>()
}

fn data_mut(vm: &mut Vm, o: ObjRef) -> Option<&mut ObserverData> {
    vm.host_data_mut(o)?.payload_mut::<ObserverData>()
}

/// Kinds of mutation records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    ChildList,
    Attributes,
    CharacterData,
}

#[allow(clippy::too_many_arguments)]
fn queue_record(
    vm: &mut Vm,
    kind: Kind,
    target: NodeId,
    name: Option<&str>,
    namespace: Option<&str>,
    old_value: Option<&str>,
    added: &[NodeId],
    removed: &[NodeId],
    prev: Option<NodeId>,
    next: Option<NodeId>,
) {
    let all = observers(vm);
    if all.is_empty() {
        return;
    }
    let chain: Vec<NodeId> = with_dom(vm, |d| {
        if !d.contains(target) {
            return Vec::new();
        }
        std::iter::once(target).chain(d.ancestors(target)).collect()
    });
    let mut interested: Vec<(ObjRef, Option<String>)> = Vec::new();
    for o in all {
        let Some(regs) = data(vm, o).map(|d| d.registrations.clone()) else {
            continue;
        };
        for r in regs {
            if !chain.contains(&r.target) {
                continue;
            }
            let opts = &r.options;
            if r.target != target && !opts.subtree {
                continue;
            }
            let ok = match kind {
                Kind::Attributes => {
                    opts.attributes
                        && match &opts.attribute_filter {
                            Some(f) => {
                                namespace.is_none() && f.iter().any(|x| Some(x.as_str()) == name)
                            }
                            None => true,
                        }
                }
                Kind::CharacterData => opts.character_data,
                Kind::ChildList => opts.child_list,
            };
            if !ok {
                continue;
            }
            let idx = match interested.iter().position(|(x, _)| *x == o) {
                Some(i) => i,
                None => {
                    interested.push((o, None));
                    interested.len() - 1
                }
            };
            if (kind == Kind::Attributes && opts.attribute_old_value)
                || (kind == Kind::CharacterData && opts.character_data_old_value)
            {
                interested[idx].1 = old_value.map(str::to_owned);
            }
        }
    }
    for (o, old) in interested {
        let rec = RecordData {
            kind: match kind {
                Kind::ChildList => "childList",
                Kind::Attributes => "attributes",
                Kind::CharacterData => "characterData",
            },
            target,
            added: added.to_vec(),
            removed: removed.to_vec(),
            prev,
            next,
            name: name.map(str::to_owned),
            namespace: namespace.map(str::to_owned),
            old_value: old,
        };
        let proto = rt::interface_proto(vm, &MUTATION_RECORD_SPEC);
        let mut hd = HostData::new(&MUTATION_RECORD_CLASS);
        hd.payload = Some(Box::new(rec));
        let r = vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd)));
        if let Some(d) = data_mut(vm, o) {
            d.records.push(Value::Object(r));
        }
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        if !st
            .pending_mutation_observers
            .iter()
            .any(|v| v.as_object() == Some(o))
        {
            st.pending_mutation_observers.push(Value::Object(o));
        }
        let queue = !st.mutation_microtask_queued;
        st.mutation_microtask_queued = true;
        drop(st);
        if queue {
            let f = vm.new_native("notifyMutationObservers", 0, notify, false);
            vm.enqueue_job(oxide_js::vm::vm::Job::Callback {
                f: Value::Object(f),
                args: Vec::new(),
            });
        }
    }
}

/// Queues a `childList` record.
pub fn queue_tree_record(
    vm: &mut Vm,
    target: NodeId,
    added: &[NodeId],
    removed: &[NodeId],
    prev: Option<NodeId>,
    next: Option<NodeId>,
) {
    queue_record(
        vm,
        Kind::ChildList,
        target,
        None,
        None,
        None,
        added,
        removed,
        prev,
        next,
    );
}

/// Queues an `attributes` record.
pub fn queue_attribute_record(
    vm: &mut Vm,
    target: NodeId,
    name: &str,
    namespace: Option<&str>,
    old_value: Option<&str>,
) {
    queue_record(
        vm,
        Kind::Attributes,
        target,
        Some(name),
        namespace,
        old_value,
        &[],
        &[],
        None,
        None,
    );
}

/// Queues a `characterData` record.
pub fn queue_character_data_record(vm: &mut Vm, target: NodeId, old_value: &str) {
    queue_record(
        vm,
        Kind::CharacterData,
        target,
        None,
        None,
        Some(old_value),
        &[],
        &[],
        None,
        None,
    );
}

/// Before `node` is removed from `parent`: subtree observers of `parent`'s
/// inclusive ancestors keep observing `node` until the next notification.
pub fn add_transient_observers(vm: &mut Vm, parent: NodeId, node: NodeId) {
    let all = observers(vm);
    if all.is_empty() {
        return;
    }
    let chain: Vec<NodeId> = with_dom(vm, |d| {
        std::iter::once(parent).chain(d.ancestors(parent)).collect()
    });
    for o in all {
        let Some(d) = data_mut(vm, o) else { continue };
        let mut add = Vec::new();
        for r in &d.registrations {
            if r.options.subtree && chain.contains(&r.target) {
                add.push(Registration {
                    target: node,
                    options: r.options.clone(),
                    transient_source: Some(r.target),
                });
            }
        }
        d.registrations.extend(add);
    }
}

/// The "notify mutation observers" microtask.
fn notify(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let pending = {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        st.mutation_microtask_queued = false;
        std::mem::take(&mut st.pending_mutation_observers)
    };
    for v in &pending {
        vm.root(v);
    }
    for v in pending {
        let Some(o) = v.as_object() else { continue };
        let (records, callback) = match data_mut(vm, o) {
            Some(d) => {
                d.registrations.retain(|r| r.transient_source.is_none());
                (std::mem::take(&mut d.records), d.callback.clone())
            }
            None => continue,
        };
        if records.is_empty() {
            continue;
        }
        let arr = vm.new_array(records);
        if let Err(t) = vm.call(&callback, v.clone(), &[Value::Object(arr), v.clone()]) {
            crate::dom::events::report_exception(vm, t)?;
        }
    }
    Ok(Value::Undefined)
}

impl MutationObserverMethods for Imp {
    fn constructor(vm: &mut Vm, proto: ObjRef, callback: Value) -> JsResult<ObjRef> {
        let mut hd = HostData::new(&MUTATION_OBSERVER_CLASS);
        hd.payload = Some(Box::new(ObserverData {
            callback,
            records: Vec::new(),
            registrations: Vec::new(),
        }));
        let o = vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd)));
        env(vm)
            .state
            .borrow_mut()
            .mutation_observers
            .push((Value::Object(o), Vec::new()));
        Ok(o)
    }

    fn observe(
        vm: &mut Vm,
        this: ObjRef,
        target: NodeId,
        options: dicts::MutationObserverInit,
    ) -> JsResult<()> {
        let mut attributes = options.attributes;
        let mut character_data = options.character_data;
        if options.attribute_old_value.is_some() || options.attribute_filter.is_some() {
            attributes.get_or_insert(true);
        }
        if options.character_data_old_value.is_some() {
            character_data.get_or_insert(true);
        }
        let attributes = attributes.unwrap_or(false);
        let character_data = character_data.unwrap_or(false);
        if !options.child_list && !attributes && !character_data {
            return Err(vm.type_error(
                "The options object must set at least one of 'attributes', 'characterData', or 'childList' to true.",
            ));
        }
        if options.attribute_old_value == Some(true) && !attributes {
            return Err(vm.type_error(
                "The options object may only set 'attributeOldValue' to true when 'attributes' is true or not present.",
            ));
        }
        if options.attribute_filter.is_some() && !attributes {
            return Err(vm.type_error(
                "The options object may only set 'attributeFilter' when 'attributes' is true or not present.",
            ));
        }
        if options.character_data_old_value == Some(true) && !character_data {
            return Err(vm.type_error(
                "The options object may only set 'characterDataOldValue' to true when 'characterData' is true or not present.",
            ));
        }
        let opts = Options {
            child_list: options.child_list,
            attributes,
            character_data,
            subtree: options.subtree,
            attribute_old_value: options.attribute_old_value.unwrap_or(false),
            character_data_old_value: options.character_data_old_value.unwrap_or(false),
            attribute_filter: options.attribute_filter,
        };
        if let Some(d) = data_mut(vm, this) {
            if let Some(r) = d
                .registrations
                .iter_mut()
                .find(|r| r.target == target && r.transient_source.is_none())
            {
                r.options = opts;
                // Remove transient registrations whose source is target.
                d.registrations
                    .retain(|r| r.transient_source != Some(target));
            } else {
                d.registrations.push(Registration {
                    target,
                    options: opts,
                    transient_source: None,
                });
            }
        }
        sync_targets(vm, this);
        Ok(())
    }

    fn disconnect(vm: &mut Vm, this: ObjRef) -> JsResult<()> {
        if let Some(d) = data_mut(vm, this) {
            d.registrations.clear();
            d.records.clear();
        }
        sync_targets(vm, this);
        Ok(())
    }

    fn take_records(vm: &mut Vm, this: ObjRef) -> JsResult<Vec<ObjRef>> {
        Ok(match data_mut(vm, this) {
            Some(d) => std::mem::take(&mut d.records)
                .into_iter()
                .filter_map(|v| v.as_object())
                .collect(),
            None => Vec::new(),
        })
    }
}

fn record(vm: &Vm, o: ObjRef) -> Option<&RecordData> {
    vm.host_data(o)?.payload::<RecordData>()
}

fn static_list(vm: &mut Vm, this: ObjRef, slot: usize, nodes: Vec<NodeId>) -> ObjRef {
    if let Some(Value::Object(l)) = vm.host_data(this).and_then(|h| h.slots.get(slot).cloned()) {
        return l;
    }
    let l = crate::dom::collections::new_node_list(
        vm,
        crate::dom::collections::ListKind::Static(nodes),
    );
    if let Some(h) = vm.host_data_mut(this) {
        while h.slots.len() <= slot {
            h.slots.push(Value::Undefined);
        }
        h.slots[slot] = Value::Object(l);
    }
    l
}

impl MutationRecordMethods for Imp {
    fn type_(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        Ok(record(vm, this)
            .map(|r| r.kind.to_owned())
            .unwrap_or_default())
    }
    fn target(vm: &mut Vm, this: ObjRef) -> JsResult<NodeId> {
        match record(vm, this) {
            Some(r) => Ok(r.target),
            None => Err(vm.type_error("Illegal invocation")),
        }
    }
    fn added_nodes(vm: &mut Vm, this: ObjRef) -> JsResult<ObjRef> {
        let nodes = record(vm, this)
            .map(|r| r.added.clone())
            .unwrap_or_default();
        Ok(static_list(vm, this, 0, nodes))
    }
    fn removed_nodes(vm: &mut Vm, this: ObjRef) -> JsResult<ObjRef> {
        let nodes = record(vm, this)
            .map(|r| r.removed.clone())
            .unwrap_or_default();
        Ok(static_list(vm, this, 1, nodes))
    }
    fn previous_sibling(vm: &mut Vm, this: ObjRef) -> JsResult<Option<NodeId>> {
        Ok(record(vm, this).and_then(|r| r.prev))
    }
    fn next_sibling(vm: &mut Vm, this: ObjRef) -> JsResult<Option<NodeId>> {
        Ok(record(vm, this).and_then(|r| r.next))
    }
    fn attribute_name(vm: &mut Vm, this: ObjRef) -> JsResult<Option<String>> {
        Ok(record(vm, this).and_then(|r| r.name.clone()))
    }
    fn attribute_namespace(vm: &mut Vm, this: ObjRef) -> JsResult<Option<String>> {
        Ok(record(vm, this).and_then(|r| r.namespace.clone()))
    }
    fn old_value(vm: &mut Vm, this: ObjRef) -> JsResult<Option<String>> {
        Ok(record(vm, this).and_then(|r| r.old_value.clone()))
    }
}
