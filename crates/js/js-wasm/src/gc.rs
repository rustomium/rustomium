//! GC objects ([GC proposal](https://webassembly.github.io/gc/core/)):
//! structs, arrays and `i31` references.
//!
//! A struct or array is a JS host object of class `WebAssembly.GcObject`
//! whose payload ([`GcObject`]) holds its fields (or elements) in 64-bit
//! slots, packed fields zero-extended, and traces the references among
//! them. It is allocated in the VM's heap like any JS object, so the
//! collector (non-moving) manages it; writes go through the heap's
//! mutable borrow, so its write barrier sees them. To JS it is an opaque
//! object (JS API): no properties, a `null` prototype, not extensible,
//! and every attempt to change it throws a `TypeError`.
//!
//! An `i31ref` is not allocated: its reference bits are [`I31_TAG`] plus
//! the 31-bit value, which no object reference uses (see
//! [`crate::runtime::ref_object`]).

use std::rc::Rc;

use oxide_js_vm::object::{HostClass, HostData, HostExotic, HostNamed, HostPayload, JsObject};
use oxide_js_vm::{JsResult, ObjRef, ObjectKind, PropertyKey, Value, Vm};

use crate::canon::{self, Kind, Layout};
use crate::ir::Ext;
use crate::runtime::{MAX_ARRAY_SLOTS, Trap, ref_bits, ref_object};
use crate::types::{HeapType, RefType, StorageType};

/// The tag of `i31` references (bit 63: object references stay below
/// 2^49, a 16-bit generation and a 32-bit index plus one).
pub const I31_TAG: u64 = 1 << 63;

/// The reference bits of `ref.i31 v` (the low 31 bits of `v`).
#[inline]
pub fn i31_bits(v: u32) -> u64 {
    I31_TAG | u64::from(v & 0x7FFF_FFFF)
}

/// Whether reference bits are an `i31`.
#[inline]
pub fn is_i31(bits: u64) -> bool {
    bits & I31_TAG != 0
}

/// The value of an `i31` reference, sign-extended.
#[inline]
pub fn i31_get_s(bits: u64) -> i32 {
    ((bits as u32) << 1) as i32 >> 1
}

/// The value of an `i31` reference, zero-extended.
#[inline]
pub fn i31_get_u(bits: u64) -> u32 {
    bits as u32 & 0x7FFF_FFFF
}

/// The `i31` reference of a JS number, if it is an integer in the
/// `i31` range (and not `-0`).
pub fn i31_of_number(n: f64) -> Option<u64> {
    if n.fract() == 0.0
        && (-1_073_741_824.0..=1_073_741_823.0).contains(&n)
        && !(n == 0.0 && n.is_sign_negative())
    {
        Some(i31_bits(n as i32 as u32))
    } else {
        None
    }
}

/// A struct or array.
#[derive(Debug)]
pub struct GcObject {
    /// The type.
    pub layout: Rc<Layout>,
    /// Fields (structs), elements (arrays), in slots.
    pub data: Vec<u64>,
}

impl GcObject {
    /// Elements of an array.
    pub fn len(&self) -> usize {
        self.data.len() / self.layout.slots.max(1) as usize
    }

    /// Whether an array has no elements.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

impl HostPayload for GcObject {
    fn trace(&self, mark: &mut dyn FnMut(&Value)) {
        match self.layout.kind {
            Kind::Struct => {
                for &s in self.layout.ref_slots.iter() {
                    if let Some(v) = ref_object(self.data[s as usize]) {
                        mark(&v);
                    }
                }
            }
            _ => {
                if self.layout.elem_ref {
                    for &b in &self.data {
                        if let Some(v) = ref_object(b) {
                            mark(&v);
                        }
                    }
                }
            }
        }
    }
}

fn get_own(
    _: &mut Vm,
    _: ObjRef,
    _: &PropertyKey,
    _: bool,
) -> JsResult<Option<oxide_js_vm::PropertyDescriptor>> {
    Ok(None)
}

static GC_EXOTIC: HostExotic = HostExotic {
    get_own,
    define_own: |vm, _, _, _| Err(vm.type_error("WebAssembly GC objects cannot be changed")),
    set: |vm, _, _, _| Err(vm.type_error("WebAssembly GC objects cannot be changed")),
    delete: |vm, _, _| Err(vm.type_error("WebAssembly GC objects cannot be changed")),
    own_keys: |_, _| Ok(Vec::new()),
    prevent_extensions_fails: true,
    named: HostNamed::Opaque,
};

/// The class of structs and arrays.
pub static GC_CLASS: HostClass = HostClass {
    name: "WebAssembly.GcObject",
    parent: None,
    exotic: Some(GC_EXOTIC),
};

/// Allocates a struct or array of `layout` holding `data`; returns its
/// reference bits.
pub fn alloc(vm: &mut Vm, layout: Rc<Layout>, data: Vec<u64>) -> u64 {
    let mut h = HostData::new(&GC_CLASS);
    h.payload = Some(Box::new(GcObject { layout, data }));
    let mut o = JsObject::new(None, ObjectKind::Host(Box::new(h)));
    o.extensible = false;
    ref_bits(Some(vm.alloc(o)))
}

/// The struct or array of reference bits `bits` (`None`: null, `i31` or
/// another object).
pub fn object(vm: &Vm, bits: u64) -> Option<&GcObject> {
    let Value::Object(o) = ref_object(bits)? else {
        return None;
    };
    let h = vm.host_data(o)?;
    if !std::ptr::eq(h.class, &GC_CLASS) {
        return None;
    }
    h.payload::<GcObject>()
}

/// The struct or array of `bits`, mutably (through the heap's write
/// barrier).
pub fn object_mut(vm: &mut Vm, bits: u64) -> Option<&mut GcObject> {
    let Value::Object(o) = ref_object(bits)? else {
        return None;
    };
    let h = vm.host_data_mut(o)?;
    if !std::ptr::eq(h.class, &GC_CLASS) {
        return None;
    }
    h.payload_mut::<GcObject>()
}

/// Whether the struct or array object `o` is one.
pub fn is_gc_object(vm: &Vm, o: ObjRef) -> bool {
    vm.host_data(o)
        .is_some_and(|h| std::ptr::eq(h.class, &GC_CLASS))
}

/// Whether the reference `bits` matches reference type `t` (canonical):
/// the dynamic type check of casts, `call_indirect` and the JS API. The
/// reference must belong to `t`'s hierarchy (as validation ensures), so
/// that only the distinctions within it are made.
pub fn ref_matches(vm: &Vm, bits: u64, t: RefType) -> bool {
    if bits == 0 {
        return t.nullable;
    }
    match t.heap {
        HeapType::Any | HeapType::Extern | HeapType::Func | HeapType::Exn => true,
        HeapType::None
        | HeapType::NoFunc
        | HeapType::NoExtern
        | HeapType::NoExn
        | HeapType::Bot => false,
        HeapType::I31 => is_i31(bits),
        HeapType::Eq => is_i31(bits) || object(vm, bits).is_some(),
        HeapType::Struct => object(vm, bits).is_some_and(|o| o.layout.kind == Kind::Struct),
        HeapType::Array => object(vm, bits).is_some_and(|o| o.layout.kind == Kind::Array),
        HeapType::Concrete(c) => {
            if is_i31(bits) {
                return false;
            }
            if let Some(o) = object(vm, bits) {
                return canon::type_sub(o.layout.id, c.get());
            }
            match crate::runtime::func_from_ref(vm, bits) {
                Some(f) => canon::type_sub(f.sig, c.get()),
                None => false,
            }
        }
    }
}

/// Stores value `v` of storage type `st` at slot `off` of an object's
/// data (packed types: the low bits, zero-extended).
#[inline]
pub fn store(data: &mut [u64], off: usize, st: StorageType, v: &[u64]) {
    match st {
        StorageType::I8 => data[off] = v[0] & 0xFF,
        StorageType::I16 => data[off] = v[0] & 0xFFFF,
        StorageType::Val(t) => {
            data[off] = v[0];
            if t.slots() == 2 {
                data[off + 1] = v[1];
            }
        }
    }
}

/// Loads the value of storage type `st` at slot `off` of an object's
/// data into `out`, extending packed values as `ext` says.
#[inline]
pub fn load(data: &[u64], off: usize, st: StorageType, ext: Ext, out: &mut [u64]) {
    match st {
        StorageType::I8 => {
            let v = data[off] as u8;
            out[0] = u64::from(if ext == Ext::S {
                v as i8 as i32 as u32
            } else {
                u32::from(v)
            });
        }
        StorageType::I16 => {
            let v = data[off] as u16;
            out[0] = u64::from(if ext == Ext::S {
                v as i16 as i32 as u32
            } else {
                u32::from(v)
            });
        }
        StorageType::Val(t) => {
            out[0] = data[off];
            if t.slots() == 2 {
                out[1] = data[off + 1];
            }
        }
    }
}

/// The data of an array of `layout` with `n` elements of value `v`, or a
/// trap if it is too large.
pub fn filled(layout: &Layout, v: [u64; 2], n: u64) -> Result<Vec<u64>, Trap> {
    let es = u64::from(layout.slots);
    let total = n.checked_mul(es).filter(|&t| t <= MAX_ARRAY_SLOTS);
    let Some(total) = total else {
        return Err(Trap::ArrayTooLarge);
    };
    let mut data = Vec::new();
    if data.try_reserve_exact(total as usize).is_err() {
        return Err(Trap::ArrayTooLarge);
    }
    let mut e = [0u64; 2];
    store(&mut e, 0, layout.fields[0].storage, &v);
    if es == 1 {
        data.resize(total as usize, e[0]);
    } else {
        for _ in 0..n {
            data.extend_from_slice(&e[..es as usize]);
        }
    }
    Ok(data)
}
