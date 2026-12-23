//! GC integration (decision D-05): DOM nodes and their JS wrappers share
//! one lifetime model.
//!
//! - A wrapper reports its node as an *external* reference whenever it is
//!   marked; so do host objects holding node ids in their payload (live
//!   collections, events, â€¦) and the global object (its document).
//! - [`DomGc::trace_external`] marks those nodes and everything
//!   [`Dom::trace_node`](rustomium_dom::Dom::trace_node) reports as
//!   reachable from them (parent, children, node document, template
//!   contents, Attr nodes, â€¦). For each newly marked node that has a
//!   wrapper, the wrapper is marked too, so a wrapper stays alive (with its
//!   expando properties and event listeners) as long as its node is
//!   reachable â€” `node === node` holds across collections.
//! - Nodes are reclaimed only at *quiescent* collections requested by the
//!   event loop between tasks ([`crate::collect_garbage`],
//!   [`crate::collect_dom_garbage`]), when no native code holds bare node
//!   ids. Collections triggered inside scripts only free unreachable JS
//!   objects (unreachable wrappers' reflector slots are cleared, so a fresh
//!   wrapper is made if the node is wrapped again).
//! - While an HTML parser is active every node is kept alive (the parser
//!   holds node ids on its stacks).
//!
//! # Minor collections
//!
//! A minor collection traces only young objects; old ones count as
//! reachable and do not report their nodes again. So that a minor
//! collection still marks every reachable node, the hooks keep the set of
//! nodes an old host object may hold, `Env::gc_held`: every id the
//! collector hands to [`DomGc::trace_external`], in any collection, since
//! the last full collection began. That covers
//!
//! - a host object that grows old: the collection that promotes it traces
//!   it, and so reports its nodes;
//! - an old host object that is changed afterwards: the write barrier
//!   remembers it and the next minor collection traces it again. Payloads
//!   whose nodes change behind a shared reference (live ranges, node
//!   iterators) answer `HostPayload::rescan_always` and are traced by every
//!   minor collection;
//! - a full collection, which starts from an empty set and traces every
//!   live host object.
//!
//! The held nodes are roots of minor collections. With them, the nodes a
//! minor collection marks are a superset of what a full collection would
//! mark at the same point (it treats dead old objects as alive), which
//! makes two things safe:
//!
//! - **Wrappers are ordinary young objects.** A wrapper holds its node in
//!   its payload (`EventTargetData::node`), not in `HostData::external`,
//!   so the collector does not keep it for being a wrapper. It survives a
//!   minor collection when a root or an old object refers to it, or when
//!   its node is marked (the node marks its wrapper). Otherwise the node is
//!   unreachable and the wrapper dies young, as it would in a full
//!   collection.
//! - **A quiescent minor collection may sweep the arena**
//!   ([`crate::collect_dom_garbage`]): a node it leaves unmarked is
//!   referenced by nothing. The rule for such an early free is exactly
//!   that: at a quiescent point, with no parser active, the node is
//!   reachable (through the edges of `Dom::trace_node`) from none of: the
//!   roots below (documents of windows, focus, pinned nodes, the loader's
//!   and the embedder's nodes, selections, custom element queues, media),
//!   the held nodes, the nodes of young host objects that survive, and the
//!   nodes of old host objects changed since the last collection.
//!
//! One more root makes up for what the old rule (every young wrapper
//! survives minor collections) gave for free. The host fires the events of
//! some elements later, from a bare node id that is no root: it finds the
//! images to load by looking at the arena between tasks, it answers a file
//! chooser. A `new Image()` with a `load` listener that nothing else
//! refers to would lose its wrapper, and the listener, before the event.
//! So a node whose wrapper got a listener or handler since the last
//! collection is a root of the next minor collection
//! (`LoopState::listening`); its wrapper is old after that, and full
//! collections decide about it as they always did.
//!
//! What a minor collection cannot free is a node kept only by a wrapper
//! (or another host object) that grew old and died since: its id stays in
//! the held set until the next full collection.
//!
//! # Minor collections inside scripts
//!
//! A minor collection that is not quiescent frees no node, so it only has
//! to decide which young wrappers live. It does not walk the DOM from the
//! roots and the held nodes (a whole page per collection): a young
//! wrapper lives if its node is not *isolated*, if the node is held or a
//! node root, or if a traced host object reports the node. Isolated means
//! that the node has no edge in
//! [`Dom::trace_node`](rustomium_dom::Dom::trace_node) but the one to its
//! node document, and is not a document, a fragment or a `template`
//! element (the targets of the edges that have no reverse edge). Any
//! other node may be reachable through the DOM, so its young wrapper is
//! kept (later collections decide about it once it is old); an isolated
//! node is reachable only through its own wrapper or a host object, which
//! the collector traces. Observers are all kept. Only the young wrappers
//! can die in a minor collection, so the collected ones are looked for
//! among them (`Env::young_wrappers`), not among every reflected node.
//! `RUSTOMIUM_DOM_GC_LIGHT=0` makes such collections walk the DOM as
//! quiescent ones do.
//!
//! In verify mode ([`crate::set_dom_gc_verify`]) a quiescent minor
//! collection frees no node; the full collection that follows it at once
//! checks that its own marking reaches none of the nodes the minor
//! collection would have freed and none of the nodes whose wrappers it
//! collected. Under `OXJS_GC_VERIFY=1` the engine follows *every* minor
//! collection with a full marking pass; in verify mode that pass also
//! checks the wrappers the minor collection just collected.

use std::rc::{Rc, Weak};

use oxide_js::vm::{GcHooks, GcMarker, ObjRef};
use rustomium_dom::{NodeId, Reflector};

use crate::state::Env;

/// The [`GcHooks`] of a binding runtime.
#[derive(Debug)]
pub struct DomGc {
    pub(crate) env: Weak<Env>,
    pending: Vec<NodeId>,
    /// Whether the marking pass in progress (or the last one) is minor.
    minor: bool,
    /// Whether a marking pass began that no `after_collection` ended yet.
    /// A pass that never ends is the engine's verification pass
    /// (`OXJS_GC_VERIFY`), a full marking right after a minor collection.
    marking: bool,
    /// Verify mode: the nodes whose wrappers the last minor collection
    /// collected, until the next marking pass begins.
    lost: Vec<NodeId>,
    /// Whether the marking pass in progress is a minor collection inside
    /// a script, which does not walk the DOM (module docs).
    light: bool,
}

impl DomGc {
    /// Hooks for `env`.
    pub fn new(env: &Rc<Env>) -> Self {
        Self {
            env: Rc::downgrade(env),
            pending: Vec::new(),
            minor: false,
            marking: false,
            lost: Vec::new(),
            light: false,
        }
    }
}

impl DomGc {
    /// Whether this collection may reclaim DOM nodes.
    fn quiescent(&self, env: &Env, state: &crate::state::LoopState) -> bool {
        env.quiescent.get() && state.parsing == 0
    }

    /// Marks everything
    /// [`Dom::trace_node`](rustomium_dom::Dom::trace_node) reaches from the
    /// pending nodes (already in `Env::gc_marks`), and the wrappers and
    /// observers of the nodes marked.
    fn mark_pending(&mut self, env: &Env, marker: &mut GcMarker<'_>) {
        let dom = env.dom.borrow();
        let mut marks = env.gc_marks.borrow_mut();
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

    /// A minor collection inside a script (module docs): marks the
    /// wrappers of the node `roots`, of the young wrappers that may be
    /// reachable through the DOM, and every observer.
    fn mark_light(&mut self, env: &Env, marker: &mut GcMarker<'_>, roots: &[NodeId]) {
        let dom = env.dom.borrow();
        let held = env.gc_held.borrow();
        let mut marks = env.gc_marks.borrow_mut();
        for &n in roots {
            if dom.contains(n) && marks.insert(n) {
                marker.add_work(1);
                if let Some(Reflector(bits)) = dom.reflector(n) {
                    marker.mark_object(ObjRef::from_bits(bits));
                }
            }
        }
        for &n in env.young_wrappers.borrow().iter() {
            if !dom.contains(n) || marks.contains(&n) {
                continue;
            }
            let Some(Reflector(bits)) = dom.reflector(n) else {
                continue;
            };
            if held.contains(&n) || !isolated(&dom, n) {
                marks.insert(n);
                marker.add_work(1);
                marker.mark_object(ObjRef::from_bits(bits));
            }
        }
        let state = env.state.borrow();
        for (v, _) in &state.mutation_observers {
            marker.mark(v);
        }
        for o in &state.layout_observers {
            marker.mark(&o.observer);
        }
    }

    /// Verify mode: panics if a node of `nodes` is marked. `what` says why
    /// none may be.
    fn check_unmarked(env: &Env, nodes: &[NodeId], what: &str) {
        let dom = env.dom.borrow();
        let marks = env.gc_marks.borrow();
        let bad: Vec<String> = nodes
            .iter()
            .filter(|&&n| dom.contains(n) && marks.contains(&n))
            .take(8)
            .map(|&n| {
                format!(
                    "{n:?} {:?} {} (parent {:?}, wrapper {})",
                    dom.node_type(n),
                    dom.element(n).map_or("", |e| &*e.local_name),
                    dom.parent(n),
                    dom.reflector(n).is_some()
                )
            })
            .collect();
        assert!(
            bad.is_empty(),
            "DOM collection verification: a full marking pass reaches {what}: {bad:?}"
        );
    }
}

/// Whether node `n` is isolated (module docs, "Minor collections inside
/// scripts"): its only edge is to its node document, and it is no target
/// of an edge without a reverse edge.
fn isolated(dom: &rustomium_dom::Dom, n: NodeId) -> bool {
    use rustomium_dom::NodeType;
    if !matches!(
        dom.node_type(n),
        NodeType::Element | NodeType::Text | NodeType::Comment | NodeType::ProcessingInstruction
    ) || dom.element(n).is_some_and(|e| &*e.local_name == "template")
    {
        return false;
    }
    let doc = dom.node_document(n);
    let mut other = false;
    dom.trace_node(n, &mut |m: NodeId| other |= m != doc);
    !other
}

/// Reports the `<img>` elements outside the tree (`new Image()`) of the
/// page's documents whose image is still loading and that have a wrapper
/// (where their listeners live): the host fires `load` or `error` at them
/// later, from a bare node id, and nothing else may refer to them
/// (`img.onload = …; img.src = …` with the image dropped). Images in the
/// tree live with their document.
fn loading_images(env: &Env, roots: &mut Vec<NodeId>) {
    let Some(host) = env.view.try_borrow().ok().and_then(|v| v.clone()) else {
        return;
    };
    let dom = env.dom.borrow();
    if dom.html_image_count() == 0 {
        return;
    }
    // The documents whose images the host loads.
    let docs: Vec<NodeId> = env
        .document
        .get()
        .into_iter()
        .chain(env.windows.borrow().iter().filter_map(|w| w.document.get()))
        .collect();
    // Images that changed since the host last looked at their sources: a new
    // source of theirs is still to be loaded, whatever became of the last
    // one (`None`: any may have changed).
    let changed: Option<std::collections::HashSet<NodeId>> = match host.image_sources_seen() {
        None => Some(std::collections::HashSet::new()),
        Some(seen) => dom.changes_since(seen).map(|changes| {
            changes
                .iter()
                .filter_map(|(_, c)| match *c {
                    rustomium_dom::DomChange::Data(n) => Some(n),
                    _ => None,
                })
                .collect()
        }),
    };
    let unseen = |n: NodeId| changed.as_ref().is_none_or(|c| c.contains(&n));
    for n in dom.all_nodes() {
        let Some(e) = dom.element(n) else { continue };
        if e.namespace != Some(rustomium_dom::Namespace::Html)
            || &*e.local_name != "img"
            || dom.reflector(n).is_none()
            || dom.is_connected(n)
        {
            continue;
        }
        let source = e
            .attribute("src")
            .or_else(|| e.attribute("srcset"))
            .is_some_and(|s| !s.trim().is_empty());
        if source && docs.contains(&dom.node_document(n)) && (unseen(n) || host.image_loading(n)) {
            roots.push(n);
        }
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
        // A retention walk (`Vm::retention`) marks like a full collection
        // but is none: it leaves the state of the collections alone, apart
        // from the marks (cleared by the next pass) and the held set,
        // which it only adds to.
        let diagnostic = marker.is_diagnostic();
        if diagnostic {
            // The marks of a verification pass are about to be replaced.
            self.lost.clear();
        } else if self.marking {
            // Nothing ended the marking pass before this one: it was the
            // engine's verification pass, a full marking right after a
            // minor collection, and `Env::gc_marks` still holds its marks.
            if !self.minor && !self.lost.is_empty() {
                Self::check_unmarked(
                    &env,
                    &self.lost,
                    "nodes whose wrappers the minor collection before it collected",
                );
            }
            self.lost.clear();
        }
        let minor = marker.is_minor();
        let light =
            minor && !diagnostic && light_minor() && !self.quiescent(&env, &env.state.borrow());
        if !diagnostic {
            self.minor = minor;
            self.marking = true;
            self.light = light;
        }
        env.gc_marks.borrow_mut().clear();
        // Node roots, marked at the end (they are not "held": a root is
        // reported again by every collection for as long as it is one).
        let mut roots: Vec<NodeId> = Vec::new();
        // Where each kind of node root starts in `roots`, for the
        // retaining paths of `Vm::retention` (see the end).
        let mut groups: Vec<(&'static str, usize)> = Vec::new();
        if light {
            // The held nodes are tested per young wrapper (`mark_light`).
        } else if minor {
            groups.push(("nodes held by old host objects (minor collections)", 0));
            // Old host objects are not traced: the nodes they may hold.
            let dom = env.dom.borrow();
            let held = env.gc_held.borrow();
            roots.extend(held.indices().filter_map(|i| dom.node_at(i)));
        } else if !diagnostic {
            // Every live host object reports its nodes again.
            env.gc_held.borrow_mut().clear();
        }
        marker.section("custom element registries and reaction queues");
        crate::dom::custom_elements::trace_roots(&env, marker);
        marker.section("media elements");
        crate::media::trace_roots(&env, marker);
        marker.section("web audio");
        crate::webaudio::trace_roots(&env, marker);
        groups.push((
            "nodes held by the script hooks (loader, renderer)",
            roots.len(),
        ));
        if let Some(hooks) = env.hooks() {
            hooks.trace_nodes(&mut |n| roots.push(n));
        }
        let state = env.state.borrow();
        marker.section("timers and queued tasks");
        for t in &state.timers {
            marker.mark(&t.callback);
            for a in &t.args {
                marker.mark(a);
            }
        }
        marker.section("animation frame callbacks");
        for (_, cb) in &state.animation_frame_callbacks {
            marker.mark(cb);
        }
        // DevTools object handles (released with the document).
        marker.section("devtools object handles");
        for v in state.inspector.values() {
            marker.mark(v);
        }
        marker.section("network callbacks, prelude hooks and realm hooks");
        for cb in state
            .net_callbacks
            .iter()
            .map(|(_, cb)| cb)
            .chain(state.prelude_hooks.iter().map(|(_, f)| f))
            .chain(state.realm_hooks.iter().map(|(_, _, f)| f))
        {
            marker.mark(cb);
        }
        // Streamed requests (`fetch()` bodies, event sources): their
        // callbacks live while the stream does.
        crate::netstream::trace_roots(&env, marker);
        groups.push(("focused element", roots.len()));
        if let Some(f) = state.focused {
            roots.push(f);
        }
        // Mutation observers with records to deliver stay alive; the others
        // live while a node they observe does (`trace_external`). Outside
        // quiescent points native code may hold unreachable nodes, so every
        // observer that observes a node of a document shown in a window is
        // kept. Not those whose targets are all in other documents (a
        // discarded frame's above all: the observers its page left behind
        // kept its whole realm until the next quiescent collection): the
        // host works on no node of such a document by itself, so these
        // observers live while a target is reachable, as at quiescent
        // points.
        marker.section("observers (pending records; outside quiescent points, all that observe a window's document)");
        for v in &state.pending_mutation_observers {
            marker.mark(v);
        }
        if !self.quiescent(&env, &state) {
            let dom = env.dom.borrow();
            let windows = env.windows.borrow();
            let shown = |n: &NodeId| {
                dom.contains(*n) && {
                    let d = Some(dom.node_document(*n));
                    env.document.get() == d || windows.iter().any(|w| w.document.get() == d)
                }
            };
            for (v, targets) in &state.mutation_observers {
                if targets.iter().any(shown) {
                    marker.mark(v);
                }
            }
            // Intersection and resize observers likewise.
            for o in &state.layout_observers {
                if o.targets.iter().any(shown) {
                    marker.mark(&o.observer);
                }
            }
        }
        groups.push(("pinned nodes", roots.len()));
        roots.extend(state.pinned.iter().copied());
        // Elements the host fires events at later, from a bare node id:
        // they stay while that can happen (HTML: an element with a pending
        // load whose events can still be observed is not collected).
        groups.push((
            "elements with a pending load (file choosers, loading images)",
            roots.len(),
        ));
        crate::browser::trace_pending_file_inputs(&mut |n| roots.push(n));
        if !minor {
            // (Minor collections keep them anyway: a wrapper that got its
            // listener since the last collection roots its node, an old one
            // holds it.)
            loading_images(&env, &mut roots);
        }
        if minor {
            groups.push((
                "nodes that just got a listener (minor collections)",
                roots.len(),
            ));
            roots.extend(state.listening.iter().copied());
        }
        groups.push(("the page's document", roots.len()));
        roots.extend(env.document.get());
        marker.section("the page's window");
        if let Some(g) = env.global.get() {
            marker.mark_object(g);
        }
        marker.section("remote frame proxies");
        for (_, token) in &state.oopif.proxies {
            marker.mark_object(*token);
        }
        marker.section("windows of the page (Env::windows)");
        groups.push(("documents of the page's windows", roots.len()));
        for w in env.windows.borrow().iter() {
            marker.mark_object(w.global);
            roots.extend(w.document.get());
        }
        groups.push(("selections; every node while a parser runs", roots.len()));
        {
            // Live ranges kept by the embedder (selections) keep their
            // boundary nodes alive.
            let dom = env.dom.borrow();
            for (_, sel) in dom.selections() {
                if let Some(r) = &sel.range {
                    let b = r.get();
                    roots.push(b.start.node);
                    roots.push(b.end.node);
                }
            }
        }
        if state.parsing > 0 && !light {
            let dom = env.dom.borrow();
            roots.extend(dom.all_nodes());
        }
        drop(state);
        if light {
            self.mark_light(&env, marker, &roots);
            return;
        }
        if marker.is_diagnostic() {
            // A retention walk: one kind of node root at a time, so that
            // the wrappers and observers each kind reaches carry its name
            // (the union marked is the same).
            for (i, &(name, start)) in groups.iter().enumerate() {
                let end = groups.get(i + 1).map_or(roots.len(), |g| g.1);
                marker.section(name);
                {
                    let dom = env.dom.borrow();
                    let mut marks = env.gc_marks.borrow_mut();
                    self.pending.clear();
                    for &id in &roots[start..end] {
                        if dom.contains(id) && marks.insert(id) {
                            self.pending.push(id);
                        }
                    }
                }
                self.mark_pending(&env, marker);
            }
            return;
        }
        {
            let dom = env.dom.borrow();
            let mut marks = env.gc_marks.borrow_mut();
            self.pending.clear();
            for id in roots {
                if dom.contains(id) && marks.insert(id) {
                    self.pending.push(id);
                }
            }
        }
        self.mark_pending(&env, marker);
    }

    fn trace_external(&mut self, ids: &[u64], marker: &mut GcMarker<'_>) {
        let Some(env) = self.env.upgrade() else {
            return;
        };
        {
            let dom = env.dom.borrow();
            let mut marks = env.gc_marks.borrow_mut();
            let mut held = env.gc_held.borrow_mut();
            self.pending.clear();
            for &bits in ids {
                let id = NodeId::from_bits(bits);
                if !dom.contains(id) {
                    continue;
                }
                // The object reporting `id` is old from now on: later
                // minor collections will not ask it again.
                held.insert(id);
                if marks.insert(id) {
                    if self.light {
                        // No walk (module docs): the node's own wrapper.
                        if let Some(Reflector(b)) = dom.reflector(id) {
                            marker.mark_object(ObjRef::from_bits(b));
                        }
                    } else {
                        self.pending.push(id);
                    }
                }
            }
            if self.light {
                return;
            }
        }
        self.mark_pending(&env, marker);
    }

    fn describe_external(&self, id: u64) -> String {
        let Some(env) = self.env.upgrade() else {
            return String::new();
        };
        let Ok(dom) = env.dom.try_borrow() else {
            return String::new();
        };
        let n = NodeId::from_bits(id);
        if !dom.contains(n) {
            return "(freed node)".into();
        }
        let doc = dom.node_document(n);
        let url = dom
            .document_data(doc)
            .and_then(|d| d.url.as_ref().map(|u| u.to_string()))
            .unwrap_or_else(|| "about:blank".into());
        let mut s = format!("{:?}", dom.node_type(n));
        if let Some(e) = dom.element(n) {
            s = format!("<{}", e.qualified_name());
            for a in ["id", "class", "src"] {
                if let Some(v) = dom.get_attribute(n, a) {
                    s.push_str(&format!(" {a}=\"{v}\""));
                }
            }
            s.push('>');
        }
        format!(
            "{s} in document {doc:?} of {url}{}",
            if dom.is_connected(n) {
                ""
            } else {
                " (disconnected)"
            }
        )
    }

    fn describe_state(&self) -> String {
        let Some(env) = self.env.upgrade() else {
            return String::new();
        };
        let (Ok(dom), Ok(st), Ok(custom)) = (
            env.dom.try_borrow(),
            env.state.try_borrow(),
            env.custom.try_borrow(),
        ) else {
            return String::new();
        };
        format!(
            "DOM: {} nodes in {} slots; {} windows, {} timers, {} mutation observers, {} layout observers, {} network callbacks, {} console messages, {} custom element definitions",
            dom.len(),
            dom.slot_count(),
            env.windows.borrow().len(),
            st.timers.len(),
            st.mutation_observers.len(),
            st.layout_observers.len(),
            st.net_callbacks.len(),
            st.console.len(),
            custom.defs.len(),
        )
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
        self.marking = false;
        self.light = false;
        let minor = self.minor;
        // The wrappers that survived are old now.
        env.state.borrow_mut().listening.clear();
        let verify = env.gc_verify.get();
        let check = env.gc_check.borrow_mut().take();
        if let Some(check) = check.filter(|_| !minor) {
            // Verify mode: the DOM collection that ran just before this
            // full one must have decided nothing this marking contradicts.
            Self::check_unmarked(&env, &check.dead, "nodes a DOM collection would have freed");
            Self::check_unmarked(
                &env,
                &check.lost,
                "nodes whose wrappers a DOM collection collected",
            );
        }
        let mut dom = env.dom.borrow_mut();
        let marks = env.gc_marks.borrow();
        let quiescent = self.quiescent(&env, &env.state.borrow());
        // Clear reflector slots whose wrapper was collected (a minor
        // collection collects young wrappers only).
        let young = std::mem::take(&mut *env.young_wrappers.borrow_mut());
        let dead = |n: &NodeId| {
            dom.contains(*n)
                && dom
                    .reflector(*n)
                    .is_some_and(|Reflector(b)| !is_live(ObjRef::from_bits(b)))
        };
        let mut stale: Vec<NodeId> = if minor {
            young.into_iter().filter(dead).collect()
        } else {
            dom.reflected_nodes().filter(dead).collect()
        };
        stale.sort_unstable_by_key(|n| n.to_bits());
        stale.dedup();
        for &n in &stale {
            dom.set_reflector(n, None);
        }
        if quiescent && minor && verify {
            // Decide, but leave the freeing to the full collection that
            // checks the decision (`crate::collect_dom_garbage`).
            let dead = dom.all_nodes().filter(|n| !marks.contains(n)).collect();
            *env.gc_check.borrow_mut() = Some(crate::state::GcCheck {
                dead,
                lost: stale.clone(),
            });
        } else if quiescent {
            dom.sweep(|n| marks.contains(&n));
            crate::csp::sweep(&env.state, &dom);
        }
        // Checked if a verification pass follows (see `roots`).
        self.lost = match minor && verify && !quiescent {
            true => stale,
            false => Vec::new(),
        };
    }
}

/// Whether minor collections inside scripts skip the DOM walk
/// (`RUSTOMIUM_DOM_GC_LIGHT=0` turns it off).
fn light_minor() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RUSTOMIUM_DOM_GC_LIGHT").map_or(true, |v| v != "0"))
}
