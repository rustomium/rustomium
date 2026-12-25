//! Custom elements (HTML §4.13): `CustomElementRegistry`, element
//! definitions, the upgrade and creation algorithms, the `[HTMLConstructor]`
//! behaviour of HTML element interfaces, lifecycle callbacks through the
//! custom element reactions stack (`[CEReactions]`), and `ElementInternals`.
//!
//! <https://html.spec.whatwg.org/multipage/custom-elements.html>
//!
//! - Definitions live in [`CeState`] (part of the binding [`Env`]); a
//!   definition's id is stored in the element's custom element data in the
//!   DOM ([`rustomium_dom::CustomElementInfo::definition`]), next to its
//!   custom element state (which `:defined` reads).
//! - `[CEReactions]` members are wrapped by the generated glue in
//!   [`ce_reactions`]: an element queue is pushed before the member runs and
//!   the queued reactions run before it returns. Reactions enqueued with an
//!   empty stack go to the backup element queue, processed in a microtask.
//! - The parser creates elements without running scripts; elements that
//!   may be custom are upgraded when they are connected (on insertion,
//!   `define()` and [`upgrade_parsed`] after each parser step).

use std::collections::{HashMap, VecDeque};

use oxide_js::vm::GcMarker;
use oxide_js::vm::vm::Job;
use rustomium_dom::{
    CustomElementState, Dom, FormDatum, FormValue, Namespace, NodeId, is_valid_custom_element_name,
};

use crate::Imp;
use crate::dom::node::{with_dom, with_dom_mut};
use crate::generated::{
    CUSTOM_ELEMENT_REGISTRY_CLASS, CUSTOM_ELEMENT_REGISTRY_SPEC, CustomElementRegistryMethods,
    ELEMENT_INTERNALS_CLASS, ELEMENT_INTERNALS_SPEC, ElementInternalsMethods, dicts, unions,
};
use crate::rt::{
    self, CallCtx, HostData, HostPayload, InterfaceSpec, JsResult, ObjRef, ObjectKind, Throw,
    Value, Vm,
};
use crate::state::{Env, env};

/// Lifecycle callback names, in the order `define()` gets them.
const CALLBACKS: [&str; 5] = [
    "connectedCallback",
    "disconnectedCallback",
    "connectedMoveCallback",
    "adoptedCallback",
    "attributeChangedCallback",
];
const CONNECTED: usize = 0;
const DISCONNECTED: usize = 1;
const ADOPTED: usize = 3;
const ATTRIBUTE_CHANGED: usize = 4;

/// Indices of [`FORM_CALLBACKS`].
const FORM_ASSOCIATED: usize = 0;
const FORM_RESET: usize = 1;
const FORM_DISABLED: usize = 2;

/// Form-associated callback names.
const FORM_CALLBACKS: [&str; 4] = [
    "formAssociatedCallback",
    "formResetCallback",
    "formDisabledCallback",
    "formStateRestoreCallback",
];

/// A custom element definition.
#[derive(Debug)]
pub struct Definition {
    /// The registry (a `CustomElementRegistry` object) it belongs to;
    /// `None` once its window was discarded (the definition then matches
    /// nothing and holds no JS value: see `discard_registry`).
    pub registry: Option<ObjRef>,
    /// Name.
    pub name: String,
    /// Local name (`extends` for customized built-ins).
    pub local_name: String,
    /// The constructor.
    pub ctor: Value,
    /// `constructor.prototype` at definition time.
    pub proto: Value,
    /// Observed attributes.
    pub observed: Vec<String>,
    /// Lifecycle callbacks (connected, disconnected, connectedMove, adopted,
    /// attributeChanged; `Undefined` if absent).
    pub callbacks: [Value; 5],
    /// Form-associated callbacks (associated, reset, disabled, stateRestore).
    pub form_callbacks: [Value; 4],
    /// `static formAssociated`.
    pub form_associated: bool,
    /// `disabledFeatures` contains `"internals"`.
    pub disable_internals: bool,
    /// `disabledFeatures` contains `"shadow"`.
    pub disable_shadow: bool,
    /// The construction stack (`None` = "already constructed" marker).
    pub construction_stack: Vec<Option<NodeId>>,
}

/// A custom element reaction.
#[derive(Debug)]
enum Reaction {
    Upgrade(u32),
    Callback(Value, Vec<Value>),
}

/// Custom element state of a binding runtime.
#[derive(Debug, Default)]
pub struct CeState {
    /// All definitions (index = definition id).
    pub defs: Vec<Definition>,
    /// `CustomElementRegistry` objects of the page's windows: (global,
    /// registry). A discarded window's entry is removed; its registry
    /// object lives on in the window's [`REGISTRY_SLOT`] while scripts can
    /// still reach the window.
    registries: Vec<(ObjRef, ObjRef)>,
    /// Registries whose "element definition is running" flag is set.
    defining: Vec<ObjRef>,
    /// Pending `whenDefined()` promises: (registry, name, promise, resolve).
    when_defined: Vec<(ObjRef, String, Value, Value)>,
    /// Custom element reaction queues.
    reactions: HashMap<NodeId, VecDeque<Reaction>>,
    /// The custom element reactions stack.
    stack: Vec<Vec<NodeId>>,
    /// The backup element queue.
    backup: Vec<NodeId>,
    /// A microtask to process the backup queue is queued.
    backup_queued: bool,
    /// Elements whose `attachInternals()` was called (not a root: the
    /// `ElementInternals` object keeps its element alive, not the other
    /// way round; ids of freed nodes are dropped as the set grows).
    internals: std::collections::HashSet<NodeId>,
    /// The form-associated custom elements (not a root either).
    form_elements: Vec<NodeId>,
    /// The ids they name in `form` attributes (or did).
    form_names: std::collections::HashSet<String>,
    /// Slots with a pending `slotchange` ("signal slots").
    pub(crate) signal_slots: Vec<NodeId>,
    /// A microtask to fire `slotchange` events is queued.
    pub(crate) slot_microtask: bool,
}

/// Forgets the custom element registry of the discarded window `global`:
/// its definitions keep their names (definition ids stay valid) but drop
/// their constructors and callbacks, so the window's realm is not kept
/// alive by them.
pub(crate) fn discard_registry(env: &Env, global: ObjRef) {
    let mut st = env.custom.borrow_mut();
    let Some(i) = st.registries.iter().position(|(g, _)| *g == global) else {
        return;
    };
    let (_, registry) = st.registries.remove(i);
    st.when_defined.retain(|(r, ..)| *r != registry);
    st.defining.retain(|r| *r != registry);
    for d in st.defs.iter_mut().filter(|d| d.registry == Some(registry)) {
        // Not a root any more: the registry object inherits from the
        // window's `Object.prototype`, which would keep the whole realm.
        d.registry = None;
        d.ctor = Value::Undefined;
        d.proto = Value::Undefined;
        d.callbacks = Default::default();
        d.form_callbacks = Default::default();
        d.observed.clear();
    }
}

/// Reports the JS values and nodes held by the custom element state.
pub fn trace_roots(env: &Env, marker: &mut GcMarker<'_>) {
    let Ok(st) = env.custom.try_borrow() else {
        return;
    };
    for d in &st.defs {
        if let Some(r) = d.registry {
            marker.mark_object(r);
        }
        marker.mark(&d.ctor);
        marker.mark(&d.proto);
        for c in d.callbacks.iter().chain(&d.form_callbacks) {
            marker.mark(c);
        }
        for n in d.construction_stack.iter().flatten() {
            marker.external(n.to_bits());
        }
    }
    for (g, r) in &st.registries {
        marker.mark_object(*g);
        marker.mark_object(*r);
    }
    for (r, _, p, f) in &st.when_defined {
        marker.mark_object(*r);
        marker.mark(p);
        marker.mark(f);
    }
    for (n, q) in &st.reactions {
        marker.external(n.to_bits());
        for r in q {
            if let Reaction::Callback(f, args) = r {
                marker.mark(f);
                for a in args {
                    marker.mark(a);
                }
            }
        }
    }
    for n in st.stack.iter().flatten().chain(&st.backup) {
        marker.external(n.to_bits());
    }
    for n in &st.signal_slots {
        marker.external(n.to_bits());
    }
}

/// Payload of `CustomElementRegistry` objects.
#[derive(Debug)]
struct RegistryData;

impl HostPayload for RegistryData {}

/// Payload of `ElementInternals` objects.
#[derive(Debug)]
struct InternalsData {
    target: NodeId,
}

impl HostPayload for InternalsData {
    fn externals(&self, report: &mut dyn FnMut(u64)) {
        report(self.target.to_bits());
    }
}

fn has_definitions(vm: &Vm) -> bool {
    !env(vm).custom.borrow().defs.is_empty()
}

// ----------------------------------------------------------------------
// Registries and lookup
// ----------------------------------------------------------------------

fn new_registry_object(vm: &mut Vm, proto: ObjRef) -> ObjRef {
    let mut hd = HostData::new(&CUSTOM_ELEMENT_REGISTRY_CLASS);
    hd.payload = Some(Box::new(RegistryData));
    vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd)))
}

/// The custom element registry of `doc` (`customElementRegistry`): the
/// registry of its window, `None` for documents without one (DOMParser,
/// `createHTMLDocument()`). Scoped registries are not supported.
pub fn document_registry(vm: &mut Vm, doc: NodeId) -> Option<ObjRef> {
    let env = env(vm);
    let w = crate::frames::window_for_document(&env, doc)?;
    Some(registry_for_global(vm, w.global))
}

/// The `CustomElementRegistry` of the window whose global is `global`.
pub fn registry_for_global(vm: &mut Vm, global: ObjRef) -> ObjRef {
    let env = env(vm);
    // The window holds its registry, so a discarded window (no longer in
    // `registries`) keeps answering with the same object without the page
    // holding on to either.
    let window = crate::frames::window_for_global(&env, global);
    let r = match vm
        .host_data(global)
        .and_then(|h| h.slots.get(REGISTRY_SLOT).cloned())
    {
        Some(Value::Object(r)) => r,
        _ => {
            let saved = vm.realm;
            if let Some(w) = &window {
                vm.realm = w.realm;
            }
            let proto = rt::interface_proto(vm, &CUSTOM_ELEMENT_REGISTRY_SPEC);
            let r = new_registry_object(vm, proto);
            vm.realm = saved;
            if let Some(h) = vm.host_data_mut(global) {
                while h.slots.len() <= REGISTRY_SLOT {
                    h.slots.push(Value::Undefined);
                }
                h.slots[REGISTRY_SLOT] = Value::Object(r);
            }
            r
        }
    };
    if window.is_some() {
        let mut st = env.custom.borrow_mut();
        if !st.registries.iter().any(|(g, _)| *g == global) {
            st.registries.push((global, r));
        }
    }
    r
}

/// Host slot of a `Window` that holds its `CustomElementRegistry`.
pub(crate) const REGISTRY_SLOT: usize = 5;

/// Whether `registry` belongs to a window of the page (not to a discarded
/// one).
fn registry_in_use(env: &Env, registry: ObjRef) -> bool {
    env.custom
        .borrow()
        .registries
        .iter()
        .any(|(_, r)| *r == registry)
}

/// The registry used for elements of `doc` (its window's), if any.
fn registry_for_document(vm: &Vm, doc: NodeId) -> Option<ObjRef> {
    let env = env(vm);
    let w = crate::frames::window_for_document(&env, doc)?;
    let st = env.custom.borrow();
    st.registries
        .iter()
        .find(|(g, _)| *g == w.global)
        .map(|(_, r)| *r)
}

/// "Look up a custom element definition".
///
/// <https://html.spec.whatwg.org/multipage/custom-elements.html#look-up-a-custom-element-definition>
pub fn lookup_definition(
    vm: &Vm,
    doc: NodeId,
    ns: Option<&Namespace>,
    local: &str,
    is: Option<&str>,
) -> Option<u32> {
    if ns != Some(&Namespace::Html) {
        return None;
    }
    let env = env(vm);
    if env.custom.borrow().defs.is_empty() {
        return None;
    }
    let registry = registry_for_document(vm, doc)?;
    let st = env.custom.borrow();
    st.defs
        .iter()
        .position(|d| {
            d.registry == Some(registry)
                && d.local_name == local
                && (d.name == local || is.is_some_and(|i| i == d.name))
        })
        .map(|i| i as u32)
}

fn def_value(vm: &Vm, def: u32, f: impl FnOnce(&Definition) -> Value) -> Value {
    env(vm)
        .custom
        .borrow()
        .defs
        .get(def as usize)
        .map(f)
        .unwrap_or_default()
}

fn element_definition(vm: &Vm, el: NodeId) -> Option<u32> {
    with_dom(vm, |d| {
        d.contains(el)
            .then(|| d.custom_element_info(el).and_then(|i| i.definition))
            .flatten()
    })
}

fn state_of(vm: &Vm, el: NodeId) -> CustomElementState {
    with_dom(vm, |d| {
        if d.contains(el) {
            d.custom_element_state(el)
        } else {
            CustomElementState::Uncustomized
        }
    })
}

// ----------------------------------------------------------------------
// Reactions
// ----------------------------------------------------------------------

/// Whether `a` and `b` are the same object.
fn same_object(a: &Value, b: &Value) -> bool {
    matches!((a, b), (Value::Object(x), Value::Object(y)) if x == y)
}

fn enqueue_element(vm: &mut Vm, el: NodeId) {
    let schedule = {
        let e = env(vm);
        let mut st = e.custom.borrow_mut();
        if let Some(q) = st.stack.last_mut() {
            q.push(el);
            false
        } else {
            st.backup.push(el);
            !std::mem::replace(&mut st.backup_queued, true)
        }
    };
    if schedule {
        let f = vm.new_native_with_slots(
            "processBackupElementQueue",
            0,
            |vm, _c| {
                env(vm).custom.borrow_mut().backup_queued = false;
                process_backup_queue(vm);
                Ok(Value::Undefined)
            },
            false,
            Vec::new(),
        );
        vm.enqueue_job(Job::Callback {
            f: Value::Object(f),
            args: Vec::new(),
        });
    }
}

/// Runs the reactions of the backup element queue.
pub fn process_backup_queue(vm: &mut Vm) {
    let queue = std::mem::take(&mut env(vm).custom.borrow_mut().backup);
    invoke_reactions(vm, queue);
}

fn enqueue_reaction(vm: &mut Vm, el: NodeId, r: Reaction) {
    env(vm)
        .custom
        .borrow_mut()
        .reactions
        .entry(el)
        .or_default()
        .push_back(r);
    enqueue_element(vm, el);
}

/// "Enqueue a custom element callback reaction".
fn enqueue_callback(vm: &mut Vm, el: NodeId, index: usize, args: Vec<Value>) {
    let Some(def) = element_definition(vm, el) else {
        return;
    };
    let f = def_value(vm, def, |d| d.callbacks[index].clone());
    if f.is_undefined() {
        return;
    }
    if index == ATTRIBUTE_CHANGED {
        let name = match args.first() {
            Some(Value::String(s)) => s.to_rust_string(),
            _ => return,
        };
        let observed = env(vm).custom.borrow().defs[def as usize]
            .observed
            .contains(&name);
        if !observed {
            return;
        }
    }
    enqueue_reaction(vm, el, Reaction::Callback(f, args));
}

fn invoke_reactions(vm: &mut Vm, queue: Vec<NodeId>) {
    for el in queue {
        loop {
            let r = {
                let env = env(vm);
                let mut st = env.custom.borrow_mut();
                let Some(q) = st.reactions.get_mut(&el) else {
                    break;
                };
                let r = q.pop_front();
                if q.is_empty() {
                    st.reactions.remove(&el);
                }
                r
            };
            let Some(r) = r else { break };
            let alive = with_dom(vm, |d| d.contains(el));
            if !alive {
                continue;
            }
            let result = match r {
                Reaction::Upgrade(def) => upgrade(vm, el, def),
                Reaction::Callback(f, args) => {
                    let this = Value::Object(rt::wrap_node(vm, el));
                    vm.root(&f);
                    vm.call(&f, this, &args).map(drop)
                }
            };
            if let Err(t) = result {
                if matches!(t, Throw::Halt(_)) {
                    return;
                }
                let _ = crate::dom::events::report_exception(vm, t);
            }
        }
    }
}

/// Runs `f` as a `[CEReactions]` member: custom element reactions queued
/// meanwhile run before it returns.
pub fn ce_reactions<R>(vm: &mut Vm, f: impl FnOnce(&mut Vm) -> JsResult<R>) -> JsResult<R> {
    let env = env(vm);
    env.custom.borrow_mut().stack.push(Vec::new());
    let r = f(vm);
    let queue = env.custom.borrow_mut().stack.pop().unwrap_or_default();
    if !queue.is_empty() {
        invoke_reactions(vm, queue);
    }
    r
}

// ----------------------------------------------------------------------
// Upgrades and element creation
// ----------------------------------------------------------------------

/// "Upgrade an element".
///
/// <https://html.spec.whatwg.org/multipage/custom-elements.html#concept-upgrade-an-element>
fn upgrade(vm: &mut Vm, el: NodeId, def: u32) -> JsResult<()> {
    let state = state_of(vm, el);
    if !matches!(
        state,
        CustomElementState::Undefined | CustomElementState::Uncustomized
    ) {
        return Ok(());
    }
    with_dom_mut(vm, |d| {
        let info = d.custom_element_info_mut(el);
        info.definition = Some(def);
        info.state = CustomElementState::Failed;
    });
    make_form_associated(vm, el, def);
    let attrs: Vec<(String, String, Option<String>)> = with_dom(vm, |d| {
        d.element(el)
            .map(|e| {
                e.attributes
                    .iter()
                    .map(|a| {
                        (
                            a.local_name.to_string(),
                            a.value.clone(),
                            a.namespace.as_ref().map(|n| n.url().to_owned()),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    });
    for (name, value, ns) in attrs {
        let ns = ns.map_or(Value::Null, |n| Value::str(&n));
        enqueue_callback(
            vm,
            el,
            ATTRIBUTE_CHANGED,
            vec![Value::str(&name), Value::Null, Value::str(&value), ns],
        );
    }
    if with_dom(vm, |d| d.is_connected(el)) {
        enqueue_callback(vm, el, CONNECTED, Vec::new());
    }
    let (ctor, disable_shadow) = {
        let env = env(vm);
        let mut st = env.custom.borrow_mut();
        let d = &mut st.defs[def as usize];
        d.construction_stack.push(Some(el));
        (d.ctor.clone(), d.disable_shadow)
    };
    let result = (|| -> JsResult<()> {
        if disable_shadow && with_dom(vm, |d| d.shadow_root(el).is_some()) {
            return Err(rt::dom_exception(
                vm,
                "NotSupportedError",
                "The element has a shadow root but its definition disables shadow.",
            ));
        }
        with_dom_mut(vm, |d| {
            d.set_custom_element_state(el, CustomElementState::Precustomized)
        });
        let r = vm.construct(&ctor, &[], None)?;
        if rt::wrap::node_of_value(vm, &r) != Some(el) {
            return Err(vm.type_error(
                "The custom element constructor did not produce the element being upgraded.",
            ));
        }
        Ok(())
    })();
    {
        let env = env(vm);
        let mut st = env.custom.borrow_mut();
        st.defs[def as usize].construction_stack.pop();
        if result.is_err() {
            st.reactions.remove(&el);
        }
    }
    if let Err(e) = result {
        with_dom_mut(vm, |d| {
            let info = d.custom_element_info_mut(el);
            info.definition = None;
            info.state = CustomElementState::Failed;
            info.form = None;
        });
        return Err(e);
    }
    with_dom_mut(vm, |d| {
        d.set_custom_element_state(el, CustomElementState::Custom)
    });
    sync_forms(vm, &[el]);
    Ok(())
}

/// "Try to upgrade an element".
pub fn try_upgrade(vm: &mut Vm, el: NodeId) {
    let key = with_dom(vm, |d| {
        let e = d.element(el)?;
        Some((
            d.node_document(el),
            e.namespace.clone(),
            e.local_name.to_string(),
            d.is_value(el).map(str::to_owned),
        ))
    });
    let Some((doc, ns, local, is)) = key else {
        return;
    };
    if let Some(def) = lookup_definition(vm, doc, ns.as_ref(), &local, is.as_deref()) {
        enqueue_reaction(vm, el, Reaction::Upgrade(def));
    }
}

/// "Create an element" with custom element support.
///
/// <https://dom.spec.whatwg.org/#concept-create-element>
pub fn create_element(
    vm: &mut Vm,
    doc: NodeId,
    ns: Option<Namespace>,
    prefix: Option<String>,
    local: &str,
    is: Option<String>,
    sync: bool,
) -> JsResult<NodeId> {
    let def = lookup_definition(vm, doc, ns.as_ref(), local, is.as_deref());
    let plain = |vm: &mut Vm, is: Option<String>| {
        with_dom_mut(vm, |d| {
            let el = d.create_element(doc, ns.clone(), prefix.as_deref(), local, Vec::new());
            if let Some(is) = is
                && ns == Some(Namespace::Html)
            {
                let info = d.custom_element_info_mut(el);
                info.is_value = Some(is.into());
                info.state = CustomElementState::Undefined;
            }
            el
        })
    };
    let Some(def) = def else {
        return Ok(plain(vm, is));
    };
    let (name, def_local) = {
        let env = env(vm);
        let st = env.custom.borrow();
        let d = &st.defs[def as usize];
        (d.name.clone(), d.local_name.clone())
    };
    if name != def_local {
        // Customized built-in element.
        let el = plain(vm, Some(name));
        if sync {
            if let Err(t) = upgrade(vm, el, def) {
                crate::dom::events::report_exception(vm, t)?;
            }
        } else {
            enqueue_reaction(vm, el, Reaction::Upgrade(def));
        }
        return Ok(el);
    }
    if !sync {
        let el = plain(vm, None);
        enqueue_reaction(vm, el, Reaction::Upgrade(def));
        return Ok(el);
    }
    let ctor = def_value(vm, def, |d| d.ctor.clone());
    let result = (|| -> JsResult<NodeId> {
        let r = vm.construct(&ctor, &[], None)?;
        let Some(el) = rt::wrap::node_of_value(vm, &r).filter(|&n| {
            vm.host_data(r.as_object().unwrap_or(ObjRef::from_bits(0)))
                .is_some_and(|h| h.class.is_a(&crate::generated::HTML_ELEMENT_CLASS))
                && with_dom(vm, |d| d.element(n).is_some())
        }) else {
            return Err(
                vm.type_error("The custom element constructor did not return an HTMLElement.")
            );
        };
        let ok = with_dom(vm, |d| {
            let e = d.element(el)?;
            Some(
                e.attributes.is_empty()
                    && !d.has_children(el)
                    && d.parent(el).is_none()
                    && d.node_document(el) == doc
                    && &*e.local_name == local,
            )
        });
        if ok != Some(true) {
            return Err(rt::dom_exception(
                vm,
                "NotSupportedError",
                "The custom element constructor produced an invalid element.",
            ));
        }
        Ok(el)
    })();
    match result {
        Ok(el) => Ok(el),
        Err(Throw::Halt(h)) => Err(Throw::Halt(h)),
        Err(t) => {
            crate::dom::events::report_exception(vm, t)?;
            let el = plain(vm, None);
            with_dom_mut(vm, |d| {
                d.set_custom_element_state(el, CustomElementState::Failed)
            });
            Ok(el)
        }
    }
}

/// `[HTMLConstructor]`: the HTML element constructor steps for the
/// interface `spec`.
///
/// <https://html.spec.whatwg.org/multipage/dom.html#html-element-constructors>
pub fn html_constructor(
    vm: &mut Vm,
    c: &CallCtx<'_>,
    spec: &'static InterfaceSpec,
) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error(&format!(
            "Failed to construct '{}': Please use the 'new' operator.",
            spec.name
        )));
    };
    if nt == c.callee {
        return Err(vm.type_error("Illegal constructor"));
    }
    let env = env(vm);
    let Some(window) = crate::frames::current_window(vm) else {
        return Err(vm.type_error("Illegal constructor"));
    };
    let registry = registry_for_global(vm, window.global);
    let def = env
        .custom
        .borrow()
        .defs
        .iter()
        .position(|d| d.registry == Some(registry) && same_object(&d.ctor, &Value::Object(nt)))
        .map(|i| i as u32);
    let Some(def) = def else {
        return Err(
            vm.type_error("Illegal constructor: the constructor is not a defined custom element.")
        );
    };
    let (name, local, stack_empty) = {
        let st = env.custom.borrow();
        let d = &st.defs[def as usize];
        (
            d.name.clone(),
            d.local_name.clone(),
            d.construction_stack.is_empty(),
        )
    };
    let mut is_value = None;
    if name == local {
        if !std::ptr::eq(spec, &crate::generated::HTML_ELEMENT_SPEC) {
            return Err(vm.type_error(
                "Illegal constructor: autonomous custom elements must extend HTMLElement.",
            ));
        }
    } else {
        if !std::ptr::eq(crate::dom::html::interface_for_local_name(&local), spec) {
            return Err(
                vm.type_error("Illegal constructor: wrong interface for the extended element.")
            );
        }
        is_value = Some(name);
    }
    let proto = vm.get_prop(nt, "prototype")?;
    let proto = match proto {
        Value::Object(p) => p,
        _ => {
            let realm = vm.get_function_realm(nt)?;
            let saved = vm.realm;
            vm.realm = realm;
            let p = rt::interface_proto(vm, spec);
            vm.realm = saved;
            p
        }
    };
    if stack_empty {
        let doc = window
            .document
            .get()
            .ok_or_else(|| vm.type_error("No document"))?;
        let el = with_dom_mut(vm, |d| {
            let el = d.create_element(doc, Some(Namespace::Html), None, &local, Vec::new());
            let info = d.custom_element_info_mut(el);
            info.state = CustomElementState::Custom;
            info.definition = Some(def);
            info.is_value = is_value.map(Into::into);
            el
        });
        make_form_associated(vm, el, def);
        let w = rt::wrap::wrap_node_with_proto(vm, el, proto);
        return Ok(Value::Object(w));
    }
    let top = env.custom.borrow().defs[def as usize]
        .construction_stack
        .last()
        .copied()
        .flatten();
    let Some(el) = top else {
        return Err(rt::dom_exception(
            vm,
            "InvalidStateError",
            "The custom element was already constructed.",
        ));
    };
    let w = rt::wrap_node(vm, el);
    vm.set_proto_raw(w, Some(proto));
    if let Some(last) = env.custom.borrow_mut().defs[def as usize]
        .construction_stack
        .last_mut()
    {
        *last = None;
    }
    Ok(Value::Object(w))
}

// ----------------------------------------------------------------------
// Tree hooks
// ----------------------------------------------------------------------

/// Insertion steps for custom elements: `connectedCallback` for connected
/// custom elements among the shadow-including inclusive descendants of
/// `nodes`, upgrades for undefined ones.
pub fn after_insert(vm: &mut Vm, nodes: &[NodeId]) {
    if !has_definitions(vm) {
        return;
    }
    for &n in nodes {
        let els: Vec<(NodeId, CustomElementState)> = with_dom(vm, |d| {
            if !d.contains(n) || !d.is_connected(n) {
                return Vec::new();
            }
            d.shadow_including_descendants(n)
                .into_iter()
                .filter(|&x| d.element(x).is_some())
                .map(|x| (x, d.custom_element_state(x)))
                .collect()
        });
        for (el, state) in els {
            match state {
                CustomElementState::Custom => enqueue_callback(vm, el, CONNECTED, Vec::new()),
                CustomElementState::Undefined => try_upgrade(vm, el),
                _ => {}
            }
        }
    }
}

/// Removal steps: `disconnectedCallback` for custom elements in the
/// removed subtree (which was connected).
pub fn after_remove(vm: &mut Vm, node: NodeId) {
    // The pointer lock target left the document: the lock ends (Pointer
    // Lock 2.0 §5.1; the hook queues the unlock).
    let lock_lost = with_dom(vm, |d| {
        d.pointer_lock_target()
            .is_some_and(|t| !d.contains(t) || !d.is_connected(t))
    });
    if lock_lost {
        let _ = crate::view::call_hook(vm, "pointerLockRemoved", &[]);
    }
    if !has_definitions(vm) {
        return;
    }
    let els: Vec<NodeId> = with_dom(vm, |d| {
        if !d.contains(node) {
            return Vec::new();
        }
        d.shadow_including_descendants(node)
            .into_iter()
            .filter(|&x| d.custom_element_state(x) == CustomElementState::Custom)
            .collect()
    });
    for el in els {
        enqueue_callback(vm, el, DISCONNECTED, Vec::new());
    }
}

/// Adoption steps: `adoptedCallback(oldDocument, newDocument)`.
pub fn adopted(vm: &mut Vm, node: NodeId, old_doc: NodeId, new_doc: NodeId) {
    if !has_definitions(vm) || old_doc == new_doc {
        return;
    }
    let els: Vec<NodeId> = with_dom(vm, |d| {
        d.shadow_including_descendants(node)
            .into_iter()
            .filter(|&x| d.custom_element_state(x) == CustomElementState::Custom)
            .collect()
    });
    if els.is_empty() {
        return;
    }
    let old = Value::Object(rt::wrap_node(vm, old_doc));
    let new = Value::Object(rt::wrap_node(vm, new_doc));
    for el in els {
        enqueue_callback(vm, el, ADOPTED, vec![old.clone(), new.clone()]);
    }
}

/// Attribute change steps: `attributeChangedCallback`.
pub fn attribute_changed(
    vm: &mut Vm,
    el: NodeId,
    local: &str,
    ns: Option<&Namespace>,
    old: Option<&str>,
) {
    if state_of(vm, el) != CustomElementState::Custom {
        return;
    }
    let new = with_dom(vm, |d| {
        d.element(el)
            .and_then(|e| e.attribute_ns(ns, local))
            .map(str::to_owned)
    });
    let s = |v: Option<&str>| v.map_or(Value::Null, Value::str);
    let ns = ns.map_or(Value::Null, |n| Value::str(n.url()));
    enqueue_callback(
        vm,
        el,
        ATTRIBUTE_CHANGED,
        vec![Value::str(local), s(old), s(new.as_deref()), ns],
    );
}

/// Clone steps: copies made by `cloneNode()`/`importNode()` are created
/// with their `is` value and upgraded when a definition exists.
pub fn after_clone(vm: &mut Vm, copy: NodeId) {
    if !has_definitions(vm) {
        return;
    }
    let candidates: Vec<NodeId> = with_dom(vm, |d| {
        d.shadow_including_descendants(copy)
            .into_iter()
            .filter(|&x| d.custom_element_state(x) == CustomElementState::Undefined)
            .collect()
    });
    for el in candidates {
        try_upgrade(vm, el);
    }
}

/// Upgrades connected elements created by the HTML parser since the last
/// call (parser-created custom elements are upgraded right after they are
/// inserted rather than constructed synchronously).
pub fn upgrade_parsed(vm: &mut Vm, root: NodeId) {
    if !has_definitions(vm) {
        return;
    }
    let candidates: Vec<NodeId> = with_dom(vm, |d| {
        if !d.contains(root) {
            return Vec::new();
        }
        d.shadow_including_descendants(root)
            .into_iter()
            .filter(|&x| d.custom_element_state(x) == CustomElementState::Undefined)
            .collect()
    });
    // (The form an element names may have been parsed after it.)
    let forms = !env(vm).custom.borrow().form_elements.is_empty();
    if candidates.is_empty() && !forms {
        return;
    }
    let _ = ce_reactions(vm, |vm| {
        for el in candidates {
            try_upgrade(vm, el);
        }
        let env = env(vm);
        let named: Vec<NodeId> = {
            let (st, d) = (env.custom.borrow(), env.dom.borrow());
            let all = st.form_elements.iter().copied();
            all.filter(|&e| d.contains(e) && d.has_attribute(e, "form"))
                .collect()
        };
        sync_forms(vm, &named);
        Ok(())
    });
}

/// Whether the definition of `el` disables shadow roots.
pub fn shadow_disabled(vm: &Vm, el: NodeId) -> bool {
    let key = with_dom(vm, |d| {
        let e = d.element(el)?;
        Some((
            d.node_document(el),
            e.namespace.clone(),
            e.local_name.to_string(),
            d.is_value(el).map(str::to_owned),
        ))
    });
    let Some((doc, ns, local, is)) = key else {
        return false;
    };
    lookup_definition(vm, doc, ns.as_ref(), &local, is.as_deref())
        .is_some_and(|d| env(vm).custom.borrow().defs[d as usize].disable_shadow)
}

// ----------------------------------------------------------------------
// CustomElementRegistry
// ----------------------------------------------------------------------

fn get_callback(vm: &mut Vm, proto: ObjRef, name: &'static str) -> JsResult<Value> {
    let v = vm.get_prop(proto, name)?;
    if v.is_undefined() {
        return Ok(v);
    }
    if !vm.is_callable(&v) {
        return Err(vm.type_error(&format!("'{name}' is not a function.")));
    }
    Ok(v)
}

fn string_list(vm: &mut Vm, v: &Value) -> JsResult<Vec<String>> {
    if v.is_undefined() {
        return Ok(Vec::new());
    }
    if !v.is_object() {
        return Err(vm.type_error("The value is not iterable."));
    }
    let items = vm.iterate_to_list(v)?;
    let mut out = Vec::new();
    for i in items {
        out.push(rt::conv::dom_string(vm, &i, false)?);
    }
    Ok(out)
}

impl CustomElementRegistryMethods for Imp {
    fn constructor(vm: &mut Vm, proto: ObjRef) -> JsResult<ObjRef> {
        Ok(new_registry_object(vm, proto))
    }

    fn define(
        vm: &mut Vm,
        this: ObjRef,
        name: String,
        constructor: Value,
        options: dicts::ElementDefinitionOptions,
    ) -> JsResult<()> {
        if !vm.is_constructor(&constructor) {
            return Err(vm.type_error(
                "Failed to execute 'define' on 'CustomElementRegistry': parameter 2 is not a constructor.",
            ));
        }
        if !is_valid_custom_element_name(&name) {
            return Err(rt::dom_exception(
                vm,
                "SyntaxError",
                &format!("'{name}' is not a valid custom element name"),
            ));
        }
        let env = env(vm);
        // A discarded window's registry (its document has no browsing
        // context, so nothing could be upgraded) records nothing: the
        // page's definitions are roots.
        if !registry_in_use(&env, this) {
            return Ok(());
        }
        {
            let st = env.custom.borrow();
            if st
                .defs
                .iter()
                .any(|d| d.registry == Some(this) && d.name == name)
            {
                drop(st);
                return Err(rt::dom_exception(
                    vm,
                    "NotSupportedError",
                    &format!("the name \"{name}\" has already been used with this registry"),
                ));
            }
            if st
                .defs
                .iter()
                .any(|d| d.registry == Some(this) && same_object(&d.ctor, &constructor))
            {
                drop(st);
                return Err(rt::dom_exception(
                    vm,
                    "NotSupportedError",
                    "this constructor has already been used with this registry",
                ));
            }
        }
        let mut local = name.clone();
        if let Some(ext) = &options.extends {
            if is_valid_custom_element_name(ext) {
                return Err(rt::dom_exception(
                    vm,
                    "NotSupportedError",
                    "'extends' must name a built-in element",
                ));
            }
            if std::ptr::eq(
                crate::dom::html::interface_for_local_name(ext),
                &crate::generated::HTML_UNKNOWN_ELEMENT_SPEC,
            ) {
                return Err(rt::dom_exception(
                    vm,
                    "NotSupportedError",
                    &format!("'{ext}' is not a known HTML element"),
                ));
            }
            local = ext.clone();
        }
        if env.custom.borrow().defining.contains(&this) {
            return Err(rt::dom_exception(
                vm,
                "NotSupportedError",
                "A custom element definition is already running",
            ));
        }
        env.custom.borrow_mut().defining.push(this);
        let Value::Object(ctor_obj) = constructor else {
            unreachable!("checked by is_constructor")
        };
        let gathered = (|| -> JsResult<_> {
            let proto = vm.get_prop(ctor_obj, "prototype")?;
            let Value::Object(proto_obj) = proto else {
                return Err(vm.type_error("The constructor's prototype is not an object."));
            };
            vm.root(&proto);
            let mut callbacks: [Value; 5] = Default::default();
            for (i, n) in CALLBACKS.iter().enumerate() {
                callbacks[i] = get_callback(vm, proto_obj, n)?;
                vm.root(&callbacks[i]);
            }
            let mut observed = Vec::new();
            if !callbacks[ATTRIBUTE_CHANGED].is_undefined() {
                let v = vm.get_prop(ctor_obj, "observedAttributes")?;
                observed = string_list(vm, &v)?;
            }
            let v = vm.get_prop(ctor_obj, "disabledFeatures")?;
            let disabled = string_list(vm, &v)?;
            let form_associated = vm.get_prop(ctor_obj, "formAssociated")?.to_boolean();
            let mut form_callbacks: [Value; 4] = Default::default();
            if form_associated {
                for (i, n) in FORM_CALLBACKS.iter().enumerate() {
                    form_callbacks[i] = get_callback(vm, proto_obj, n)?;
                    vm.root(&form_callbacks[i]);
                }
            }
            Ok((
                proto,
                callbacks,
                observed,
                disabled,
                form_associated,
                form_callbacks,
            ))
        })();
        env.custom.borrow_mut().defining.retain(|r| *r != this);
        let (proto, callbacks, observed, disabled, form_associated, form_callbacks) = gathered?;
        let def = {
            let mut st = env.custom.borrow_mut();
            st.defs.push(Definition {
                registry: Some(this),
                name: name.clone(),
                local_name: local.clone(),
                ctor: constructor.clone(),
                proto,
                observed,
                callbacks,
                form_callbacks,
                form_associated,
                disable_internals: disabled.iter().any(|f| f == "internals"),
                disable_shadow: disabled.iter().any(|f| f == "shadow"),
                construction_stack: Vec::new(),
            });
            (st.defs.len() - 1) as u32
        };
        // Upgrade candidates in the window's document.
        let global = env
            .custom
            .borrow()
            .registries
            .iter()
            .find(|(_, r)| *r == this)
            .map(|(g, _)| *g);
        let doc = global
            .and_then(|g| crate::frames::window_for_global(&env, g))
            .and_then(|w| w.document.get());
        if let Some(doc) = doc {
            let candidates: Vec<NodeId> = with_dom(vm, |d| {
                d.shadow_including_descendants(doc)
                    .into_iter()
                    .filter(|&x| {
                        d.element(x).is_some_and(|e| {
                            e.namespace == Some(Namespace::Html)
                                && *e.local_name == *local
                                && (local == name || d.is_value(x) == Some(name.as_str()))
                        })
                    })
                    .collect()
            });
            for el in candidates {
                enqueue_reaction(vm, el, Reaction::Upgrade(def));
            }
        }
        let pending: Vec<(Value, Value)> = {
            let mut st = env.custom.borrow_mut();
            let mut out = Vec::new();
            st.when_defined.retain(|(r, n, p, f)| {
                if *r == this && *n == name {
                    out.push((p.clone(), f.clone()));
                    false
                } else {
                    true
                }
            });
            out
        };
        for (_, resolve) in pending {
            vm.call(
                &resolve,
                Value::Undefined,
                std::slice::from_ref(&constructor),
            )?;
        }
        Ok(())
    }

    fn get(
        vm: &mut Vm,
        this: ObjRef,
        name: String,
    ) -> JsResult<unions::CustomElementConstructorOrUndefined> {
        let c = env(vm)
            .custom
            .borrow()
            .defs
            .iter()
            .find(|d| d.registry == Some(this) && d.name == name)
            .map(|d| d.ctor.clone());
        Ok(match c {
            Some(c) => unions::CustomElementConstructorOrUndefined::CustomElementConstructor(c),
            None => unions::CustomElementConstructorOrUndefined::Undefined(()),
        })
    }

    fn get_name(vm: &mut Vm, this: ObjRef, constructor: Value) -> JsResult<Option<String>> {
        Ok(env(vm)
            .custom
            .borrow()
            .defs
            .iter()
            .find(|d| d.registry == Some(this) && same_object(&d.ctor, &constructor))
            .map(|d| d.name.clone()))
    }

    fn when_defined(vm: &mut Vm, this: ObjRef, name: String) -> JsResult<Value> {
        if !is_valid_custom_element_name(&name) {
            let (p, _, reject) = vm.new_intrinsic_capability();
            let e = rt::make_dom_exception(
                vm,
                "SyntaxError",
                &format!("'{name}' is not a valid custom element name"),
            );
            vm.call(&reject, Value::Undefined, &[e])?;
            return Ok(p);
        }
        let env = env(vm);
        let existing = {
            let st = env.custom.borrow();
            if let Some(d) = st
                .defs
                .iter()
                .find(|d| d.registry == Some(this) && d.name == name)
            {
                Err(d.ctor.clone())
            } else {
                Ok(st
                    .when_defined
                    .iter()
                    .find(|(r, n, _, _)| *r == this && *n == name)
                    .map(|(_, _, p, _)| p.clone()))
            }
        };
        match existing {
            Err(ctor) => {
                let (p, resolve, _) = vm.new_intrinsic_capability();
                vm.call(&resolve, Value::Undefined, &[ctor])?;
                Ok(p)
            }
            Ok(Some(p)) => Ok(p),
            // Never defined in a discarded window (see `define`).
            Ok(None) if !registry_in_use(&env, this) => Ok(vm.new_intrinsic_capability().0),
            Ok(None) => {
                let (p, resolve, _) = vm.new_intrinsic_capability();
                env.custom
                    .borrow_mut()
                    .when_defined
                    .push((this, name, p.clone(), resolve));
                Ok(p)
            }
        }
    }

    fn upgrade(vm: &mut Vm, _this: ObjRef, root: NodeId) -> JsResult<()> {
        let candidates: Vec<NodeId> = with_dom(vm, |d| {
            d.shadow_including_descendants(root)
                .into_iter()
                .filter(|&x| d.element(x).is_some())
                .collect()
        });
        for el in candidates {
            try_upgrade(vm, el);
        }
        Ok(())
    }

    fn initialize(_vm: &mut Vm, _this: ObjRef, _root: NodeId) -> JsResult<()> {
        Ok(())
    }
}

// ----------------------------------------------------------------------
// ElementInternals
// ----------------------------------------------------------------------

/// `HTMLElement.attachInternals()`.
pub fn attach_internals(vm: &mut Vm, el: NodeId) -> JsResult<ObjRef> {
    let (is_value, local, state, def) = with_dom(vm, |d| {
        (
            d.is_value(el).is_some(),
            d.element(el)
                .map(|e| e.local_name.to_string())
                .unwrap_or_default(),
            d.custom_element_state(el),
            d.custom_element_info(el).and_then(|i| i.definition),
        )
    });
    let not_supported =
        |vm: &mut Vm, msg: &str| Err(rt::dom_exception(vm, "NotSupportedError", msg));
    if is_value {
        return not_supported(
            vm,
            "Unable to attach ElementInternals to a customized built-in element.",
        );
    }
    let Some(def) = def.filter(|_| {
        matches!(
            state,
            CustomElementState::Precustomized | CustomElementState::Custom
        )
    }) else {
        return not_supported(
            vm,
            "Unable to attach ElementInternals to non-custom elements.",
        );
    };
    let env = env(vm);
    {
        let st = env.custom.borrow();
        let d = &st.defs[def as usize];
        if d.name != local {
            drop(st);
            return not_supported(vm, "Unable to attach ElementInternals to this element.");
        }
        if d.disable_internals {
            drop(st);
            return not_supported(vm, "ElementInternals is disabled by disabledFeatures.");
        }
        if st.internals.contains(&el) {
            drop(st);
            return not_supported(
                vm,
                "ElementInternals for the specified element was already attached.",
            );
        }
    }
    let proto = rt::interface_proto(vm, &ELEMENT_INTERNALS_SPEC);
    let mut hd = HostData::new(&ELEMENT_INTERNALS_CLASS);
    hd.payload = Some(Box::new(InternalsData { target: el }));
    let o = vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd)));
    {
        let mut st = env.custom.borrow_mut();
        st.internals.insert(el);
        if st.internals.len() >= 256 && st.internals.len().is_power_of_two() {
            let dom = env.dom.borrow();
            st.internals.retain(|n| dom.contains(*n));
        }
    }
    Ok(o)
}

fn internals_target(vm: &mut Vm, this: ObjRef) -> JsResult<NodeId> {
    match vm
        .host_data(this)
        .and_then(|h| h.payload::<InternalsData>())
        .map(|d| d.target)
    {
        Some(t) => Ok(t),
        None => Err(vm.type_error("Illegal invocation")),
    }
}

impl ElementInternalsMethods for Imp {
    fn shadow_root(vm: &mut Vm, this: ObjRef) -> JsResult<Option<NodeId>> {
        let el = internals_target(vm, this)?;
        Ok(with_dom(vm, |d| {
            let root = d.shadow_root(el)?;
            d.shadow_root_data(root)
                .is_some_and(|s| s.available_to_element_internals)
                .then_some(root)
        }))
    }
    fn form(vm: &mut Vm, this: ObjRef) -> JsResult<Option<NodeId>> {
        let el = form_target(vm, this)?;
        Ok(with_dom(vm, |d| rustomium_forms::owner::form_owner(d, el)))
    }
    fn will_validate(vm: &mut Vm, this: ObjRef) -> JsResult<bool> {
        let el = form_target(vm, this)?;
        Ok(with_dom(vm, |d| {
            rustomium_forms::owner::will_validate(d, el)
        }))
    }
    fn validation_message(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        let el = form_target(vm, this)?;
        Ok(with_dom(vm, |d| {
            rustomium_forms::validity::validation_message(d, el)
        }))
    }
    fn states(vm: &mut Vm, this: ObjRef) -> JsResult<ObjRef> {
        // The set lives in the prelude (setlike); it reports its contents
        // to the DOM for `:state()` (`N.setCustomStates`).
        let el = internals_target(vm, this)?;
        let element = crate::wrap(vm, el);
        match crate::view::call_hook(vm, "customStateSet", &[Value::Object(this), element])? {
            Some(Value::Object(o)) => Ok(o),
            _ => Err(vm.type_error("CustomStateSet is not available")),
        }
    }
    fn labels(vm: &mut Vm, this: ObjRef) -> JsResult<ObjRef> {
        let el = form_target(vm, this)?;
        Ok(crate::dom::forms::labels_of(vm, el))
    }
    fn set_form_value(
        vm: &mut Vm,
        this: ObjRef,
        value: Option<String>,
        _state: Option<Option<String>>,
    ) -> JsResult<()> {
        // (The forms prelude replaces this one: files and `FormData`
        // objects are its own.)
        let el = form_target(vm, this)?;
        set_form_value(
            vm,
            el,
            value.map_or(FormValue::None, |v| FormValue::One(FormDatum::Text(v))),
        );
        Ok(())
    }
    fn set_validity(
        vm: &mut Vm,
        this: ObjRef,
        flags: dicts::ValidityStateFlags,
        message: Option<String>,
        anchor: Option<NodeId>,
    ) -> JsResult<()> {
        let el = form_target(vm, this)?;
        let validity = [
            flags.value_missing,
            flags.type_mismatch,
            flags.pattern_mismatch,
            flags.too_long,
            flags.too_short,
            flags.range_underflow,
            flags.range_overflow,
            flags.step_mismatch,
            flags.bad_input,
            flags.custom_error,
        ];
        let invalid = validity.contains(&true);
        let message = message.unwrap_or_default();
        if invalid && message.is_empty() {
            return Err(vm.type_error(
                "Failed to execute 'setValidity' on 'ElementInternals': The second argument should not be empty if one or more flags in the first argument are true.",
            ));
        }
        if let Some(a) = anchor
            && !with_dom(vm, |d| d.shadow_including_descendants(el).contains(&a))
        {
            return Err(rt::dom_exception(
                vm,
                "NotFoundError",
                "The anchor element should be a shadow-including inclusive descendant of the target element.",
            ));
        }
        with_dom_mut(vm, |d| {
            if let Some(f) = &mut d.custom_element_info_mut(el).form {
                f.validity = validity;
                f.message = if invalid { message } else { String::new() };
                f.anchor = anchor.filter(|_| invalid);
            }
        });
        Ok(())
    }
    fn check_validity(vm: &mut Vm, this: ObjRef) -> JsResult<bool> {
        let el = form_target(vm, this)?;
        crate::dom::forms::check_validity(vm, el)
    }
    fn report_validity(vm: &mut Vm, this: ObjRef) -> JsResult<bool> {
        let el = form_target(vm, this)?;
        crate::dom::forms::report_validity(vm, el)
    }
}

// ----------------------------------------------------------------------
// Form-associated custom elements
// ----------------------------------------------------------------------

/// The element of `this`, which must be form-associated.
fn form_target(vm: &mut Vm, this: ObjRef) -> JsResult<NodeId> {
    let el = internals_target(vm, this)?;
    if with_dom(vm, |d| d.form_associated(el).is_some()) {
        return Ok(el);
    }
    Err(rt::dom_exception(
        vm,
        "NotSupportedError",
        "The target element is not a form-associated custom element.",
    ))
}

/// `N.internalsElement(internals)`: the form-associated element of
/// `internals`.
pub(crate) fn n_internals_element(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::Object(this) = c.arg(0) else {
        return Err(vm.type_error("Illegal invocation"));
    };
    let el = form_target(vm, this)?;
    Ok(crate::wrap(vm, el))
}

/// Sets the submission value of `el`.
pub(crate) fn set_form_value(vm: &mut Vm, el: NodeId, value: FormValue) {
    with_dom_mut(vm, |d| {
        if let Some(f) = &mut d.custom_element_info_mut(el).form {
            f.value = value;
        }
    });
}

/// Makes `el` the form-associated custom element its definition `def`
/// says it is.
fn make_form_associated(vm: &mut Vm, el: NodeId, def: u32) {
    let env = env(vm);
    {
        let mut st = env.custom.borrow_mut();
        let d = &st.defs[def as usize];
        // (Only autonomous custom elements can be.)
        if !d.form_associated || d.name != d.local_name {
            return;
        }
        st.form_elements.push(el);
        if st.form_elements.len() >= 256 && st.form_elements.len().is_power_of_two() {
            let dom = env.dom.borrow();
            let st = &mut *st;
            st.form_elements.retain(|n| dom.contains(*n));
            let names = st
                .form_elements
                .iter()
                .filter_map(|&n| dom.get_attribute(n, "form"));
            st.form_names = names.map(str::to_owned).collect();
        }
    }
    with_dom_mut(vm, |d| {
        d.custom_element_info_mut(el).form = Some(Default::default())
    });
}

/// `nodes` (with their descendants) were inserted or removed: tells the
/// form-associated custom elements whose form owner or disabled state is
/// another one now. Those are among the ones in them, the ones that name an
/// id in them, and where a `legend` came or went, the ones of its fieldset.
pub fn forms_changed(vm: &mut Vm, nodes: &[NodeId]) {
    let env = env(vm);
    let els = {
        let st = env.custom.borrow();
        if st.form_elements.is_empty() {
            return;
        }
        let d = env.dom.borrow();
        let mut els = Vec::new();
        let mut ids: Vec<&str> = Vec::new();
        for &top in nodes.iter().filter(|&&n| d.contains(n)) {
            for n in std::iter::once(top).chain(d.descendants(top)) {
                if d.element(n).is_none() {
                    continue;
                }
                if d.form_associated(n).is_some() {
                    els.push(n);
                }
                if !st.form_names.is_empty()
                    && let Some(id) = d.get_attribute(n, "id")
                    && st.form_names.contains(id)
                {
                    ids.push(id);
                }
            }
            if d.is_html_element(top, "legend") {
                // (Another first legend of a disabled fieldset. A removed
                // one does not know its fieldset any more.)
                match d.parent(top) {
                    Some(p) if d.is_html_element(p, "fieldset") => {
                        els.extend(form_associated_in(&d, p));
                    }
                    Some(_) => {}
                    None => els.extend(&st.form_elements),
                }
            }
        }
        els.extend(naming(&d, &st, &ids));
        els
    };
    sync_forms(vm, &els);
}

/// The form-associated custom elements whose `form` attribute is one of
/// `ids`.
fn naming<'a>(d: &'a Dom, st: &'a CeState, ids: &'a [&str]) -> impl Iterator<Item = NodeId> + 'a {
    let all: &[NodeId] = if ids.is_empty() {
        &[]
    } else {
        &st.form_elements
    };
    all.iter().copied().filter(|&e| {
        d.contains(e)
            && d.get_attribute(e, "form")
                .is_some_and(|name| ids.contains(&name))
    })
}

/// The form-associated custom elements below `root`.
fn form_associated_in(d: &Dom, root: NodeId) -> impl Iterator<Item = NodeId> + '_ {
    d.descendants(root)
        .filter(|&n| d.form_associated(n).is_some())
}

/// The attribute `local` of `el`, which was `old`, changed (see
/// [`forms_changed`]).
pub fn form_attribute_changed(vm: &mut Vm, el: NodeId, local: &str, old: Option<&str>) {
    if !matches!(local, "id" | "form" | "disabled") {
        return;
    }
    let env = env(vm);
    let els: Vec<NodeId> = {
        let st = env.custom.borrow();
        if st.form_elements.is_empty() {
            return;
        }
        let d = env.dom.borrow();
        if local == "id" {
            let ids: Vec<&str> = [old, d.get_attribute(el, "id")]
                .into_iter()
                .flatten()
                .filter(|id| st.form_names.contains(*id))
                .collect();
            naming(&d, &st, &ids).collect()
        } else if d.form_associated(el).is_some() {
            vec![el]
        } else if local == "disabled" && d.is_html_element(el, "fieldset") {
            form_associated_in(&d, el).collect()
        } else {
            return;
        }
    };
    sync_forms(vm, &els);
}

/// Calls `formAssociatedCallback` and `formDisabledCallback` of those of
/// the form-associated custom elements `els` where something changed since
/// they were called last.
fn sync_forms(vm: &mut Vm, els: &[NodeId]) {
    let env = env(vm);
    for &el in els {
        if let Some(name) = with_dom(vm, |d| {
            let named = d.contains(el) && d.form_associated(el).is_some();
            Some(d.get_attribute(el, "form").filter(|_| named)?.to_owned())
        }) {
            env.custom.borrow_mut().form_names.insert(name);
        }
        let change = with_dom(vm, |d| {
            if !d.contains(el) || d.custom_element_state(el) != CustomElementState::Custom {
                return None;
            }
            let old = d.form_associated(el)?;
            let owner = rustomium_forms::owner::form_owner(d, el);
            let disabled = rustomium_forms::owner::is_disabled(d, el);
            let changed = (old.owner != owner, old.disabled != disabled);
            (changed.0 || changed.1).then_some((changed, owner, disabled))
        });
        let Some(((owner_changed, disabled_changed), owner, disabled)) = change else {
            continue;
        };
        with_dom_mut(vm, |d| {
            if let Some(f) = &mut d.custom_element_info_mut(el).form {
                f.owner = owner;
                f.disabled = disabled;
            }
        });
        if owner_changed {
            let form = owner.map_or(Value::Null, |f| crate::wrap(vm, f));
            enqueue_form_callback(vm, el, FORM_ASSOCIATED, vec![form]);
        }
        if disabled_changed {
            enqueue_form_callback(vm, el, FORM_DISABLED, vec![Value::Bool(disabled)]);
        }
    }
}

/// `formResetCallback` of `el`, whose form was reset.
pub(crate) fn form_reset(vm: &mut Vm, el: NodeId) {
    if state_of(vm, el) == CustomElementState::Custom {
        enqueue_form_callback(vm, el, FORM_RESET, Vec::new());
    }
}

fn enqueue_form_callback(vm: &mut Vm, el: NodeId, index: usize, args: Vec<Value>) {
    let Some(def) = element_definition(vm, el) else {
        return;
    };
    let f = def_value(vm, def, |d| d.form_callbacks[index].clone());
    if !f.is_undefined() {
        enqueue_reaction(vm, el, Reaction::Callback(f, args));
    }
}
