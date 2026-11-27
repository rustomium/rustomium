//! Natives of `IntersectionObserver` and `ResizeObserver` (the observers
//! themselves are written in the prelude, `prelude.js`).
//!
//! - **Registry.** [`LoopState::layout_observers`](crate::state::LoopState)
//!   lists the live observers of every window in creation order, with
//!   their targets. It holds them weakly, as for mutation observers (see
//!   `rt::gc`): an observer is kept alive by its targets (a node it
//!   observes is reachable) or by the scripts that refer to it. The
//!   observer object holds its targets, so a dropped observer and targets
//!   that are reachable only from each other are collected together.
//! - **Rendering steps.** The embedder runs [`run_observation_steps`] in
//!   "update the rendering" after style and layout: each window's prelude
//!   hook gathers and broadcasts its resize observations (`"resize"`),
//!   then, after paint, updates its intersection observations
//!   (`"intersection"`). Nothing runs without observers.
//! - **Geometry** comes from the embedder's layout ([`ViewHost::intersections`],
//!   [`ViewHost::box_sizes`]), one call per observer.

use oxide_js::vm::{CallCtx, JsResult, Value, Vm};
use rustomium_dom::NodeId;

use crate::state::{Env, env};
use crate::view::{
    IntersectionQuery, IntersectionRoot, MarginLength, RectF, document, host, in_page, node_arg,
    num, numbers,
};

/// Kind of a [`LayoutObserver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObserverKind {
    /// `IntersectionObserver`.
    Intersection,
    /// `ResizeObserver`.
    Resize,
}

/// One live observer (see the module docs).
#[derive(Debug, Clone)]
pub struct LayoutObserver {
    /// The realm of the window that created it.
    pub realm: oxide_js::vm::RealmId,
    /// Which kind.
    pub kind: ObserverKind,
    /// The observer object.
    pub observer: Value,
    /// Its observation targets.
    pub targets: Vec<NodeId>,
}

const HOOK: &str = "observations";

fn kind_arg(v: &Value) -> ObserverKind {
    match v {
        Value::Number(n) if *n == 1.0 => ObserverKind::Resize,
        _ => ObserverKind::Intersection,
    }
}

/// Values of an array argument (at most `max`).
fn array_values(vm: &mut Vm, list: &Value, max: u32) -> JsResult<Vec<Value>> {
    let mut out = Vec::new();
    if let Value::Object(o) = list {
        let len = vm.get(*o, &oxide_js::vm::PropertyKey::from_static("length"), list)?;
        let len = (vm.to_number(&len)?.clamp(0.0, f64::from(max))) as u32;
        for i in 0..len {
            out.push(vm.get(*o, &oxide_js::vm::PropertyKey::from(i), list)?);
        }
    }
    Ok(out)
}

/// `N.observerTargets(observer, kind, targets)`: registers the observer
/// (kind 0: intersection, 1: resize) or updates its targets; the next
/// rendering opportunity runs the observation steps.
pub(crate) fn n_observer_targets(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let observer = c.arg(0);
    if observer.as_object().is_none() {
        return Ok(Value::Undefined);
    }
    let kind = kind_arg(&c.arg(1));
    let targets: Vec<NodeId> = array_values(vm, &c.arg(2), 1 << 24)?
        .iter()
        .filter_map(|v| node_arg(vm, v))
        .collect();
    let realm = vm.realm;
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    match st
        .layout_observers
        .iter_mut()
        .find(|o| o.observer.as_object() == observer.as_object())
    {
        Some(o) => o.targets = targets,
        None => st.layout_observers.push(LayoutObserver {
            realm,
            kind,
            observer,
            targets,
        }),
    }
    st.observations_due = true;
    Ok(Value::Undefined)
}

/// `N.observerTarget(observer, kind, target, add)`: adds (once) or
/// removes one target of a registered observer.
pub(crate) fn n_observer_target(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let observer = c.arg(0);
    let (Some(o), Some(target)) = (observer.as_object(), node_arg(vm, &c.arg(2))) else {
        return Ok(Value::Undefined);
    };
    let kind = kind_arg(&c.arg(1));
    let add = c.arg(3).to_boolean();
    let realm = vm.realm;
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    let i = match st
        .layout_observers
        .iter()
        .position(|e| e.observer.as_object() == Some(o))
    {
        Some(i) => i,
        None => {
            st.layout_observers.push(LayoutObserver {
                realm,
                kind,
                observer: observer.clone(),
                targets: Vec::new(),
            });
            st.layout_observers.len() - 1
        }
    };
    let targets = &mut st.layout_observers[i].targets;
    if add {
        if !targets.contains(&target) {
            targets.push(target);
        }
    } else {
        targets.retain(|&t| t != target);
    }
    st.observations_due = true;
    Ok(Value::Undefined)
}

/// `N.observers(kind)`: the current window's live observers of a kind,
/// in creation order.
pub(crate) fn n_observers(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let kind = kind_arg(&c.arg(0));
    let realm = vm.realm;
    let list: Vec<Value> = env(vm)
        .state
        .borrow()
        .layout_observers
        .iter()
        .filter(|o| o.realm == realm && o.kind == kind)
        .map(|o| o.observer.clone())
        .collect();
    Ok(Value::Object(vm.new_array(list)))
}

/// `N.observerHook(fn)`: the window's rendering-steps function,
/// `fn(phase)` with phase `"resize"` or `"intersection"`.
pub(crate) fn n_observer_hook(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let realm = vm.realm;
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    st.realm_hooks
        .retain(|(r, n, _)| !(*r == realm && n == HOOK));
    st.realm_hooks.push((realm, HOOK.to_owned(), c.arg(0)));
    Ok(Value::Undefined)
}

/// `N.observationsDue()`: something observers depend on changed without
/// a DOM change (an element scrolled): run the steps at the next
/// rendering opportunity.
pub(crate) fn n_observations_due(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    if !st.layout_observers.is_empty() {
        st.observations_due = true;
    }
    Ok(Value::Undefined)
}

fn margins(vm: &mut Vm, v: &Value) -> JsResult<[MarginLength; 4]> {
    let values = array_values(vm, v, 8)?;
    let mut out = [MarginLength::default(); 4];
    for (i, m) in out.iter_mut().enumerate() {
        let value = match values.get(2 * i) {
            Some(v) => num(vm, v)?,
            None => 0.0,
        };
        let percent = values.get(2 * i + 1).is_some_and(Value::to_boolean);
        *m = MarginLength { value, percent };
    }
    Ok(out)
}

fn push_rect(out: &mut Vec<f64>, r: Option<RectF>) {
    match r {
        Some(r) => out.extend([1.0, r.x, r.y, r.width, r.height]),
        None => out.extend([0.0; 5]),
    }
}

/// Whether `node`'s document is same origin-domain with the top-level
/// document (`document.domain` is not supported).
fn same_origin_with_top(env: &Env, node_doc: NodeId) -> bool {
    let Some(top) = env.windows.borrow().first().map(|w| w.global) else {
        return true;
    };
    match crate::frames::window_for_document(env, node_doc) {
        Some(w) => crate::frames::same_origin(env, w.global, top),
        None => false,
    }
}

/// `N.intersections(root, rootMargin, scrollMargin, targets)`: per
/// target, `[tx, ty, tw, th, hasIntersection, ix, iy, iw, ih, hasRoot, rx,
/// ry, rw, rh]` (client coordinates; see [`crate::view::IntersectionGeometry`]).
/// Margins are `[top, top%, right, right%, bottom, bottom%, left, left%]`.
pub(crate) fn n_intersections(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let root = match c.arg(0) {
        Value::Null | Value::Undefined => IntersectionRoot::Implicit,
        v => match node_arg(vm, &v) {
            Some(n) => {
                let env = env(vm);
                let dom = env.dom.borrow();
                if dom.element(n).is_some() {
                    IntersectionRoot::Element(n)
                } else {
                    IntersectionRoot::Document(n)
                }
            }
            None => IntersectionRoot::Implicit,
        },
    };
    let root_margin = margins(vm, &c.arg(1))?;
    let scroll_margin = margins(vm, &c.arg(2))?;
    let values = array_values(vm, &c.arg(3), 1 << 24)?;
    let nodes: Vec<Option<NodeId>> = values.iter().map(|v| node_arg(vm, v)).collect();
    let (h, doc) = (host(vm), document(vm));
    let geometry = {
        let env = env(vm);
        let dom = env.dom.borrow();
        // Targets the host can measure: connected, in the page.
        let targets: Vec<NodeId> = nodes
            .iter()
            .flatten()
            .copied()
            .filter(|&n| {
                dom.contains(n)
                    && dom.is_connected(n)
                    && doc.is_some_and(|d| in_page(&env, &dom, n, d))
            })
            .collect();
        let same_origin = targets
            .iter()
            .map(|&n| same_origin_with_top(&env, dom.node_document(n)))
            .collect();
        let query = IntersectionQuery {
            root,
            root_margin,
            scroll_margin,
            targets,
            same_origin,
        };
        match (&h, doc) {
            (Some(h), Some(d)) if !query.targets.is_empty() => {
                let _forced = rustomium_base::trace::forced_by(|| "IntersectionObserver".into());
                let g = h.intersections(&dom, d, &query);
                query.targets.into_iter().zip(g).collect::<Vec<_>>()
            }
            _ => Vec::new(),
        }
    };
    let mut out = Vec::with_capacity(nodes.len());
    for n in nodes {
        let g = n.and_then(|n| geometry.iter().find(|(t, _)| *t == n).map(|(_, g)| *g));
        let mut v = Vec::with_capacity(14);
        // Targets that cannot be measured (disconnected) report empty
        // root bounds.
        let g = g.unwrap_or(crate::view::IntersectionGeometry {
            root_bounds: Some(RectF::default()),
            ..Default::default()
        });
        v.extend([g.target.x, g.target.y, g.target.width, g.target.height]);
        push_rect(&mut v, g.intersection);
        push_rect(&mut v, g.root_bounds);
        out.push(numbers(vm, &v));
    }
    Ok(Value::Object(vm.new_array(out)))
}

/// `N.beginObservation(nodes)`: the intersection step will measure these
/// nodes (see [`crate::view::ViewHost::begin_observation`]).
pub(crate) fn n_begin_observation(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let values = array_values(vm, &c.arg(0), 1 << 24)?;
    let nodes: Vec<NodeId> = values.iter().filter_map(|v| node_arg(vm, v)).collect();
    if let (Some(h), Some(d)) = (host(vm), document(vm)) {
        let env = env(vm);
        let dom = env.dom.borrow();
        let nodes: Vec<NodeId> = nodes
            .into_iter()
            .filter(|&n| dom.contains(n) && dom.is_connected(n) && in_page(&env, &dom, n, d))
            .collect();
        if !nodes.is_empty() {
            let _forced = rustomium_base::trace::forced_by(|| "IntersectionObserver".into());
            h.begin_observation(&dom, d, &nodes);
        }
    }
    Ok(Value::Undefined)
}

/// `N.endObservation()`.
pub(crate) fn n_end_observation(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(h) = host(vm) {
        h.end_observation();
    }
    Ok(Value::Undefined)
}

/// `N.boxSizes(targets)`: per target `null` (not rendered) or `[borderW,
/// borderH, contentX, contentY, contentW, contentH, deviceW, deviceH]`.
pub(crate) fn n_box_sizes(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let values = array_values(vm, &c.arg(0), 1 << 24)?;
    let nodes: Vec<Option<NodeId>> = values.iter().map(|v| node_arg(vm, v)).collect();
    let (h, doc) = (host(vm), document(vm));
    let sizes = {
        let env = env(vm);
        let dom = env.dom.borrow();
        let measurable: Vec<NodeId> = nodes
            .iter()
            .flatten()
            .copied()
            .filter(|&n| {
                dom.contains(n)
                    && dom.is_connected(n)
                    && doc.is_some_and(|d| in_page(&env, &dom, n, d))
            })
            .collect();
        match (&h, doc) {
            (Some(h), Some(d)) if !measurable.is_empty() => {
                let _forced = rustomium_base::trace::forced_by(|| "ResizeObserver".into());
                let s = h.box_sizes(&dom, d, &measurable);
                measurable.into_iter().zip(s).collect::<Vec<_>>()
            }
            _ => Vec::new(),
        }
    };
    let mut out = Vec::with_capacity(nodes.len());
    for n in nodes {
        let s = n.and_then(|n| sizes.iter().find(|(t, _)| *t == n).and_then(|(_, s)| *s));
        out.push(match s {
            Some(s) => numbers(
                vm,
                &[
                    s.border.0,
                    s.border.1,
                    s.content.x,
                    s.content.y,
                    s.content.width,
                    s.content.height,
                    s.device_content.0,
                    s.device_content.1,
                ],
            ),
            None => Value::Null,
        });
    }
    Ok(Value::Object(vm.new_array(out)))
}

/// `N.observerLoopError()`: reports the ResizeObserver loop error.
pub(crate) fn n_loop_error(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    env(vm).state.borrow_mut().resize_skipped = true;
    crate::dom::events::report_error_message(
        vm,
        "ResizeObserver loop completed with undelivered notifications.",
    )?;
    Ok(Value::Undefined)
}

/// Whether the page has intersection or resize observers.
pub fn has_observers(env: &Env) -> bool {
    !env.state.borrow().layout_observers.is_empty()
}

/// Whether the observation steps should run at the next rendering
/// opportunity even if nothing is painted: there are observers and an
/// observer was added or changed targets, an element scrolled, or the DOM
/// changed since the steps last ran.
pub fn observations_due(env: &Env) -> bool {
    let st = env.state.borrow();
    !st.layout_observers.is_empty()
        && (st.observations_due || st.observed_version != env.dom.borrow().version())
}

/// Marks the observation steps due (the document scrolled).
pub fn set_observations_due(env: &Env) {
    let mut st = env.state.borrow_mut();
    if !st.layout_observers.is_empty() {
        st.observations_due = true;
    }
}

/// Runs one phase of the observation steps (`"resize"`: gather and
/// broadcast active resize observations, with the depth loop;
/// `"intersection"`: run the update intersection observations steps) in
/// every window, top-level first. The intersection phase marks the steps
/// done. Does nothing without observers of that kind.
pub fn run_observation_steps(vm: &mut Vm, phase: ObserverKind) -> JsResult<()> {
    let env = env(vm);
    let realms: Vec<oxide_js::vm::RealmId> = {
        let st = env.state.borrow();
        let windows = env.windows.borrow();
        windows
            .iter()
            .map(|w| w.realm)
            .filter(|r| {
                st.layout_observers
                    .iter()
                    .any(|o| o.realm == *r && o.kind == phase)
            })
            .collect()
    };
    {
        let mut st = env.state.borrow_mut();
        match phase {
            ObserverKind::Resize => st.resize_skipped = false,
            // Done, unless resize observations were skipped (they wait
            // for the next rendering opportunity).
            ObserverKind::Intersection => {
                st.observations_due = std::mem::take(&mut st.resize_skipped);
                st.observed_version = env.dom.borrow().version();
            }
        }
    }
    let name = match phase {
        ObserverKind::Resize => "resize",
        ObserverKind::Intersection => "intersection",
    };
    for realm in realms {
        let Some(f) = crate::frames::realm_hook(vm, realm, HOOK) else {
            continue;
        };
        match vm.call(&f, Value::Undefined, &[Value::str(name)]) {
            Ok(_) => {}
            Err(oxide_js::vm::Throw::Halt(h)) => return Err(oxide_js::vm::Throw::Halt(h)),
            Err(t) => crate::dom::events::report_exception(vm, t)?,
        }
    }
    Ok(())
}
