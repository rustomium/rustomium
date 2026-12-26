//! "Why is this alive?": retaining paths from the collector's roots to a
//! cell or a realm ([`Vm::retention`]), for finding leaks.
//!
//! A [`Retention`] is a breadth-first walk over everything a full
//! collection would mark, made outside any collection (nothing is marked
//! or freed): the embedder's roots ([`crate::vm::GcHooks::roots`], named by
//! [`crate::vm::GcMarker::section`]), the realms the host still uses, the
//! running frames, the stacks, the root lists, the job queue, and from
//! there the cells' references, the external objects of the embedder
//! ([`crate::vm::GcHooks::trace_external`]), the ephemeron tables and the
//! detached realms that something reachable belongs to. It records, for
//! every cell and realm reached, what led to it first, so the path it
//! prints is a shortest one (in cells), not the only one.
//!
//! `OXJS_GC_RETAIN=1` prints, after every full collection, the detached
//! realms that survived it, with the retaining path of each realm the
//! first time it is seen (lines `oxjs-retain …`, to stderr or to the file
//! `OXJS_GC_STATS_FILE` names). Slow: every report walks the heap.

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;

use oxide_js_gc::{EdgeScanner, Edges, Handle, Trace as _};

use crate::heap::{Cell, EnvKind, REFER_REALM, trace_active_frame, trace_raw, trace_value};
use crate::object::{ObjectKind, PrivateElement, RealmId};
use crate::shape::Slot;
use crate::value::{ObjRef, PropertyKey, Value};
use crate::vm::{GcHooks, GcMarker, Vm, trace_job};

/// What a retaining step starts from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holder {
    /// A root set of the collector (its name).
    Root(&'static str),
    /// A heap cell.
    Cell(Handle),
    /// A realm (its global object, intrinsics, global lexical bindings,
    /// template objects and modules).
    Realm(RealmId),
}

/// How a holder refers to what it retains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Via {
    /// A handle it stores.
    Direct,
    /// An external object of the embedder (a DOM node) it reports; the
    /// embedder marked the retained cell for it.
    External(u64),
    /// An ephemeron table's value, kept by this key.
    WeakValue(Handle),
    /// A realm id it stores (a function's realm, a global environment).
    Realm,
    /// A module record of the realm (a namespace object).
    Module(u32),
    /// It is a cell a detached realm lives by (its global object, global
    /// environment, `Object.prototype` or `Function.prototype`).
    Anchor,
}

/// The cells and realms a full collection would keep, each with what
/// reaches it first (see the module docs).
#[derive(Debug, Default)]
pub struct Retention {
    cells: HashMap<u32, (Holder, Via)>,
    realms: HashMap<RealmId, (Holder, Via)>,
}

impl Retention {
    /// Whether the cell `o` is reachable.
    pub fn reaches(&self, o: ObjRef) -> bool {
        self.cells.contains_key(&o.0.index())
    }

    /// Whether realm `id` is reachable (always, unless it is detached).
    pub fn reaches_realm(&self, id: RealmId) -> bool {
        self.realms.contains_key(&id)
    }

    /// Number of cells reached.
    pub fn cell_count(&self) -> usize {
        self.cells.len()
    }
}

struct Walk<'a> {
    vm: &'a Vm,
    hooks: &'a mut Option<Box<dyn GcHooks>>,
    scanner: EdgeScanner,
    out: Retention,
    queue: VecDeque<Holder>,
    /// Anchor cells of the detached realms.
    anchors: HashMap<Handle, RealmId>,
    weak: Vec<Handle>,
}

impl Walk<'_> {
    fn cell(&mut self, h: Handle, from: Holder, via: Via) {
        if !self.vm.heap.contains(h) || self.out.cells.contains_key(&h.index()) {
            return;
        }
        self.out.cells.insert(h.index(), (from, via));
        self.queue.push_back(Holder::Cell(h));
        if let Some(&r) = self.anchors.get(&h) {
            self.realm(r, Holder::Cell(h), Via::Anchor);
        }
    }

    fn realm(&mut self, id: RealmId, from: Holder, via: Via) {
        let Some(r) = self.vm.realms.get(id as usize) else {
            return;
        };
        if r.dead || self.out.realms.contains_key(&id) {
            return;
        }
        self.out.realms.insert(id, (from, via));
        self.queue.push_back(Holder::Realm(id));
    }

    fn external(&mut self, id: u64, from: Holder) {
        let mut ids = vec![id];
        while let Some(id) = ids.pop() {
            let Some(h) = self.hooks.as_mut() else {
                return;
            };
            let e = self.scanner.scan(None, |t| {
                h.trace_external(
                    &[id],
                    &mut GcMarker {
                        tracer: t,
                        sections: None,
                    },
                );
            });
            for c in e.cells {
                self.cell(c, from, Via::External(id));
            }
            ids.extend(e.externals);
        }
    }

    fn edges(&mut self, e: Edges, from: Holder) {
        if e.weak
            && let Holder::Cell(h) = from
        {
            self.weak.push(h);
        }
        for (kind, id) in e.referred {
            if kind == REFER_REALM {
                self.realm(id, from, Via::Realm);
            } else if let Some(m) = self.vm.modules.get(id as usize) {
                self.realm(m.realm, from, Via::Module(id));
            }
        }
        for c in e.cells {
            self.cell(c, from, Via::Direct);
        }
        for id in e.externals {
            self.external(id, from);
        }
    }

    fn root(&mut self, name: &'static str, trace: impl FnOnce(&mut oxide_js_gc::Tracer)) {
        let e = self.scanner.scan(None, trace);
        self.edges(e, Holder::Root(name));
    }

    fn run(&mut self) {
        loop {
            while let Some(n) = self.queue.pop_front() {
                let vm = self.vm;
                let e = match n {
                    Holder::Cell(h) if h.is_compact() => {
                        if !vm.heap.contains(h) {
                            continue;
                        }
                        let space = vm.heap.compact();
                        let w = h.compact_word();
                        let n = 1 + oxide_js_gc::header::capacity(space.word(w));
                        let words = space.words(w + 1, n);
                        self.scanner.scan(Some(h), |t| {
                            crate::compact::trace_compact_words(words, t);
                        })
                    }
                    Holder::Cell(h) => match vm.heap.try_get(h) {
                        Some(cell) => self.scanner.scan(Some(h), |t| cell.trace(t)),
                        None => continue,
                    },
                    Holder::Realm(id) => self.scanner.scan(None, |t| {
                        vm.realms[id as usize].trace(t);
                        for m in vm.modules.iter().filter(|m| m.realm == id) {
                            m.trace(t);
                        }
                    }),
                    Holder::Root(_) => continue,
                };
                self.edges(e, n);
            }
            // Ephemerons: a value lives while its table and its key do.
            let mut found = Vec::new();
            for &w in &self.weak {
                if let Some(Cell::Object(o)) = self.vm.heap.try_get(w)
                    && let ObjectKind::WeakMap(m) = &o.kind
                {
                    for (k, v) in m.entries.iter().flatten() {
                        let key = match k {
                            Value::Object(k) => {
                                if !self.out.cells.contains_key(&k.0.index()) {
                                    continue;
                                }
                                k.0
                            }
                            _ => w,
                        };
                        if let Value::Object(v) = v
                            && !self.out.cells.contains_key(&v.0.index())
                        {
                            found.push((v.0, w, key));
                        }
                    }
                }
            }
            for (v, w, key) in found {
                self.cell(v, Holder::Cell(w), Via::WeakValue(key));
            }
            if self.queue.is_empty() {
                break;
            }
        }
    }
}

impl Vm {
    /// Walks everything a full collection would keep now and records what
    /// retains each cell and realm (see the module docs). Only call at a
    /// safepoint, like [`Vm::collect_garbage`]; nothing is freed.
    pub fn retention(&mut self) -> Retention {
        let mut hooks = self.gc_hooks.take();
        if hooks.as_ref().is_some_and(|h| !h.can_collect()) {
            self.gc_hooks = hooks;
            return Retention::default();
        }
        let vm: &Vm = self;
        let mut w = Walk {
            vm,
            hooks: &mut hooks,
            scanner: EdgeScanner::with_compact(vm.heap.slot_count(), vm.heap.compact().words_len()),
            out: Retention::default(),
            queue: VecDeque::new(),
            anchors: HashMap::new(),
            weak: Vec::new(),
        };
        for (i, r) in vm.realms.iter().enumerate() {
            if r.detached && !r.dead {
                for h in r.anchors() {
                    w.anchors.insert(h, i as RealmId);
                }
            }
        }
        // The embedder's roots, by section.
        let mut sections: Vec<(&'static str, (usize, usize))> = Vec::new();
        let e = match w.hooks.as_mut() {
            Some(h) => w.scanner.scan(None, |t| {
                h.roots(&mut GcMarker {
                    tracer: t,
                    sections: Some(&mut sections),
                });
            }),
            None => Edges::default(),
        };
        let name = |pos: usize, external: bool| {
            sections
                .iter()
                .rev()
                .find(|(_, (c, x))| if external { *x <= pos } else { *c <= pos })
                .map_or("embedder roots", |(n, _)| *n)
        };
        for (i, &c) in e.cells.iter().enumerate() {
            w.cell(c, Holder::Root(name(i, false)), Via::Direct);
        }
        for (i, &x) in e.externals.iter().enumerate() {
            w.external(x, Holder::Root(name(i, true)));
        }
        // The VM's roots, as in `Vm::gc_pass`.
        w.root("temporary roots (Vm::root)", |t| {
            for v in vm.roots.iter() {
                trace_value(v, t);
            }
        });
        w.root("persistent roots", |t| {
            for v in vm.persistent.iter() {
                trace_value(v, t);
            }
        });
        w.root("Vm::host_data", |t| {
            for v in vm.host_data.values() {
                trace_value(v, t);
            }
        });
        w.root("unhandled rejections", |t| {
            for (v, _) in vm.unhandled_rejections.iter() {
                trace_value(v, t);
            }
        });
        w.root("import() waiting for its modules", |t| {
            for i in vm.waiting_imports.iter() {
                trace_value(&i.job, t);
                trace_value(&i.context, t);
            }
        });
        w.root("job queue (microtasks)", |t| {
            for j in vm.jobs.iter() {
                trace_job(j, t);
            }
        });
        w.root(
            "kept objects (WeakRef targets used by the current job)",
            |t| {
                for v in vm.kept_objects.iter() {
                    trace_value(v, t);
                }
            },
        );

        w.root("running frames", |t| {
            for f in vm.frames.iter() {
                trace_active_frame(f, t);
            }
        });
        w.root("value stack", |t| {
            for v in vm.stack.iter() {
                trace_raw(v, t);
            }
            trace_raw(&vm.acc, t);
        });
        w.realm(vm.realm, Holder::Root("current realm"), Via::Realm);
        for (i, r) in vm.realms.iter().enumerate() {
            if !r.dead && !r.detached {
                w.realm(i as RealmId, Holder::Root("realm in use"), Via::Realm);
            }
        }
        w.run();
        let out = w.out;
        self.gc_hooks = hooks;
        out
    }

    /// The retaining path of `to` in `r`, one step per line from a root
    /// (empty when `to` is not reachable).
    pub fn retaining_path(&self, r: &Retention, to: Holder) -> String {
        let mut steps = Vec::new();
        let mut cur = to;
        loop {
            let (from, via) = match cur {
                Holder::Root(_) => break,
                Holder::Cell(h) => match r.cells.get(&h.index()) {
                    Some(p) => *p,
                    None => return String::new(),
                },
                Holder::Realm(id) => match r.realms.get(&id) {
                    Some(p) => *p,
                    None => return String::new(),
                },
            };
            steps.push((from, via, cur));
            cur = from;
            if steps.len() > 10_000 {
                break;
            }
        }
        let mut out = String::new();
        for (i, (from, via, to)) in steps.iter().rev().enumerate() {
            if i == 0 {
                let _ = writeln!(out, "  {}", self.describe_holder(*from));
            }
            let edge = match (via, from, to) {
                (Via::Direct, Holder::Cell(p), Holder::Cell(c)) => self.describe_edge(*p, *c),
                (Via::Direct, Holder::Realm(id), Holder::Cell(c)) => {
                    self.describe_realm_edge(*id, *c)
                }
                (Via::Direct, _, _) => String::new(),
                (Via::External(id), _, _) => {
                    let d = self
                        .gc_hooks
                        .as_ref()
                        .map(|h| h.describe_external(*id))
                        .unwrap_or_default();
                    format!("external {id:#x} {d} =>")
                }
                (Via::WeakValue(k), _, _) => {
                    format!("ephemeron value of key {}", self.describe_cell(*k))
                }
                (Via::Realm, _, _) => "[[Realm]]".to_owned(),
                (Via::Module(m), _, _) => format!("module {m}"),
                (Via::Anchor, _, _) => "is an anchor of".to_owned(),
            };
            let _ = writeln!(out, "    {edge} -> {}", self.describe_holder(*to));
        }
        out
    }

    fn describe_holder(&self, h: Holder) -> String {
        match h {
            Holder::Root(n) => format!("root: {n}"),
            Holder::Cell(c) => self.describe_cell(c),
            Holder::Realm(id) => {
                let r = &self.realms[id as usize];
                format!("realm {id}{}", if r.detached { " (detached)" } else { "" })
            }
        }
    }

    /// Cell `h` for the descriptions: a compact object as a slot-table
    /// object (its snapshot, or its forwarded cell).
    fn cell_view(&self, h: Handle) -> Option<CellView<'_>> {
        if !h.is_compact() {
            return self.heap.try_get(h).map(CellView::Borrowed);
        }
        if !self.heap.contains(h) {
            return None;
        }
        match self.fat_of(ObjRef(h)) {
            Some(f) => self.heap.try_get(f).map(CellView::Borrowed),
            None => {
                let hd = self.c_head(ObjRef(h));
                Some(CellView::Owned(Box::new(Cell::Object(
                    *self.c_snapshot(ObjRef(h), hd),
                ))))
            }
        }
    }

    /// One line about cell `h`: its kind, name, realm, class.
    pub fn describe_cell(&self, h: Handle) -> String {
        let Some(cell) = self.cell_view(h) else {
            return format!("{h:?} (freed)");
        };
        match &*cell {
            Cell::Env(e) => match &e.kind {
                EnvKind::Decl(d) => {
                    let names: Vec<String> = d
                        .scope
                        .names
                        .iter()
                        .take(6)
                        .map(|n| n.to_rust_string())
                        .collect();
                    format!("{h:?} scope {{{}{}}}", names.join(", "), {
                        if d.scope.names.len() > 6 { ", …" } else { "" }
                    })
                }
                EnvKind::Object(_) => format!("{h:?} with-scope"),
                EnvKind::Global(r) => format!("{h:?} global scope of realm {r}"),
            },
            Cell::Object(o) => {
                let obj = ObjRef(h);
                let own_name = || match self
                    .ordinary_get_own(obj, &PropertyKey::from_static("name"))
                    .and_then(|d| d.value)
                {
                    Some(Value::String(s)) => s.to_rust_string(),
                    _ => String::new(),
                };
                let what = match &o.kind {
                    ObjectKind::Function(f) => {
                        let name = self.function_debug_name(obj, &f.code).to_rust_string();
                        let path = f
                            .script_or_module
                            .map(|sm| self.script_or_module_path(sm).to_string())
                            .unwrap_or_default();
                        format!("function {name}() of realm {} [{path}]", f.realm)
                    }
                    ObjectKind::Native(n) => {
                        format!("native function {}() of realm {}", own_name(), n.realm)
                    }
                    ObjectKind::Host(hd) => match hd.external.or_else(|| {
                        // A wrapper names its external object in its
                        // payload.
                        let mut first = None;
                        if let Some(p) = &hd.payload {
                            p.externals(&mut |e| first = first.or(Some(e)));
                        }
                        first
                    }) {
                        Some(x) => {
                            let d = self
                                .gc_hooks
                                .as_ref()
                                .map(|h| h.describe_external(x))
                                .unwrap_or_default();
                            format!("host {} (external {x:#x} {d})", hd.class.name)
                        }
                        None => format!("host {}", hd.class.name),
                    },
                    k => {
                        let kind = kind_name(k);
                        // The constructor's name, through the prototype.
                        let mut class = String::new();
                        let mut p = o.proto;
                        let mut depth = 0;
                        while let Some(pr) = p {
                            if let Some(Value::Object(c)) = self
                                .ordinary_get_own(pr, &PropertyKey::from_static("constructor"))
                                .and_then(|d| d.value)
                                && let Some(Value::String(s)) = self
                                    .ordinary_get_own(c, &PropertyKey::from_static("name"))
                                    .and_then(|d| d.value)
                            {
                                class = s.to_rust_string();
                                break;
                            }
                            depth += 1;
                            if depth > 8 {
                                break;
                            }
                            p = self.try_obj(pr).and_then(|o| o.proto);
                        }
                        let keys: Vec<String> = o
                            .props
                            .keys(&self.shapes)
                            .iter()
                            .take(6)
                            .map(|k| format!("{k:?}"))
                            .collect();
                        format!("{kind} {class} {{{}}}", keys.join(", "))
                    }
                };
                format!("{h:?} {what}")
            }
        }
    }

    /// The realm's field that holds `child`.
    fn describe_realm_edge(&self, id: RealmId, child: Handle) -> String {
        let r = &self.realms[id as usize];
        if r.global.0 == child {
            return "global object".into();
        }
        if r.global_env.0 == child {
            return "global environment".into();
        }
        for (name, &i) in &r.global_lex {
            if r.global_lex_values
                .get(i as usize)
                .and_then(|b| b.value.as_object())
                .is_some_and(|o| o.0 == child)
            {
                return format!("global let/const {}", name.to_rust_string());
            }
        }
        if r.templates.values().any(|o| o.0 == child) {
            return "template object".into();
        }
        if r.host
            .iter()
            .any(|v| v.as_object().is_some_and(|o| o.0 == child))
        {
            return "realm host data".into();
        }
        for (mi, m) in self.modules.iter().enumerate() {
            if m.realm == id
                && (m.env.is_some_and(|e| e.0 == child)
                    || m.namespace.is_some_and(|n| n.0 == child)
                    || m.meta.is_some_and(|n| n.0 == child))
            {
                return format!("module {mi} ({})", m.path);
            }
        }
        "intrinsic".into()
    }

    /// The field or property of cell `parent` that holds `child`.
    fn describe_edge(&self, parent: Handle, child: Handle) -> String {
        let is = |v: &Value| matches!(v, Value::Object(o) if o.0 == child);
        let Some(cell) = self.cell_view(parent) else {
            return "?".into();
        };
        match &*cell {
            Cell::Env(e) => {
                if e.parent.is_some_and(|p| p.0 == child) {
                    return "[[OuterEnv]]".into();
                }
                match &e.kind {
                    EnvKind::Decl(d) => {
                        for (i, v) in d.slots.iter().enumerate() {
                            if v.as_object().is_some_and(|o| o.0 == child) {
                                return match d.scope.names.get(i) {
                                    Some(n) => format!("variable {}", n.to_rust_string()),
                                    None => format!("slot {i}"),
                                };
                            }
                        }
                        for b in &d.dynamic {
                            if is(&b.value) {
                                return format!("variable {}", b.name.to_rust_string());
                            }
                        }
                        "import".into()
                    }
                    EnvKind::Object(_) => "with object".into(),
                    EnvKind::Global(_) => "?".into(),
                }
            }
            Cell::Object(o) => {
                if o.proto.is_some_and(|p| p.0 == child) {
                    return "[[Prototype]]".into();
                }
                for k in o.props.keys(&self.shapes) {
                    match o.props.get(&self.shapes, &k) {
                        Some((_, Slot::Data(v))) if is(&v) => return format!(".{k:?}"),
                        Some((_, Slot::Accessor(g, s)))
                            if g.is_some_and(|g| g.0 == child)
                                || s.is_some_and(|s| s.0 == child) =>
                        {
                            return format!("accessor of .{k:?}");
                        }
                        _ => {}
                    }
                }
                for (name, p) in &o.privates {
                    let hit = match p {
                        PrivateElement::Field(v) => is(v),
                        PrivateElement::Method(m) => m.0 == child,
                        PrivateElement::Accessor(g, s) => {
                            g.is_some_and(|g| g.0 == child) || s.is_some_and(|s| s.0 == child)
                        }
                    };
                    if hit {
                        return format!("private {name:?}");
                    }
                }
                match &o.kind {
                    ObjectKind::Function(f) => {
                        if f.env.0 == child {
                            "[[Environment]]".into()
                        } else if f.home.is_some_and(|h| h.0 == child) {
                            "[[HomeObject]]".into()
                        } else {
                            "[[Fields]]/private methods".into()
                        }
                    }
                    ObjectKind::Native(n) => match n.slots.iter().position(is) {
                        Some(i) => format!("native slot {i}"),
                        None => "?".into(),
                    },
                    ObjectKind::Bound(b) => {
                        if b.target.0 == child {
                            "[[BoundTargetFunction]]".into()
                        } else if is(&b.this) {
                            "[[BoundThis]]".into()
                        } else {
                            "[[BoundArguments]]".into()
                        }
                    }
                    ObjectKind::Arguments(_) => "arguments scope".into(),
                    ObjectKind::Map(m) | ObjectKind::Set(m) => {
                        for (k, v) in m.entries.iter().flatten() {
                            if is(k) {
                                return "map/set key".into();
                            }
                            if is(v) {
                                return match k {
                                    Value::Object(k) => {
                                        format!("map value of key {}", self.describe_cell(k.0))
                                    }
                                    k => format!("map value of key {k:?}"),
                                };
                            }
                        }
                        "?".into()
                    }
                    ObjectKind::FinalizationRegistry(r) if is(&r.callback) => {
                        "finalization registry cleanup callback".into()
                    }
                    ObjectKind::FinalizationRegistry(_) => {
                        "finalization registry held value".into()
                    }
                    ObjectKind::Promise(p) => match &p.state {
                        crate::object::PromiseState::Fulfilled(v)
                        | crate::object::PromiseState::Rejected(v)
                            if is(v) =>
                        {
                            "promise result".into()
                        }
                        _ => "promise reaction".into(),
                    },
                    ObjectKind::Proxy(p) => {
                        if p.target.is_some_and(|t| t.0 == child) {
                            "[[ProxyTarget]]".into()
                        } else {
                            "[[ProxyHandler]]".into()
                        }
                    }
                    ObjectKind::ArrayBuffer(_) => "detach key".into(),
                    ObjectKind::TypedArray(_) | ObjectKind::DataView(_) => "buffer".into(),
                    ObjectKind::Coroutine(c) => {
                        let Some(f) = &c.frame else {
                            return "generator capability/queue".into();
                        };
                        if f.func.is_some_and(|x| x.0 == child) {
                            "suspended frame: function".into()
                        } else if f.env.0 == child {
                            "suspended frame: scope".into()
                        } else if is(&f.this) {
                            "suspended frame: this".into()
                        } else if f.regs.iter().any(is) || is(&f.acc) {
                            "suspended frame: register".into()
                        } else if f.args.iter().any(is) {
                            "suspended frame: argument".into()
                        } else {
                            "generator capability/queue".into()
                        }
                    }
                    ObjectKind::ForIn(_) => "for-in object".into(),
                    ObjectKind::Slots(tag, vs) => match vs.iter().position(is) {
                        Some(i) => format!("internal slot {i} (tag {tag})"),
                        None => "?".into(),
                    },
                    ObjectKind::Host(hd) => match hd.slots.iter().position(is) {
                        Some(i) => format!("host slot {i}"),
                        None => "host payload".into(),
                    },
                    _ => "?".into(),
                }
            }
        }
    }

    /// The retaining path of the object `o` now (empty when a full
    /// collection would free it).
    pub fn why_alive(&mut self, o: ObjRef) -> String {
        let r = self.retention();
        self.retaining_path(&r, Holder::Cell(o.0))
    }

    /// The detached realms a full collection would keep now, each with its
    /// retaining path and the number of its functions (`skip`: realms to
    /// list without their path).
    pub fn detached_realms_report(&mut self, skip: &dyn Fn(RealmId) -> bool) -> String {
        let r = self.retention();
        let mut functions: HashMap<RealmId, usize> = HashMap::new();
        for (_, cell) in self.heap.cells() {
            if let Cell::Object(o) = cell {
                let realm = match &o.kind {
                    ObjectKind::Function(f) => f.realm,
                    ObjectKind::Native(n) => n.realm,
                    _ => continue,
                };
                *functions.entry(realm).or_default() += 1;
            }
        }
        let mut out = String::new();
        let mut ids: Vec<RealmId> = r
            .realms
            .keys()
            .copied()
            .filter(|&id| self.realms[id as usize].detached)
            .collect();
        ids.sort_unstable();
        let _ = writeln!(
            out,
            "{} detached realms reachable of {} realms ({} freed), {} cells reachable: {ids:?}",
            ids.len(),
            self.realms.len(),
            self.realms.iter().filter(|r| r.dead).count(),
            r.cell_count()
        );
        for id in ids {
            if skip(id) {
                continue;
            }
            let _ = writeln!(
                out,
                "realm {id} ({} functions) is kept by:",
                functions.get(&id).copied().unwrap_or(0)
            );
            out.push_str(&self.retaining_path(&r, Holder::Realm(id)));
        }
        out
    }
}

fn kind_name(k: &ObjectKind) -> &'static str {
    match k {
        ObjectKind::Ordinary => "object",
        ObjectKind::Array { .. } => "array",
        ObjectKind::Function(_) => "function",
        ObjectKind::Native(_) => "native function",
        ObjectKind::Bound(_) => "bound function",
        ObjectKind::Error(_) => "error",
        ObjectKind::Boolean(_) | ObjectKind::Number(_) | ObjectKind::String(_) => "wrapper",
        ObjectKind::Symbol(_) | ObjectKind::BigInt(_) => "wrapper",
        ObjectKind::Date(_) => "date",
        ObjectKind::RegExp(_) => "regexp",
        ObjectKind::Arguments(_) => "arguments",
        ObjectKind::Map(_) => "map",
        ObjectKind::Set(_) => "set",
        ObjectKind::WeakMap(_) => "weakmap",
        ObjectKind::WeakSet(_) => "weakset",
        ObjectKind::WeakRef(_) => "weakref",
        ObjectKind::FinalizationRegistry(_) => "finalization registry",
        ObjectKind::Promise(_) => "promise",
        ObjectKind::Proxy(_) => "proxy",
        ObjectKind::ArrayBuffer(_) => "arraybuffer",
        ObjectKind::TypedArray(_) => "typed array",
        ObjectKind::DataView(_) => "dataview",
        ObjectKind::Coroutine(_) => "generator/async frame",
        ObjectKind::ForIn(_) => "for-in iterator",
        ObjectKind::Namespace(_) => "module namespace",
        ObjectKind::Slots(..) => "internal object",
        ObjectKind::Host(_) => "host object",
    }
}

/// A cell for [`Vm::cell_view`].
enum CellView<'a> {
    Borrowed(&'a Cell),
    Owned(Box<Cell>),
}

impl std::ops::Deref for CellView<'_> {
    type Target = Cell;
    fn deref(&self) -> &Cell {
        match self {
            CellView::Borrowed(c) => c,
            CellView::Owned(c) => c,
        }
    }
}
