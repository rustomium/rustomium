//! Memory report of an agent: what its heap cells, strings, code and
//! shapes hold, by kind ([`Vm::memory_report`]).
//!
//! The figures are estimates computed from container capacities and type
//! sizes (allocator overhead is approximated with a fixed per-allocation
//! cost), meant to tell which part of a page's script memory dominates, not
//! to match the process's private bytes exactly. Shared allocations
//! (strings, code blocks, syntax trees, source texts) are counted once.

use std::collections::{BTreeMap, HashSet};
use std::mem::size_of;
use std::rc::Rc;

use oxide_js_bytecode::code::{CodeBlock, Constant};

use crate::heap::{Cell, EnvKind};
use crate::object::ObjectKind;
use crate::value::{JsStr, Value};
use crate::vm::Vm;

/// Allocator overhead assumed per out-of-line allocation.
const ALLOC_OVERHEAD: usize = 16;

/// Count and estimated bytes of one category.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemCount {
    /// Number of items.
    pub count: usize,
    /// Estimated bytes.
    pub bytes: usize,
}

impl MemCount {
    fn add(&mut self, bytes: usize) {
        self.count += 1;
        self.bytes += bytes;
    }
}

/// See the module documentation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryReport {
    /// Live heap cells.
    pub cells: usize,
    /// Slots of the cell table (live and free).
    pub slots: usize,
    /// Bytes of the cell table (one slot per cell) and its side tables.
    pub table_bytes: usize,
    /// Out-of-line bytes owned by cells, by object kind (`env` for
    /// environments); the cells' slots themselves are in `table_bytes`.
    pub kinds: BTreeMap<&'static str, MemCount>,
    /// Strings reachable from cells, code constants and shapes (each
    /// counted once).
    pub strings: MemCount,
    /// Code blocks reachable from functions (instructions, constants,
    /// inline caches; each counted once).
    pub code: MemCount,
    /// Syntax trees kept for lazily compiled functions.
    pub syntax_trees: MemCount,
    /// Source texts referenced by code.
    pub sources: MemCount,
    /// The shape table.
    pub shapes: MemCount,
    /// The value stack, frames and root stacks.
    pub stacks: usize,
    /// The compiled code cache: its entries (`count`), and the bytes of
    /// code, syntax trees, source texts and strings that only the cache
    /// keeps alive (`bytes`; already included in `code`, `syntax_trees`,
    /// `sources` and `strings`, not added again by [`MemoryReport::total`]).
    pub code_cache: MemCount,
}

impl MemoryReport {
    /// Total estimated bytes.
    pub fn total(&self) -> usize {
        self.table_bytes
            + self.kinds.values().map(|k| k.bytes).sum::<usize>()
            + self.strings.bytes
            + self.code.bytes
            + self.syntax_trees.bytes
            + self.sources.bytes
            + self.shapes.bytes
            + self.stacks
    }
}

#[derive(Default)]
struct Walk {
    strings: HashSet<usize>,
    string_bytes: MemCount,
    code: HashSet<usize>,
    code_bytes: MemCount,
    units: HashSet<usize>,
    unit_bytes: MemCount,
    sources: HashSet<usize>,
    source_bytes: MemCount,
}

/// Estimated bytes of the code blocks `codes` and what they reach:
/// (code blocks with their constants' strings, syntax trees, source texts),
/// each shared allocation counted once.
pub(crate) fn code_bytes<'a>(
    codes: impl Iterator<Item = &'a Rc<CodeBlock>>,
) -> (usize, usize, usize) {
    let mut w = Walk::default();
    for c in codes {
        w.code(c);
    }
    (
        w.code_bytes.bytes + w.string_bytes.bytes,
        w.unit_bytes.bytes,
        w.source_bytes.bytes,
    )
}

impl Walk {
    /// Bytes counted so far.
    fn retained_bytes(&self) -> usize {
        self.string_bytes.bytes
            + self.code_bytes.bytes
            + self.unit_bytes.bytes
            + self.source_bytes.bytes
    }

    fn string(&mut self, s: &JsStr) {
        if self.strings.insert(s.identity()) {
            self.string_bytes.add(s.heap_bytes());
            // A slice keeps its parent's buffer alive.
            if let Some(p) = s.slice_parent() {
                self.string(p);
            }
        }
    }

    fn value(&mut self, v: &Value) {
        if let Value::String(s) = v {
            self.string(s);
        }
    }

    fn code(&mut self, code: &Rc<CodeBlock>) {
        // Iterative: nested functions are constants of their parents.
        let mut stack = vec![code.clone()];
        while let Some(c) = stack.pop() {
            if !self.code.insert(Rc::as_ptr(&c) as usize) {
                continue;
            }
            self.code_bytes
                .add(size_of::<CodeBlock>() + ALLOC_OVERHEAD + c.heap_bytes());
            if self
                .sources
                .insert(Rc::as_ptr(&c.source).cast::<u8>() as usize)
            {
                self.source_bytes.add(c.source.len() + ALLOC_OVERHEAD);
            }
            if let Some((unit, bytes, compiled)) = c.lazy_unit() {
                if self.units.insert(unit) {
                    self.unit_bytes.add(bytes);
                }
                if let Some(body) = compiled {
                    stack.push(body);
                }
            }
            for k in &c.consts {
                match k {
                    Constant::String(s) => self.string(s),
                    Constant::Function(f) => stack.push(f.clone()),
                    Constant::Template { raw, cooked, .. } => {
                        raw.iter().for_each(|s| self.string(s));
                        cooked.iter().flatten().for_each(|s| self.string(s));
                    }
                    Constant::RegExp { pattern, flags } => {
                        self.string(pattern);
                        self.string(flags);
                    }
                    _ => {}
                }
            }
        }
    }
}

fn kind_name(kind: &ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Ordinary => "ordinary",
        ObjectKind::Array { .. } => "array",
        ObjectKind::Function(_) => "function",
        ObjectKind::Native(_) => "native-function",
        ObjectKind::Bound(_) => "bound-function",
        ObjectKind::Error(_) => "error",
        ObjectKind::Boolean(_)
        | ObjectKind::Number(_)
        | ObjectKind::String(_)
        | ObjectKind::Symbol(_)
        | ObjectKind::BigInt(_) => "primitive-wrapper",
        ObjectKind::Date(_) => "date",
        ObjectKind::RegExp(_) => "regexp",
        ObjectKind::Arguments(_) => "arguments",
        ObjectKind::Map(_) | ObjectKind::Set(_) => "map-set",
        ObjectKind::WeakMap(_) | ObjectKind::WeakSet(_) => "weak-map-set",
        ObjectKind::WeakRef(_) | ObjectKind::FinalizationRegistry(..) => "weak-ref",
        ObjectKind::Promise(_) => "promise",
        ObjectKind::Proxy(_) => "proxy",
        ObjectKind::ArrayBuffer(_) => "array-buffer",
        ObjectKind::TypedArray(_) | ObjectKind::DataView(_) => "typed-array",
        ObjectKind::Coroutine(_) => "generator-async",
        ObjectKind::ForIn(_) => "for-in",
        ObjectKind::Namespace(_) => "module-namespace",
        ObjectKind::Slots(..) => "slots",
        ObjectKind::Host(_) => "host",
    }
}

/// Out-of-line bytes of an object's kind payload.
fn kind_bytes(kind: &ObjectKind, w: &mut Walk) -> usize {
    let boxed = |n: usize| n + ALLOC_OVERHEAD;
    match kind {
        ObjectKind::Function(f) => {
            w.code(&f.code);
            boxed(size_of_val(&**f))
        }
        ObjectKind::Native(n) => {
            n.slots.iter().for_each(|v| w.value(v));
            boxed(size_of_val(&**n)) + n.slots.capacity() * size_of::<Value>()
        }
        ObjectKind::Bound(b) => boxed(size_of_val(&**b)) + b.args.capacity() * size_of::<Value>(),
        ObjectKind::Error(Some(e)) => {
            let mut n = boxed(size_of_val(&**e))
                + e.frames.len() * size_of::<crate::stack::StackFrameInfo>();
            for f in e.frames.iter() {
                w.code(&f.code);
                w.string(&f.name);
            }
            if let Some(s) = &e.formatted {
                w.string(s);
            }
            n += ALLOC_OVERHEAD;
            n
        }
        ObjectKind::String(s) => {
            w.string(s);
            0
        }
        ObjectKind::RegExp(r) => {
            w.string(&r.source);
            w.string(&r.flags);
            boxed(size_of_val(&**r)) + r.matcher.as_ref().map_or(0, |_| 256)
        }
        ObjectKind::Arguments(Some(a)) => {
            // The map is shared with the code until an argument is unmapped.
            let own = std::rc::Rc::strong_count(&a.map) == 1;
            boxed(size_of_val(&**a)) + if own { a.map.len() * 4 } else { 0 }
        }
        ObjectKind::Map(m)
        | ObjectKind::Set(m)
        | ObjectKind::WeakMap(m)
        | ObjectKind::WeakSet(m) => {
            for (k, v) in m.entries.iter().flatten() {
                w.value(k);
                w.value(v);
            }
            boxed(size_of_val(&**m))
                + m.entries.capacity() * size_of::<Option<(Value, Value)>>()
                + crate::shape::hash_bytes(
                    m.index.capacity(),
                    size_of::<(crate::object::MapKey, usize)>(),
                )
        }
        ObjectKind::FinalizationRegistry(r) => {
            ALLOC_OVERHEAD
                + size_of_val(&**r)
                + r.cells.capacity() * size_of::<crate::object::FinalizationCell>()
        }
        ObjectKind::Promise(p) => boxed(size_of_val(&**p)) + p.reactions.capacity() * 64,
        ObjectKind::Proxy(p) => boxed(size_of_val(&**p)),
        ObjectKind::ArrayBuffer(b) => {
            boxed(size_of_val(&**b)) + b.bytes.as_ref().map_or(0, Vec::capacity)
        }
        ObjectKind::TypedArray(t) => boxed(size_of_val(&**t)),
        ObjectKind::DataView(d) => boxed(size_of_val(&**d)),
        ObjectKind::Coroutine(c) => {
            let frame = c.frame.as_ref().map_or(0, |f| {
                w.code(&f.code);
                f.regs.iter().chain(&f.args).for_each(|v| w.value(v));
                boxed(size_of_val(&**f))
                    + (f.regs.capacity() + f.args.capacity()) * size_of::<Value>()
            });
            boxed(size_of_val(&**c)) + frame + c.queue.capacity() * 64
        }
        ObjectKind::ForIn(f) => {
            boxed(size_of_val(&**f))
                + f.keys.capacity() * size_of::<Value>()
                + crate::shape::hash_bytes(f.visited.capacity(), size_of::<crate::object::MapKey>())
        }
        ObjectKind::Namespace(n) => boxed(size_of_val(&**n)) + n.exports.capacity() * 8,
        ObjectKind::Slots(_, v) => {
            v.iter().for_each(|x| w.value(x));
            boxed(size_of::<Vec<Value>>()) + v.capacity() * size_of::<Value>()
        }
        ObjectKind::WeakRef(_) => boxed(size_of::<Value>()),
        ObjectKind::Host(h) => {
            h.slots.iter().for_each(|v| w.value(v));
            boxed(size_of_val(&**h))
                + h.slots.capacity() * size_of::<Value>()
                + h.payload.as_ref().map_or(0, |p| boxed(size_of_val(&**p)))
        }
        ObjectKind::Ordinary
        | ObjectKind::Array { .. }
        | ObjectKind::Error(None)
        | ObjectKind::Boolean(_)
        | ObjectKind::Number(_)
        | ObjectKind::Symbol(_)
        | ObjectKind::BigInt(_)
        | ObjectKind::Date(_)
        | ObjectKind::Arguments(None) => 0,
    }
}

impl Vm {
    /// Estimates what the agent's memory holds, by kind (see
    /// [`MemoryReport`]). Walks the whole heap: meant for diagnostics, not
    /// for hot paths.
    pub fn memory_report(&self) -> MemoryReport {
        let mut r = MemoryReport {
            cells: self.heap.stats().live,
            slots: self.heap.slot_count(),
            table_bytes: self.heap.table_bytes(),
            ..MemoryReport::default()
        };
        let mut w = Walk::default();
        for (_, cell) in self.heap.cells() {
            match cell {
                Cell::Env(e) => {
                    let bytes = match &e.kind {
                        EnvKind::Decl(d) => {
                            // Strings: counted with the primitive table.
                            d.slots.capacity() * size_of::<crate::value::RawValue>()
                                + d.dynamic.capacity() * size_of::<crate::heap::DynBinding>()
                                + d.imports.capacity() * 16
                        }
                        EnvKind::Object(_) | EnvKind::Global(_) => 0,
                    };
                    r.kinds.entry("env").or_default().add(bytes);
                }
                Cell::Object(o) => {
                    // Slot and element strings: counted with the primitive table.
                    o.props.for_each_dict_key(|s| w.string(s));
                    let mut bytes = o.props.heap_bytes()
                        + o.privates.capacity() * 48
                        + kind_bytes(&o.kind, &mut w);
                    if o.props.is_dict() {
                        bytes += ALLOC_OVERHEAD;
                    }
                    r.kinds.entry(kind_name(&o.kind)).or_default().add(bytes);
                }
            }
        }
        self.shapes.prims.for_each_string(|s| w.string(s));
        let before = w.retained_bytes();
        for (_, code) in self.code_cache.entries() {
            w.code(code);
        }
        r.code_cache = MemCount {
            count: self.code_cache.len(),
            bytes: w.retained_bytes() - before,
        };
        r.strings = w.string_bytes;
        r.code = w.code_bytes;
        r.syntax_trees = w.unit_bytes;
        r.sources = w.source_bytes;
        r.shapes = MemCount {
            count: self.shapes.len(),
            bytes: self.shapes.heap_bytes(),
        };
        r.stacks = self.stack.capacity() * size_of::<crate::value::RawValue>()
            + self.shapes.prims.table_bytes()
            + self.frames.capacity() * size_of::<crate::interp::ActiveFrame>()
            + self.roots.len() * size_of::<Value>();
        r
    }
}
