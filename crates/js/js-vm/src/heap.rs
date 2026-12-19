//! Heap cells (objects and environments) and their tracing.

use crate::value::Raw;
use std::rc::Rc;

use oxide_js_bytecode::code::ScopeInfo;
use oxide_js_gc::{Trace, Tracer};

use crate::interp::{ActiveFrame, Frame};
use crate::object::{JsObject, ObjectKind, PrivateElement};
use crate::value::{EnvRef, JsStr, ObjRef, RawValue, Value};

/// A binding added at runtime by sloppy direct eval.
#[derive(Debug, Clone)]
pub struct DynBinding {
    /// Name.
    pub name: JsStr,
    /// Value.
    pub value: Value,
}

/// A declarative environment record.
#[derive(Debug)]
pub struct DeclEnv {
    /// Layout.
    pub scope: Rc<ScopeInfo>,
    /// Slot values (raw: strings, symbols and BigInts are entries of the
    /// VM's primitive table; stores go through `crate::vm::Vm::env_slot_set_raw`).
    pub slots: Vec<RawValue>,
    /// Bindings added by sloppy direct eval (deletable).
    pub dynamic: Vec<DynBinding>,
    /// Module environments: import links per slot.
    pub imports: Vec<Option<(EnvRef, u32)>>,
}

/// Environment record kinds ([§9.1](https://tc39.es/ecma262/#sec-environment-records)).
///
/// The layout is defined (`repr(u8)`) for the baseline JIT, which reads
/// declarative environments in place (see [`crate::jit::JitIcLayout`]).
#[derive(Debug)]
#[repr(u8)]
pub enum EnvKind {
    /// Declarative (function, block, module, eval…).
    Decl(DeclEnv) = 0,
    /// Object environment (`with`).
    Object(ObjRef),
    /// The realm's global environment.
    Global(u32),
}

/// An environment record.
#[derive(Debug)]
pub struct Env {
    /// `[[OuterEnv]]`.
    pub parent: Option<EnvRef>,
    /// Kind.
    pub kind: EnvKind,
}

/// A heap cell.
///
/// The layout is defined (`repr(u8)`: a tag byte, then the payload) for the
/// baseline JIT, which reads objects in place (see [`crate::jit::JitLayout`]).
#[derive(Debug)]
#[repr(u8)]
pub enum Cell {
    /// An object.
    Object(JsObject) = 0,
    /// An environment.
    Env(Env) = 1,
}

pub(crate) fn trace_value(v: &Value, t: &mut Tracer) {
    if let Value::Object(o) = v {
        t.mark(o.0);
    }
}

/// Traces a raw value held by a root (the primitive table marks the roots'
/// entries itself).
pub(crate) fn trace_raw(v: &RawValue, t: &mut Tracer) {
    if let Some(o) = v.as_object() {
        t.mark(o.0);
    }
}

/// Traces a raw value held by a cell: objects are marked, primitive table
/// entries recorded in the tracer's owner-defined marks
/// ([`Tracer::mark_aux`]; see `Prims::finish_collection`).
#[inline]
pub(crate) fn trace_raw_cell(v: &RawValue, t: &mut Tracer) {
    match v.unpack() {
        Raw::Object(o) => t.mark(o.0),
        Raw::String(p) | Raw::Symbol(p) | Raw::BigInt(p) => t.mark_aux(p.0),
        _ => {}
    }
}

fn trace_obj(o: &Option<ObjRef>, t: &mut Tracer) {
    if let Some(o) = o {
        t.mark(o.0);
    }
}

pub(crate) fn trace_active_frame(f: &ActiveFrame, t: &mut Tracer) {
    t.refer(REFER_REALM, f.realm);
    trace_raw(&f.this, t);
    trace_raw(&f.new_target, t);
    trace_obj(&f.func, t);
    t.mark(f.env.0);
}

/// [`Tracer::refer`] kind of a realm id (a cell that runs or belongs to a
/// realm keeps it alive, see [`crate::vm::Vm::detach_realm`]).
pub(crate) const REFER_REALM: u8 = 0;
/// [`Tracer::refer`] kind of a module record index.
pub(crate) const REFER_MODULE: u8 = 1;

pub(crate) fn trace_frame(f: &Frame, t: &mut Tracer) {
    t.refer(REFER_REALM, f.realm);
    trace_value(&f.acc, t);
    for v in &f.regs {
        trace_value(v, t);
    }
    for v in &f.args {
        trace_value(v, t);
    }
    trace_value(&f.this, t);
    trace_value(&f.new_target, t);
    trace_obj(&f.func, t);
    t.mark(f.env.0);
}

impl Trace for Cell {
    fn trace_compact(words: &[u64], t: &mut Tracer) {
        crate::compact::trace_compact_words(words, t);
    }

    fn rescan_always(&self) -> bool {
        match self {
            Cell::Object(o) => match &o.kind {
                ObjectKind::Host(h) => h.payload.as_ref().is_some_and(|p| p.rescan_always()),
                _ => false,
            },
            Cell::Env(_) => false,
        }
    }

    fn minor_root(&self) -> bool {
        // A wrapper of an embedder object (e.g. a DOM node) stays alive as
        // long as that object is reachable, which only a full collection
        // decides (`GcHooks::trace_external`).
        match self {
            Cell::Object(o) => matches!(&o.kind, ObjectKind::Host(h) if h.external.is_some()),
            Cell::Env(_) => false,
        }
    }

    fn minor_root_candidate(&self) -> bool {
        // Host objects get their external id after allocation.
        matches!(self, Cell::Object(o) if matches!(o.kind, ObjectKind::Host(_)))
    }

    #[inline]
    fn prefetch(&self) {
        match self {
            Cell::Object(o) => o.props.prefetch(),
            Cell::Env(e) => {
                if let EnvKind::Decl(d) = &e.kind
                    && !d.slots.is_empty()
                {
                    oxide_js_gc::prefetch(d.slots.as_ptr());
                }
            }
        }
    }

    fn trace(&self, t: &mut Tracer) {
        match self {
            Cell::Env(e) => {
                if let Some(p) = e.parent {
                    t.mark(p.0);
                }
                match &e.kind {
                    EnvKind::Decl(d) => {
                        for v in &d.slots {
                            trace_raw_cell(v, t);
                        }
                        for b in &d.dynamic {
                            trace_value(&b.value, t);
                        }
                        for (env, _) in d.imports.iter().flatten() {
                            t.mark(env.0);
                        }
                    }
                    EnvKind::Object(o) => t.mark(o.0),
                    EnvKind::Global(r) => t.refer(REFER_REALM, *r),
                }
            }
            Cell::Object(o) => {
                trace_obj(&o.proto, t);
                o.props.trace(t);
                for (_, p) in &o.privates {
                    trace_private(p, t);
                }
                match &o.kind {
                    ObjectKind::Ordinary
                    | ObjectKind::Array { .. }
                    | ObjectKind::Error(_)
                    | ObjectKind::Boolean(_)
                    | ObjectKind::Number(_)
                    | ObjectKind::String(_)
                    | ObjectKind::Symbol(_)
                    | ObjectKind::BigInt(_)
                    | ObjectKind::Date(_)
                    | ObjectKind::RegExp(_) => {}
                    ObjectKind::Function(f) => {
                        t.refer(REFER_REALM, f.realm);
                        t.mark(f.env.0);
                        trace_obj(&f.home, t);
                        if let Some(c) = &f.class {
                            trace_obj(&c.fields, t);
                            for (_, p) in &c.private_methods {
                                trace_private(p, t);
                            }
                        }
                    }
                    ObjectKind::Native(n) => {
                        t.refer(REFER_REALM, n.realm);
                        for v in &n.slots {
                            trace_value(v, t);
                        }
                    }
                    ObjectKind::Bound(b) => {
                        t.mark(b.target.0);
                        trace_value(&b.this, t);
                        for v in &b.args {
                            trace_value(v, t);
                        }
                    }
                    ObjectKind::Arguments(a) => {
                        if let Some(a) = a {
                            t.mark(a.env.0);
                        }
                    }
                    ObjectKind::Map(m) | ObjectKind::Set(m) => {
                        for (k, v) in m.entries.iter().flatten() {
                            trace_value(k, t);
                            trace_value(v, t);
                        }
                    }
                    // Ephemeron tables: an entry's value is reachable only
                    // while its key is (`Vm::collect_garbage` marks live
                    // entries to a fix-point and drops dead ones).
                    ObjectKind::WeakMap(_) | ObjectKind::WeakSet(_) => t.weak_container(),
                    // Weak references: the target (and a registry's
                    // unregister tokens) are not marked; the collector
                    // clears them once they die (`Vm::collect_garbage`).
                    // Symbols are not heap cells.
                    ObjectKind::WeakRef(v) => {
                        if let Value::Object(_) = **v {
                            t.weak_container();
                        }
                    }
                    ObjectKind::FinalizationRegistry(r) => {
                        trace_value(&r.callback, t);
                        let mut weak = false;
                        for c in &r.cells {
                            trace_value(&c.held, t);
                            weak |= matches!(c.target, Value::Object(_))
                                || matches!(c.token, Value::Object(_));
                        }
                        if weak {
                            t.weak_container();
                        }
                    }
                    ObjectKind::Promise(p) => {
                        match &p.state {
                            crate::object::PromiseState::Fulfilled(v)
                            | crate::object::PromiseState::Rejected(v) => trace_value(v, t),
                            crate::object::PromiseState::Pending => {}
                        }
                        for r in &p.reactions {
                            trace_value(&r.context, t);
                            if let Some((a, b, c)) = &r.capability {
                                trace_value(a, t);
                                trace_value(b, t);
                                trace_value(c, t);
                            }
                            if let Some(h) = &r.handler {
                                trace_value(h, t);
                            }
                        }
                    }
                    ObjectKind::Proxy(p) => {
                        trace_obj(&p.target, t);
                        trace_obj(&p.handler, t);
                    }
                    ObjectKind::ArrayBuffer(b) => trace_value(&b.detach_key, t),
                    ObjectKind::TypedArray(ta) => t.mark(ta.buffer.0),
                    ObjectKind::DataView(dv) => t.mark(dv.buffer.0),
                    ObjectKind::Coroutine(c) => {
                        if let Some(f) = &c.frame {
                            trace_frame(f, t);
                        }
                        if let Some((a, b, c)) = &c.capability {
                            trace_value(a, t);
                            trace_value(b, t);
                            trace_value(c, t);
                        }
                        for r in &c.queue {
                            trace_value(&r.value, t);
                            trace_value(&r.capability.0, t);
                            trace_value(&r.capability.1, t);
                            trace_value(&r.capability.2, t);
                        }
                    }
                    ObjectKind::ForIn(f) => {
                        trace_obj(&f.object, t);
                    }
                    ObjectKind::Namespace(n) => t.refer(REFER_MODULE, n.module),
                    ObjectKind::Slots(_, vs) => {
                        for v in vs {
                            trace_value(v, t);
                        }
                    }
                    ObjectKind::Host(h) => {
                        for v in &h.slots {
                            trace_value(v, t);
                        }
                        if let Some(p) = &h.payload {
                            p.trace(&mut |v| trace_value(v, t));
                            p.externals(&mut |e| t.external(e));
                        }
                        if let Some(e) = h.external {
                            t.external(e);
                        }
                    }
                }
            }
        }
    }
}

fn trace_private(p: &PrivateElement, t: &mut Tracer) {
    match p {
        PrivateElement::Field(v) => trace_value(v, t),
        PrivateElement::Method(m) => t.mark(m.0),
        PrivateElement::Accessor(g, s) => {
            trace_obj(g, t);
            trace_obj(s, t);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::object::{JsObject, ObjectKind};

    /// Every cell of the heap's slot table has this size, live or free, so
    /// it is most of a big page's script memory: keep rare data out of line.
    /// The sizes are pinned (not bounded) so that a change in either
    /// direction is noticed and recorded (docs/design-nursery.md §10.3, §12).
    #[test]
    fn cells_stay_small() {
        let kind = std::mem::size_of::<ObjectKind>();
        let object = std::mem::size_of::<JsObject>();
        let size = std::mem::size_of::<super::Cell>();
        eprintln!("ObjectKind: {kind} bytes, JsObject: {object} bytes, Cell: {size} bytes");
        // A tag byte, a `u32` and one word: the wide payloads (`Slots`'
        // vector, `WeakRef`'s 16-byte value) are boxed.
        assert_eq!(kind, 16, "ObjectKind is {kind} bytes");
        // 128 bytes before the named slots moved into the cell (six 8-byte
        // words in place of a 24-byte vector header: +32), 160 with them,
        // 144 since `ObjectKind` is 16 bytes instead of 32.
        assert_eq!(size, 144, "Cell is {size} bytes");
    }

    /// The slot of the cell table (the cell plus the slot's generation and
    /// tag): what one cell of any kind costs.
    #[test]
    fn table_slot_size() {
        let mut heap = oxide_js_gc::Heap::<super::Cell>::new();
        let _h = heap.alloc(super::Cell::Object(JsObject::new(
            None,
            ObjectKind::Ordinary,
        )));
        let stride = heap.raw_layout().expect("a live cell").stride;
        eprintln!("table slot: {stride} bytes");
        assert_eq!(stride, 160, "a table slot is {stride} bytes");
    }
}
