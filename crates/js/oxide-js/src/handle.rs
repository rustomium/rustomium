//! Rooting: persistent handles for objects held by Rust code.
//!
//! Every [`Object`](crate::Object) handle owns an entry in the VM's
//! persistent root set, so the object stays alive while any clone of the
//! handle exists. Dropping the last clone queues the entry for removal; the
//! queue is drained the next time the runtime is used (handles do not need
//! access to the runtime to be dropped).

use std::any::TypeId;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use oxide_js_gc::PersistentId;
use oxide_js_vm::{ObjRef, ObjectKind, Value as RawValue, Vm};

/// How many recent exception values are kept so that a [`crate::JsError`]
/// re-thrown from Rust rethrows the original JS value.
const EXCEPTION_RING: usize = 8;

/// Per-runtime bookkeeping shared by all handles of that runtime.
#[derive(Debug, Default)]
pub struct Registry {
    /// Persistent roots whose handles were dropped.
    dropped: RefCell<Vec<PersistentId>>,
    /// Recently thrown values: `(exception id, persistent root)`.
    exceptions: RefCell<VecDeque<(u64, PersistentId)>>,
    /// Constructor and prototype of registered host classes (rooted for the
    /// runtime's life).
    pub(crate) classes: RefCell<HashMap<TypeId, (ObjRef, ObjRef)>>,
}

impl Registry {
    /// Removes the persistent roots of dropped handles.
    pub(crate) fn drain(&self, vm: &mut Vm) {
        let dropped = std::mem::take(&mut *self.dropped.borrow_mut());
        for id in dropped {
            vm.persistent.remove(id);
        }
    }

    /// Remembers a thrown value; returns its id.
    pub(crate) fn remember_exception(&self, vm: &mut Vm, v: &RawValue) -> u64 {
        // Globally unique, so an error from one runtime never rethrows a
        // value of another.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = vm.persistent.add(v.clone());
        let mut ring = self.exceptions.borrow_mut();
        ring.push_back((id, root));
        while ring.len() > EXCEPTION_RING {
            if let Some((_, old)) = ring.pop_front() {
                vm.persistent.remove(old);
            }
        }
        id
    }

    /// The thrown value remembered under `id`, if still known.
    pub(crate) fn exception(&self, vm: &Vm, id: u64) -> Option<RawValue> {
        let ring = self.exceptions.borrow();
        let (_, root) = ring.iter().find(|(i, _)| *i == id)?;
        vm.persistent.get(*root).cloned()
    }
}

/// The object is callable.
pub(crate) const IS_CALLABLE: u8 = 1;
/// The object is an Array exotic object.
pub(crate) const IS_ARRAY: u8 = 2;
/// The object is a promise.
pub(crate) const IS_PROMISE: u8 = 4;

/// One rooted object. Shared (`Rc`) by clones of a handle.
#[derive(Debug)]
pub(crate) struct Root {
    pub(crate) obj: ObjRef,
    /// `IS_*` kind bits (an object's kind never changes).
    pub(crate) flags: u8,
    id: PersistentId,
    pub(crate) registry: Rc<Registry>,
}

impl Drop for Root {
    fn drop(&mut self) {
        // `try_borrow_mut`: never panic in drop (the queue is only borrowed
        // briefly by `drain`, which does not drop handles).
        if let Ok(mut q) = self.registry.dropped.try_borrow_mut() {
            q.push(self.id);
        }
    }
}

/// Roots `obj` and returns the shared root.
pub(crate) fn root(vm: &mut Vm, registry: &Rc<Registry>, obj: ObjRef) -> Rc<Root> {
    let id = vm.persistent.add(RawValue::Object(obj));
    let flags = vm.try_obj(obj).map_or(0, |o| {
        let mut f = 0;
        if o.is_callable() {
            f |= IS_CALLABLE;
        }
        match o.kind {
            ObjectKind::Array { .. } => f |= IS_ARRAY,
            ObjectKind::Promise(_) => f |= IS_PROMISE,
            _ => {}
        }
        f
    });
    Rc::new(Root {
        obj,
        flags,
        id,
        registry: registry.clone(),
    })
}
