//! GC integration (decision D-05): DOM nodes and their JS wrappers share
//! one lifetime model.
//!
//! - A wrapper reports its node as an *external* reference whenever it is
//!   marked; so do host objects holding node ids in their payload (live
//!   collections, events, …) and the global object (its document).
//! - [`DomGc::trace_external`] marks those nodes and everything
//!   [`Dom::trace_node`](rustomium_dom::Dom::trace_node) reports as
//!   reachable from them (parent, children, node document, template
//!   contents, Attr nodes, …). For each newly marked node that has a
//!   wrapper, the wrapper is marked too, so a wrapper stays alive (with its
//!   expando properties and event listeners) as long as its node is
//!   reachable — `node === node` holds across collections.
//! - Nodes are reclaimed only at *quiescent* collections requested by the
//!   event loop between tasks ([`crate::collect_garbage`]), when no native
//!   code holds bare node ids. Collections triggered inside scripts only
//!   free unreachable JS objects (unreachable wrappers' reflector slots are
//!   cleared, so a fresh wrapper is made if the node is wrapped again).
//! - While an HTML parser is active every node is kept alive (the parser
//!   holds node ids on its stacks).

use std::rc::{Rc, Weak};

use oxide_js::vm::{GcHooks, GcMarker, ObjRef};
use rustomium_dom::{NodeId, Reflector};

use crate::state::Env;

/// The [`GcHooks`] of a binding runtime.
#[derive(Debug)]
pub struct DomGc {
    pub(crate) env: Weak<Env>,
    pending: Vec<NodeId>,
}

impl DomGc {
    /// Hooks for `env`.
    pub fn new(env: &Rc<Env>) -> Self {
        Self {
            env: Rc::downgrade(env),
            pending: Vec::new(),
        }
    }
}

impl DomGc {
    /// Whether this collection may reclaim DOM nodes.
    fn quiescent(&self, env: &Env, state: &crate::state::LoopState) -> bool {
        env.quiescent.get() && state.parsing == 0
    }
}

impl GcHooks for DomGc {
    fn can_collect(&self) -> bool {
        // The roots are read from these cells: a collection while one is
        // mutably borrowed would miss them.
        self.env.upgrade().is_some_and(|e| {
            e.dom.try_borrow_mut().is_ok()
                && e.state.try_borrow_mut().is_ok()
                && e.custom.try_borrow().is_ok()
                && e.windows.try_borrow().is_ok()
                && e.media.try_borrow().is_ok()
                && e.webaudio.try_borrow_mut().is_ok()
                && e.hooks
                    .try_borrow()
                    .is_ok_and(|h| h.as_ref().is_none_or(|h| !h.gc_blocked()))
        })
    }

    fn roots(&mut self, marker: &mut GcMarker<'_>) {
        let Some(env) = self.env.upgrade() else {
            return;
        };
        env.gc_marks.borrow_mut().clear();
        crate::dom::custom_elements::trace_roots(&env, marker);
        crate::media::trace_roots(&env, marker);
        crate::webaudio::trace_roots(&env, marker);
        if let Some(hooks) = env.hooks() {
            hooks.trace_nodes(&mut |n| marker.external(n.to_bits()));
        }
        let state = env.state.borrow();
        for t in &state.timers {
            marker.mark(&t.callback);
            for a in &t.args {
                marker.mark(a);
            }
        }
        for (_, cb) in &state.animation_frame_callbacks {
            marker.mark(cb);
        }
        // DevTools object handles (released with the document).
        for v in state.inspector.values() {
            marker.mark(v);
        }
        for cb in state
            .net_callbacks
            .iter()
            .map(|(_, cb)| cb)
            .chain(state.prelude_hooks.iter().map(|(_, f)| f))
            .chain(state.realm_hooks.iter().map(|(_, _, f)| f))
        {
            marker.mark(cb);
        }
        if let Some(f) = state.focused {
            marker.external(f.to_bits());
        }
        // Mutation observers with records to deliver stay alive; the others
        // live while a node they observe does (`trace_external`). Outside
        // quiescent points native code may hold unreachable nodes, so every
        // observer that observes something is kept.
        for v in &state.pending_mutation_observers {
            marker.mark(v);
        }
        if !self.quiescent(&env, &state) {
            for (v, targets) in &state.mutation_observers {
                if !targets.is_empty() {
                    marker.mark(v);
                }
            }
            // Intersection and resize observers likewise.
            for o in &state.layout_observers {
                if !o.targets.is_empty() {
                    marker.mark(&o.observer);
                }
            }
        }
        for n in &state.pinned {
            marker.external(n.to_bits());
        }
        if let Some(d) = env.document.get() {
            marker.external(d.to_bits());
        }
        if let Some(g) = env.global.get() {
            marker.mark_object(g);
        }
        for (_, token) in &state.oopif.proxies {
            marker.mark_object(*token);
        }
        for w in env.windows.borrow().iter() {
            marker.mark_object(w.global);
            if let Some(d) = w.document.get() {
                marker.external(d.to_bits());
            }
        }
        {
            // Live ranges kept by the embedder (selections) keep their
            // boundary nodes alive.
            let dom = env.dom.borrow();
            for (_, sel) in dom.selections() {
                if let Some(r) = &sel.range {
                    let b = r.get();
                    marker.external(b.start.node.to_bits());
                    marker.external(b.end.node.to_bits());
                }
            }
        }
        if state.parsing > 0 {
            let dom = env.dom.borrow();
            for n in dom.all_nodes() {
                marker.external(n.to_bits());
            }
        }
    }

    fn trace_external(&mut self, ids: &[u64], marker: &mut GcMarker<'_>) {
        let Some(env) = self.env.upgrade() else {
            return;
        };
        let dom = env.dom.borrow();
        let mut marks = env.gc_marks.borrow_mut();
        self.pending.clear();
        for &bits in ids {
            let id = NodeId::from_bits(bits);
            if dom.contains(id) && marks.insert(id) {
                self.pending.push(id);
            }
        }
        while let Some(n) = self.pending.pop() {
            // Sizes the nursery: minor collections trace the DOM too.
            marker.add_work(1);
            if let Some(Reflector(bits)) = dom.reflector(n) {
                marker.mark_object(ObjRef::from_bits(bits));
            }
            let pending = &mut self.pending;
            dom.trace_node(n, &mut |m: NodeId| {
                // Unlinked parser leftovers may point at freed documents.
                if dom.contains(m) && marks.insert(m) {
                    pending.push(m);
                }
            });
        }
        // A node's registered observers are reachable from the node.
        let state = env.state.borrow();
        for (v, targets) in &state.mutation_observers {
            if targets.iter().any(|t| marks.contains(t)) {
                marker.mark(v);
            }
        }
        // So are its intersection and resize observers (the observer
        // holds its targets, so an observer and targets reachable only
        // from each other are collected together).
        for o in &state.layout_observers {
            if o.targets.iter().any(|t| marks.contains(t)) {
                marker.mark(&o.observer);
            }
        }
    }

    fn after_collection(&mut self, is_live: &dyn Fn(ObjRef) -> bool) {
        let Some(env) = self.env.upgrade() else {
            return;
        };
        env.state
            .borrow_mut()
            .mutation_observers
            .retain(|(v, _)| v.as_object().is_some_and(is_live));
        env.state
            .borrow_mut()
            .layout_observers
            .retain(|o| o.observer.as_object().is_some_and(is_live));
        crate::webaudio::after_collection(&env, is_live);
        let mut dom = env.dom.borrow_mut();
        let marks = env.gc_marks.borrow();
        let quiescent = self.quiescent(&env, &env.state.borrow());
        // Clear reflector slots whose wrapper was collected.
        let stale: Vec<NodeId> = dom
            .reflected_nodes()
            .filter(|&n| {
                dom.reflector(n)
                    .is_some_and(|Reflector(b)| !is_live(ObjRef::from_bits(b)))
            })
            .collect();
        for n in stale {
            dom.set_reflector(n, None);
        }
        if quiescent {
            dom.sweep(|n| marks.contains(&n));
        }
    }
}
