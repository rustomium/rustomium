//! Property guards: cheap checks that a built-in object still has the
//! properties it was created with, for the built-ins' fast paths.
//!
//! A fast path may skip spec steps whose only effect is to look up a
//! built-in property (`RegExp.prototype.exec`, the flag getters,
//! `@@species`…) when that lookup would provably find the original
//! built-in. A [`PropGuard`] records, when a realm is set up, the slots of
//! the watched keys of one object; [`Vm::guard_intact`] then compares the
//! object's current slots with them. In shaped mode it caches the slot
//! index of every key for the object's shape, so the check is a shape
//! comparison plus one identity comparison per key, with no hashing and
//! no write barrier (every way of changing a property either changes the
//! shape — adding, deleting, reconfiguring — or the slot value, which the
//! comparison sees). Objects in dictionary mode never pass.
//!
//! The recorded values are traced by the GC, so an identity comparison
//! can never be fooled by a reused handle.

use oxide_js_gc::Tracer;

use crate::shape::{PropertyMap, ShapeId, Slot, attrs};
use crate::value::{ObjRef, PropertyKey, Value};
use crate::vm::Vm;

/// Guard of `RegExp.prototype` (exec, flag getters, symbol methods,
/// constructor).
pub const REGEXP_PROTO: usize = 0;
/// Guard of `%RegExp%` (`@@species`).
pub const REGEXP_CTOR: usize = 1;
/// Guard of `Array.prototype` (`constructor`).
pub const ARRAY_PROTO: usize = 2;
/// Guard of `%Array%` (`@@species`).
pub const ARRAY_CTOR: usize = 3;
/// Guard of `%TypedArray.prototype%` (the `length` getter).
pub const TYPED_ARRAY_PROTO: usize = 4;
/// Number of guards per realm.
pub const COUNT: usize = 5;

/// The recorded properties of one object (see the module docs).
#[derive(Debug, Default, Clone)]
pub struct PropGuard {
    obj: Option<ObjRef>,
    keys: Vec<PropertyKey>,
    expected: Vec<Slot>,
    /// Shape for which `slots` holds the slot index of every key.
    shape: Option<ShapeId>,
    slots: Vec<u32>,
    /// Auxiliary shapes the built-in owning the guard may record (the
    /// RegExp guard keeps the shapes of a fresh RegExp object and of a
    /// match array).
    pub aux_shapes: Vec<ShapeId>,
}

impl PropGuard {
    /// The guarded object (`None` if the guard was never installed or
    /// failed when it was).
    pub fn obj(&self) -> Option<ObjRef> {
        self.obj
    }

    pub(crate) fn trace(&self, t: &mut Tracer) {
        if let Some(o) = self.obj {
            t.mark(o.0);
        }
        for s in &self.expected {
            match s {
                Slot::Data(v) => crate::heap::trace_value(v, t),
                Slot::Accessor(g, s) => {
                    for o in [g, s].into_iter().flatten() {
                        t.mark(o.0);
                    }
                }
            }
        }
    }
}

/// Whether the property at slot `i` of shaped `props` (of the kind of
/// `b`: the caller checked the shape's attributes, or the shape is the one
/// they were checked for) is `b`.
fn same_slot(prims: &crate::prims::Prims, props: &PropertyMap, i: u32, b: &Slot) -> bool {
    match b {
        Slot::Data(y) => props.slot_raw(i).is_some_and(|x| match y {
            Value::Object(y) if x.is_object() => x.as_object() == Some(*y),
            y => crate::conv::same_value(&prims.val(&x), y),
        }),
        Slot::Accessor(g2, s2) => props
            .slot_pair(i)
            .is_some_and(|p| p.getter() == *g2 && p.setter() == *s2),
    }
}

impl Vm {
    /// Records guard `id` of the current realm: object `o` and the current
    /// values of its own properties `keys` (missing keys are skipped and
    /// make the guard fail).
    pub fn guard_install(
        &mut self,
        id: usize,
        o: ObjRef,
        keys: Vec<PropertyKey>,
        aux_shapes: Vec<ShapeId>,
    ) {
        let mut expected = Vec::with_capacity(keys.len());
        let mut ok = true;
        for k in &keys {
            match self.obj(o).props.get(&self.shapes, k) {
                Some((_, s)) => expected.push(s),
                None => ok = false,
            }
        }
        let r = self.realm as usize;
        self.realms[r].guards[id] = if ok {
            PropGuard {
                obj: Some(o),
                keys,
                expected,
                shape: None,
                slots: Vec::new(),
                aux_shapes,
            }
        } else {
            PropGuard::default()
        };
    }

    /// Guard `id` of the current realm.
    pub fn guard(&self, id: usize) -> &PropGuard {
        &self.realms[self.realm as usize].guards[id]
    }

    /// Whether the object of guard `id` (current realm) still has all its
    /// recorded properties, with the same values and attributes' kinds.
    pub fn guard_intact(&mut self, id: usize) -> bool {
        let r = self.realm as usize;
        let g = &self.realms[r].guards[id];
        let Some(o) = g.obj else {
            return false;
        };
        let ob = self.obj(o);
        let Some(shape) = ob.props.shape() else {
            return false;
        };
        if g.shape == Some(shape) {
            return g
                .slots
                .iter()
                .zip(&g.expected)
                .all(|(&i, e)| same_slot(&self.shapes.prims, &ob.props, i, e));
        }
        // New shape: resolve the slot indices again.
        let mut slots = Vec::with_capacity(g.keys.len());
        for (k, e) in g.keys.iter().zip(&g.expected) {
            match ob.props.shaped_slot(&self.shapes, k) {
                Some((i, a))
                    if (a & attrs::ACCESSOR != 0) == matches!(e, Slot::Accessor(..))
                        && same_slot(&self.shapes.prims, &ob.props, i, e) =>
                {
                    slots.push(i)
                }
                _ => return false,
            }
        }
        let g = &mut self.realms[r].guards[id];
        g.shape = Some(shape);
        g.slots = slots;
        true
    }
}
