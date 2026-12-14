//! Type canonicalization and subtyping (GC proposal,
//! [§3.2](https://webassembly.github.io/gc/core/valid/conventions.html#rolling-and-unrolling)).
//!
//! Types are equivalent *iso-recursively*: two recursion groups define the
//! same types if they are structurally equal, with references inside a
//! group compared by their position in it and references outside by the
//! identity of the referenced type. A thread-wide registry gives every
//! distinct type a *canonical id*: equivalent types of any modules get the
//! same id, so type equality across modules (imports, `call_indirect`,
//! casts) is an integer comparison, and subtyping walks the chain of
//! declared supertypes.
//!
//! Canonical types are stored with their type references replaced by
//! canonical ids ([`HeapType::Concrete`] then holds an id), as are the
//! types of runtime objects ([`crate::runtime`]).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::types::{
    CompositeType, FieldType, FuncType, HeapType, RefType, StorageType, SubType, ValType,
};

/// Marks a recursion-group-relative type reference in registry keys (a
/// bit of [`crate::types::TypeIdx`]'s 24).
const REC: u32 = 0x80_0000;

/// Most canonical ids (and module type indices) supported.
pub const MAX_ID: u32 = REC - 1;

/// The kind of a composite type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A function type.
    Func,
    /// A struct type.
    Struct,
    /// An array type.
    Array,
}

/// The memory layout of objects of a struct or array type: fields (or
/// elements) are stored in 64-bit slots (`v128`: two), packed fields
/// zero-extended.
#[derive(Debug)]
pub struct Layout {
    /// Canonical id of the type.
    pub id: u32,
    /// Struct or array.
    pub kind: Kind,
    /// Field types (one for arrays: the element type), canonical.
    pub fields: Box<[FieldType]>,
    /// Slot of each field (structs).
    pub offsets: Box<[u32]>,
    /// Slots of a struct; of one element of an array.
    pub slots: u32,
    /// Slots holding references (structs).
    pub ref_slots: Box<[u32]>,
    /// The elements are references (arrays).
    pub elem_ref: bool,
}

struct Entry {
    sub: SubType,
    depth: u32,
    layout: Option<Rc<Layout>>,
}

#[derive(Default)]
struct Registry {
    groups: HashMap<Vec<SubType>, u32>,
    types: Vec<Entry>,
}

thread_local! {
    static REG: RefCell<Registry> = RefCell::new(Registry::default());
}

/// Maps the type references of `t` with `f`.
fn map_val(t: ValType, f: &dyn Fn(u32) -> u32) -> ValType {
    match t {
        ValType::Ref(RefType {
            nullable,
            heap: HeapType::Concrete(i),
        }) => ValType::Ref(RefType {
            nullable,
            heap: HeapType::concrete(f(i.get())),
        }),
        t => t,
    }
}

fn map_sub(s: &SubType, f: &dyn Fn(u32) -> u32) -> SubType {
    let mut s = s.clone();
    s.supertype = s.supertype.map(f);
    s.for_each_type(&mut |t| *t = map_val(*t, f));
    s
}

/// Registers the recursion group `group` (the definitions of module types
/// `start..start + group.len()`; references to earlier types of the module
/// are mapped through `canon`) and returns the canonical id of its first
/// type (the others follow). Type references must be valid (smaller than
/// the end of the group). With `start == u32::MAX` and no `canon`, the
/// group's references are canonical ids already.
pub fn register_group(group: &[SubType], start: u32, canon: &[u32]) -> u32 {
    let to_key = |i: u32| {
        if i >= start {
            REC | (i - start)
        } else {
            canon.get(i as usize).copied().unwrap_or(i)
        }
    };
    let key: Vec<SubType> = group.iter().map(|s| map_sub(s, &to_key)).collect();
    REG.with(|r| {
        let mut r = r.borrow_mut();
        if let Some(&base) = r.groups.get(&key) {
            return base;
        }
        let base = r.types.len() as u32;
        let from_key = |i: u32| if i & REC != 0 { base + (i & !REC) } else { i };
        for k in &key {
            let sub = map_sub(k, &from_key);
            let depth = sub
                .supertype
                .map_or(0, |s| r.types.get(s as usize).map_or(0, |e| e.depth + 1));
            let id = r.types.len() as u32;
            let layout = layout_of(id, &sub);
            r.types.push(Entry { sub, depth, layout });
        }
        r.groups.insert(key, base);
        base
    })
}

fn layout_of(id: u32, sub: &SubType) -> Option<Rc<Layout>> {
    let (kind, fields): (Kind, Box<[FieldType]>) = match &sub.composite {
        CompositeType::Func(_) => return None,
        CompositeType::Struct(f) => (Kind::Struct, f.clone()),
        CompositeType::Array(f) => (Kind::Array, Box::new([*f])),
    };
    let mut offsets = Vec::with_capacity(fields.len());
    let mut refs = Vec::new();
    let mut slot = 0;
    for f in fields.iter() {
        offsets.push(slot);
        if f.storage.unpacked().is_ref() {
            refs.push(slot);
        }
        slot += f.storage.slots();
    }
    let elem_ref = kind == Kind::Array && fields[0].storage.unpacked().is_ref();
    Some(Rc::new(Layout {
        id,
        kind,
        fields,
        offsets: offsets.into(),
        slots: slot,
        ref_slots: if kind == Kind::Struct {
            refs.into()
        } else {
            Box::new([])
        },
        elem_ref,
    }))
}

/// The definition of canonical type `id` (references canonical).
pub fn sub_type(id: u32) -> SubType {
    REG.with(|r| r.borrow().types[id as usize].sub.clone())
}

/// The kind of canonical type `id`.
pub fn kind(id: u32) -> Kind {
    REG.with(|r| match r.borrow().types[id as usize].sub.composite {
        CompositeType::Func(_) => Kind::Func,
        CompositeType::Struct(_) => Kind::Struct,
        CompositeType::Array(_) => Kind::Array,
    })
}

/// The function type of canonical type `id` (empty if it is not one).
pub fn func_type(id: u32) -> FuncType {
    REG.with(|r| {
        r.borrow().types[id as usize]
            .sub
            .func()
            .cloned()
            .unwrap_or_default()
    })
}

/// The object layout of canonical struct or array type `id`.
pub fn layout(id: u32) -> Option<Rc<Layout>> {
    REG.with(|r| r.borrow().types[id as usize].layout.clone())
}

/// Whether canonical type `a` is a subtype of `b` (declared supertypes,
/// transitively).
pub fn type_sub(a: u32, b: u32) -> bool {
    if a == b {
        return true;
    }
    REG.with(|r| {
        let r = r.borrow();
        let tb = &r.types[b as usize];
        let mut cur = a;
        loop {
            let e = &r.types[cur as usize];
            if e.depth <= tb.depth {
                return cur == b;
            }
            match e.sub.supertype {
                Some(s) => cur = s,
                None => return false,
            }
        }
    })
}

/// The top type of a canonical heap type's hierarchy.
pub fn top(h: HeapType) -> HeapType {
    match h {
        HeapType::Bot => HeapType::Bot,
        HeapType::Func | HeapType::NoFunc => HeapType::Func,
        HeapType::Extern | HeapType::NoExtern => HeapType::Extern,
        HeapType::Exn | HeapType::NoExn => HeapType::Exn,
        HeapType::Concrete(i) => {
            if kind(i.get()) == Kind::Func {
                HeapType::Func
            } else {
                HeapType::Any
            }
        }
        _ => HeapType::Any,
    }
}

/// The bottom type of a canonical heap type's hierarchy.
pub fn bottom(h: HeapType) -> HeapType {
    match top(h) {
        HeapType::Bot => HeapType::Bot,
        HeapType::Func => HeapType::NoFunc,
        HeapType::Extern => HeapType::NoExtern,
        HeapType::Exn => HeapType::NoExn,
        _ => HeapType::None,
    }
}

/// Heap subtyping of canonical heap types.
pub fn heap_sub(a: HeapType, b: HeapType) -> bool {
    use HeapType::*;
    if a == b || a == Bot {
        return true;
    }
    match (a, b) {
        (Concrete(x), Concrete(y)) => type_sub(x.get(), y.get()),
        (Concrete(x), _) => match kind(x.get()) {
            Kind::Func => b == Func,
            Kind::Struct => matches!(b, Struct | Eq | Any),
            Kind::Array => matches!(b, Array | Eq | Any),
        },
        (None, Concrete(y)) => kind(y.get()) != Kind::Func,
        (NoFunc, Concrete(y)) => kind(y.get()) == Kind::Func,
        (_, Concrete(_)) => false,
        (NoFunc, Func) | (NoExtern, Extern) | (NoExn, Exn) => true,
        (None, Any | Eq | I31 | Struct | Array) => true,
        (I31 | Struct | Array, Eq | Any) => true,
        (Eq, Any) => true,
        _ => false,
    }
}

/// Reference subtyping of canonical reference types.
pub fn ref_sub(a: RefType, b: RefType) -> bool {
    (!a.nullable || b.nullable) && heap_sub(a.heap, b.heap)
}

/// Value subtyping of canonical value types.
pub fn val_sub(a: ValType, b: ValType) -> bool {
    match (a, b) {
        (ValType::Ref(x), ValType::Ref(y)) => ref_sub(x, y),
        _ => a == b,
    }
}

/// Field subtyping: mutable fields are invariant.
pub fn field_sub(a: FieldType, b: FieldType) -> bool {
    if a.mutable != b.mutable {
        return false;
    }
    match (a.storage, b.storage) {
        (StorageType::Val(x), StorageType::Val(y)) => {
            if a.mutable {
                x == y
            } else {
                val_sub(x, y)
            }
        }
        (x, y) => x == y,
    }
}

/// Whether composite type `a` matches `b` (structural subtyping of
/// canonical composite types).
pub fn composite_sub(a: &CompositeType, b: &CompositeType) -> bool {
    match (a, b) {
        (CompositeType::Func(x), CompositeType::Func(y)) => {
            x.params.len() == y.params.len()
                && x.results.len() == y.results.len()
                && x.params
                    .iter()
                    .zip(y.params.iter())
                    .all(|(p, q)| val_sub(*q, *p))
                && x.results
                    .iter()
                    .zip(y.results.iter())
                    .all(|(p, q)| val_sub(*p, *q))
        }
        (CompositeType::Struct(x), CompositeType::Struct(y)) => {
            x.len() >= y.len() && x.iter().zip(y.iter()).all(|(p, q)| field_sub(*p, *q))
        }
        (CompositeType::Array(x), CompositeType::Array(y)) => field_sub(*x, *y),
        _ => false,
    }
}

/// `t` with the type indices of a module mapped to canonical ids.
pub fn canon_val(t: ValType, canon: &[u32]) -> ValType {
    map_val(t, &|i| {
        canon
            .get(i as usize)
            .copied()
            .unwrap_or(crate::types::MAX_TYPE_IDX)
    })
}

/// A heap type of a module with its type index mapped to a canonical id.
pub fn canon_heap(h: HeapType, canon: &[u32]) -> HeapType {
    match h {
        HeapType::Concrete(i) => HeapType::concrete(
            canon
                .get(i.get() as usize)
                .copied()
                .unwrap_or(crate::types::MAX_TYPE_IDX),
        ),
        h => h,
    }
}

/// A function type of a module with its type indices mapped.
pub fn canon_func(t: &FuncType, canon: &[u32]) -> FuncType {
    FuncType {
        params: t.params.iter().map(|p| canon_val(*p, canon)).collect(),
        results: t.results.iter().map(|p| canon_val(*p, canon)).collect(),
    }
}
