//! Inline caches for named property access and global variables.
//!
//! Every `GetNamed` / `SetNamed` / `LdaGlobal` / `StaGlobal` instruction
//! owns one [`InlineCache`] site in its code block: eight `u64` words
//! (initially 0 = empty). The layout is part of the VM's contract with the
//! planned baseline JIT, which is expected to emit the same guards inline.
//!
//! # Property sites (`GetNamed`, `SetNamed`)
//!
//! ```text
//! w0  receiver shape (bits 0..32) | kind (32..40) | depth (40..44)
//!     | flags (44..48) | slot (48..64)
//! w1  prototype 1 (`ObjRef::to_bits`)   w2  prototype 2
//! w3  prototype 3                       w4  prototype 4
//! w5  shape of prototype 1 (0..32) | shape of prototype 2 (32..64)
//! w6  shape of prototype 3 (0..32) | shape of prototype 4 (32..64)
//! w7  kind-specific (ADD: the shape after the transition)
//! ```
//!
//! A site's head is monomorphic. Its guard is: the receiver is a plain object
//! (see `plain_for_ic`) in shaped mode with shape `w0[0..32]`; for kinds
//! with `depth > 0`, the receiver's prototype chain is, level by level,
//! exactly the cached objects, each still having the cached shape. A
//! shape fixes an object's keys, their order and attributes, so a hit can
//! read slot `slot` of the receiver (depth 0) or of the last prototype
//! (`depth`) without any lookup. Values are always read from the object,
//! never cached, so writes to existing data properties need no
//! invalidation. Dictionary-mode objects are never cached.
//!
//! # Polymorphic and megamorphic sites
//!
//! A site whose head is an own data property (`OWN_DATA`, which uses no
//! other word) keeps up to [`PIC_ENTRIES`] earlier own-data resolutions
//! for other shapes in `w1..=3` (head words, most recent first, 0 when
//! empty; see `install` and [`pic_find`]): a polymorphic inline cache
//! for the most common polymorphic case, checked after the head by the
//! interpreter and by compiled code. Otherwise a site keeps the last
//! resolution only. Every cacheable resolution is
//! also recorded in a VM-wide, direct-mapped *megamorphic cache* of
//! `MEGA_SIZE` entries keyed by (receiver shape, property name identity,
//! load/store), each an [`InlineCache`] with the same layout plus the name
//! (kept alive, compared by pointer). A site miss probes it before the
//! generic lookup, so sites that see several shapes stay off the slow
//! path. Entries carry complete guards, so a stale entry can only miss.
//!
//! # Notes for the baseline JIT (D-07)
//!
//! Compiled code can test a site exactly like the interpreter: load the
//! receiver's shape (`PropertyMap::shape`, `None` in dictionary mode),
//! compare it with `w0 & 0xffff_ffff`, check `kind` and, for prototype
//! kinds, the chain words; on success read slot `w0 >> 48`. A miss calls
//! back into the VM (the interpreter's `get_named_miss` / `set_named_miss`
//! paths), which refills the site, so generated code can keep reading the
//! site's words instead of baking shapes into the code. Shapes are never
//! freed, so a shape id stays meaningful for the VM's lifetime.
//!
//! # Global sites (`LdaGlobal`, `StaGlobal`)
//!
//! ```text
//! w0  kind (32..40)        w1  realm id
//! w2  index (lexical binding index, dictionary entry or shaped slot)
//! w3  dictionary epoch or shape of the global object
//! w4  number of global lexical bindings when cached
//! ```
//!
//! Lexical bindings are never removed, so their index is stable. A global
//! object property stays valid while no lexical binding was added (one
//! could shadow it) and the global object's dictionary was not compacted
//! (`PropertyMap::dict_epoch`) or its shape did not change.

use crate::value::Raw;
use oxide_js_bytecode::code::InlineCache;

use crate::object::{JsObject, ObjectKind};
use crate::shape::{RawSlot, Slot, attrs};
use crate::value::{ObjRef, PropertyKey, RawValue, Value};
use crate::vm::Vm;

/// Site kinds (`w0` bits 32..40).
pub mod kind {
    /// Empty site.
    pub const EMPTY: u8 = 0;
    /// Own data property at `slot`.
    pub const OWN_DATA: u8 = 1;
    /// Own accessor at `slot` (call its getter / setter).
    pub const OWN_ACCESSOR: u8 = 2;
    /// Data property at `slot` of prototype `depth`.
    pub const PROTO_DATA: u8 = 3;
    /// Accessor at `slot` of prototype `depth`.
    pub const PROTO_ACCESSOR: u8 = 4;
    /// Not found on the receiver or its `depth` prototypes (the last one
    /// has a null prototype): `undefined`.
    pub const MISSING: u8 = 5;
    /// `length` of an Array receiver (any shape).
    pub const ARRAY_LENGTH: u8 = 6;
    /// Store: adds a writable, enumerable, configurable data property at
    /// `slot` (shape `w7` after the transition); the key is missing from
    /// the receiver's `depth` prototypes or a writable data property of
    /// one of them (their shapes are guarded).
    pub const ADD: u8 = 7;
    /// Primitive string receiver: its length.
    pub const PRIM_LENGTH: u8 = 8;
    /// `DefineNamed` (object literals): defines a new writable,
    /// enumerable, configurable data property at `slot` of an extensible
    /// ordinary object with shape `w0` (shape `w7` after the transition);
    /// the prototype chain is not consulted.
    pub const DEFINE: u8 = 10;
    /// Primitive receiver: data property at `slot` of prototype `depth`
    /// of its chain, which starts at the realm's prototype for the
    /// primitive's type (`w1`).
    pub const PRIM_DATA: u8 = 9;
    /// Global lexical binding `w2`.
    pub const GLOBAL_LEX: u8 = 16;
    /// Global object dictionary entry `w2`.
    pub const GLOBAL_DICT: u8 = 17;
    /// Global object (shaped) slot `w2`.
    pub const GLOBAL_SHAPED: u8 = 18;
}

/// Maximum prototype levels a site guards.
const MAX_DEPTH: usize = 4;

/// Entries of the megamorphic cache (a power of two).
pub(crate) const MEGA_SIZE: usize = 4096;

/// A megamorphic cache entry (see the module docs).
#[derive(Debug, Default)]
pub(crate) struct MegaEntry {
    name: Option<crate::value::JsStr>,
    store: bool,
    ic: InlineCache,
}

fn mega_index(shape: u32, proto: Option<ObjRef>, name: &crate::value::JsStr, store: bool) -> usize {
    let p = proto.map_or(0, |p| p.to_bits() as usize);
    ((shape as usize).wrapping_mul(0x9E37_79B1)
        ^ (name.addr() >> 4)
        ^ p.wrapping_mul(0x85eb_ca6b)
        ^ (usize::from(store) * 0x5bd1))
        & (MEGA_SIZE - 1)
}

/// Polymorphic own-data entries a site keeps besides its head (`w1..=3`,
/// see the module docs).
pub const PIC_ENTRIES: usize = 3;

/// Installs the resolution in `src` into `site`. An own-data resolution
/// replacing another one (for a different shape) keeps the old head as a
/// polymorphic entry (`w1..=3`, most recent first); every other
/// resolution replaces the whole site.
pub(crate) fn install(site: &InlineCache, src: &InlineCache) {
    let new = src.0[0].get();
    let old = site.0[0].get();
    if head_kind(new) != kind::OWN_DATA {
        copy_ic(site, src);
        return;
    }
    let w = &site.0;
    if head_kind(old) == kind::OWN_DATA {
        if head_shape(old) != head_shape(new) {
            // Shift the entries, dropping the oldest and any entry for the
            // new head's shape.
            let mut keep = [old, w[1].get(), w[2].get()];
            for e in &mut keep {
                if head_shape(*e) == head_shape(new) {
                    *e = 0;
                }
            }
            for (i, e) in keep.into_iter().enumerate() {
                w[1 + i].set(e);
            }
        }
    } else {
        for x in &w[1..] {
            x.set(0);
        }
    }
    w[0].set(new);
}

/// The polymorphic own-data entry of `site` for `shape`, if its head is
/// an own-data entry and it has one (see `install`).
#[inline]
pub fn pic_find(site: &InlineCache, shape: u32) -> Option<u64> {
    if head_kind(site.0[0].get()) != kind::OWN_DATA {
        return None;
    }
    site.0[1..=PIC_ENTRIES]
        .iter()
        .map(std::cell::Cell::get)
        .find(|&e| head_kind(e) == kind::OWN_DATA && head_shape(e) == shape)
}

/// Copies a site's words.
pub(crate) fn copy_ic(dst: &InlineCache, src: &InlineCache) {
    for (d, s) in dst.0.iter().zip(src.0.iter()) {
        d.set(s.get());
    }
}

#[inline(always)]
pub fn head_shape(h: u64) -> u32 {
    h as u32
}

#[inline(always)]
pub fn head_kind(h: u64) -> u8 {
    (h >> 32) as u8
}

#[inline(always)]
pub fn head_depth(h: u64) -> usize {
    ((h >> 40) & 0xf) as usize
}

/// Flag: the key is `"length"`, so Array receivers (whose `length` is not
/// in their shape) must miss.
pub const FLAG_LENGTH: u64 = 1 << 44;

/// Whether an object passing the shape guard may use the site.
#[inline(always)]
pub fn receiver_ok(h: u64, ob: &JsObject) -> bool {
    plain_for_ic(&ob.kind) && (h & FLAG_LENGTH == 0 || !matches!(ob.kind, ObjectKind::Array { .. }))
}

#[inline(always)]
pub fn head_slot(h: u64) -> u32 {
    (h >> 48) as u32
}

fn head(shape: u32, kind: u8, depth: usize, slot: u32) -> u64 {
    u64::from(shape) | (u64::from(kind) << 32) | ((depth as u64) << 40) | (u64::from(slot) << 48)
}

fn length_flag(key: &PropertyKey) -> u64 {
    if is_length(key) { FLAG_LENGTH } else { 0 }
}

/// Whether named properties of an object of this kind are ordinary (so a
/// shape guard is enough).
#[inline]
pub fn plain_for_ic(kind: &ObjectKind) -> bool {
    match kind {
        ObjectKind::Ordinary
        | ObjectKind::Function(_)
        | ObjectKind::Native(_)
        | ObjectKind::Array { .. }
        | ObjectKind::Error(_)
        | ObjectKind::Promise(_)
        | ObjectKind::Map(_)
        | ObjectKind::Set(_)
        | ObjectKind::Bound(_)
        | ObjectKind::Boolean(_)
        | ObjectKind::Number(_)
        | ObjectKind::Symbol(_)
        | ObjectKind::BigInt(_)
        | ObjectKind::Date(_)
        | ObjectKind::RegExp(_)
        | ObjectKind::WeakMap(_)
        | ObjectKind::WeakSet(_)
        | ObjectKind::WeakRef(_)
        | ObjectKind::ArrayBuffer(_)
        | ObjectKind::DataView(_)
        | ObjectKind::Coroutine(_)
        | ObjectKind::Slots(..) => true,
        ObjectKind::Host(h) => h.class.exotic.is_none(),
        _ => false,
    }
}

/// What a property load hit produced.
pub(crate) enum LoadHit {
    /// The value.
    Value(Value),
    /// Call this getter with the receiver.
    Getter(Option<ObjRef>),
}

fn is_length(key: &PropertyKey) -> bool {
    matches!(key, PropertyKey::String(s) if s.eq_str("length"))
}

impl Vm {
    /// Checks the prototype chain guard of a site with `depth` levels;
    /// returns the last prototype (the holder) or `None` on a mismatch.
    /// With `to_null`, the last prototype must have a null prototype.
    #[inline]
    fn ic_chain(
        &self,
        ic: &InlineCache,
        ob: &JsObject,
        depth: usize,
        to_null: bool,
    ) -> Option<ObjRef> {
        let w = &ic.0;
        let mut p = ob.proto;
        let mut holder = None;
        for i in 0..depth {
            let cur = p?;
            if cur.to_bits() != w[1 + i].get() {
                return None;
            }
            let po = self.try_obj(cur)?;
            let shapes = w[5 + i / 2].get();
            let want = if i % 2 == 0 {
                shapes as u32
            } else {
                (shapes >> 32) as u32
            };
            if po.props.shape() != Some(want) {
                return None;
            }
            holder = Some(cur);
            p = po.proto;
        }
        if to_null && p.is_some() {
            return None;
        }
        holder
    }

    /// The prototype object a primitive's properties come from.
    fn prim_proto(&self, v: &Value) -> Option<ObjRef> {
        let i = self.intrinsics();
        Some(match v {
            Value::String(_) => i.string_prototype,
            Value::Number(_) => i.number_prototype,
            Value::Bool(_) => i.boolean_prototype,
            _ => return None,
        })
    }

    /// Load through a site for a primitive receiver; `None` on a miss.
    #[inline]
    pub(crate) fn ic_prim_load(&self, ic: &InlineCache, recv: &Value) -> Option<Value> {
        let h = ic.0[0].get();
        match head_kind(h) {
            kind::PRIM_LENGTH => match recv {
                Value::String(s) => Some(Value::Number(s.len() as f64)),
                _ => None,
            },
            kind::PRIM_DATA => self.ic_prim_walk(ic, h, self.prim_proto(recv)?),
            _ => None,
        }
    }

    /// A string's `length` through a `PRIM_LENGTH` site (an int32 word),
    /// `None` for other sites and receivers.
    #[inline]
    pub(crate) fn ic_prim_length_raw(&self, ic: &InlineCache, recv: RawValue) -> Option<RawValue> {
        if head_kind(ic.0[0].get()) != kind::PRIM_LENGTH {
            return None;
        }
        match recv.unpack() {
            Raw::String(p) => {
                let n = self.shapes.prims.str(p).len();
                Some(u32::try_from(n).map_or(RawValue::Number(n as f64), RawValue::uint))
            }
            _ => None,
        }
    }

    /// [`Vm::ic_prim_load`] for a raw receiver (no decoding).
    #[inline]
    pub(crate) fn ic_prim_load_raw(&self, ic: &InlineCache, recv: RawValue) -> Option<Value> {
        let h = ic.0[0].get();
        match head_kind(h) {
            kind::PRIM_LENGTH => match recv.unpack() {
                Raw::String(p) => Some(Value::Number(self.shapes.prims.str(p).len() as f64)),
                _ => None,
            },
            kind::PRIM_DATA => {
                let i = self.intrinsics();
                let start = match recv.unpack() {
                    Raw::String(_) => i.string_prototype,
                    Raw::Number(_) => i.number_prototype,
                    Raw::Bool(_) => i.boolean_prototype,
                    _ => return None,
                };
                self.ic_prim_walk(ic, h, start)
            }
            _ => None,
        }
    }

    /// The prototype-chain part of a `PRIM_DATA` hit from `start`.
    fn ic_prim_walk(&self, ic: &InlineCache, h: u64, start: ObjRef) -> Option<Value> {
        let w = &ic.0;
        let mut cur = start;
        let depth = head_depth(h);
        for i in 0..depth {
            if cur.to_bits() != w[1 + i].get() {
                return None;
            }
            let po = self.try_obj(cur)?;
            let shapes = w[5 + i / 2].get();
            let want = if i % 2 == 0 {
                shapes as u32
            } else {
                (shapes >> 32) as u32
            };
            if po.props.shape() != Some(want) {
                return None;
            }
            if i + 1 == depth {
                return po
                    .props
                    .slot_raw(head_slot(h))
                    .map(|r| self.shapes.prims.val(&r));
            }
            cur = po.proto?;
        }
        None
    }

    /// Records how a load of `key` on primitive `recv` resolves.
    pub(crate) fn ic_fill_prim_load(&self, ic: &InlineCache, recv: &Value, key: &PropertyKey) {
        if matches!(recv, Value::String(_)) {
            if is_length(key) {
                ic.0[0].set(head(0, kind::PRIM_LENGTH, 0, 0));
                return;
            }
            if matches!(key, PropertyKey::Index(_)) {
                return;
            }
        }
        let Some(start) = self.prim_proto(recv) else {
            return;
        };
        let mut chain = [0u64; MAX_DEPTH];
        let mut shapes = [0u32; MAX_DEPTH];
        let mut p = Some(start);
        let mut depth = 0;
        while let Some(cur) = p {
            if depth == MAX_DEPTH {
                return;
            }
            let po = self.obj(cur);
            // String.prototype is a String exotic object, ordinary for the
            // non-index keys other than `length` cached here.
            let plain = plain_for_ic(&po.kind) || matches!(po.kind, ObjectKind::String(_));
            if !plain
                || (matches!(po.kind, ObjectKind::Array { .. } | ObjectKind::String(_))
                    && is_length(key))
            {
                return;
            }
            let Some(ps) = po.props.shape() else {
                return;
            };
            chain[depth] = cur.to_bits();
            shapes[depth] = ps;
            depth += 1;
            if let Some((slot, a)) = po.props.shaped_slot(&self.shapes, key) {
                if a & attrs::ACCESSOR != 0 {
                    return;
                }
                self.ic_write_chain(ic, &chain, &shapes);
                ic.0[0].set(head(0, kind::PRIM_DATA, depth, slot));
                return;
            }
            p = po.proto;
        }
    }

    /// The non-own-data load kinds of a site whose receiver shape guard
    /// (`ob` has shape `head_shape(h)` and is plain) already passed.
    pub(crate) fn ic_load_hit(&self, ic: &InlineCache, ob: &JsObject, h: u64) -> Option<LoadHit> {
        match head_kind(h) {
            kind::OWN_DATA => ob
                .props
                .slot_raw(head_slot(h))
                .map(|r| LoadHit::Value(self.shapes.prims.val(&r))),
            kind::OWN_ACCESSOR => match ob.props.slot(head_slot(h))? {
                RawSlot::Accessor(p) => Some(LoadHit::Getter(p.getter())),
                RawSlot::Data(_) => None,
            },
            kind::PROTO_DATA => {
                let holder = self.ic_chain(ic, ob, head_depth(h), false)?;
                let v = self.try_obj(holder)?.props.slot_raw(head_slot(h))?;
                Some(LoadHit::Value(self.shapes.prims.val(&v)))
            }
            kind::PROTO_ACCESSOR => {
                let holder = self.ic_chain(ic, ob, head_depth(h), false)?;
                match self.try_obj(holder)?.props.slot(head_slot(h))? {
                    RawSlot::Accessor(p) => Some(LoadHit::Getter(p.getter())),
                    RawSlot::Data(_) => None,
                }
            }
            kind::ARRAY_LENGTH => match ob.kind {
                ObjectKind::Array { length, .. } => {
                    Some(LoadHit::Value(Value::Number(f64::from(length))))
                }
                _ => None,
            },
            kind::MISSING => {
                if head_depth(h) == 0 {
                    return ob
                        .proto
                        .is_none()
                        .then_some(LoadHit::Value(Value::Undefined));
                }
                self.ic_chain(ic, ob, head_depth(h), true)?;
                Some(LoadHit::Value(Value::Undefined))
            }
            _ => None,
        }
    }

    /// Megamorphic cache load for an object receiver with shape `shape`
    /// that missed its site; on a hit the entry is also copied to `site`
    /// (so a site that missed only because it was empty or saw another
    /// shape last time hits directly next time).
    #[inline]
    pub(crate) fn mega_load(
        &self,
        site: &InlineCache,
        ob: &JsObject,
        shape: u32,
        name: &crate::value::JsStr,
    ) -> Option<LoadHit> {
        let e = self.mega.get(mega_index(shape, ob.proto, name, false))?;
        if e.store || !e.name.as_ref().is_some_and(|n| n.ptr_eq(name)) {
            return None;
        }
        let h = e.ic.0[0].get();
        if head_shape(h) != shape || !receiver_ok(h, ob) {
            return None;
        }
        let hit = self.ic_load_hit(&e.ic, ob, h)?;
        install(site, &e.ic);
        Some(hit)
    }

    /// Megamorphic cache store; returns whether it was done.
    #[inline]
    pub(crate) fn mega_store(
        &mut self,
        site: &InlineCache,
        o: ObjRef,
        shape: u32,
        name: &crate::value::JsStr,
        v: &Value,
    ) -> bool {
        let Some(e) = self
            .mega
            .get(mega_index(shape, self.obj(o).proto, name, true))
        else {
            return false;
        };
        if !e.store || !e.name.as_ref().is_some_and(|n| n.ptr_eq(name)) {
            return false;
        }
        let h = e.ic.0[0].get();
        if head_shape(h) != shape || !receiver_ok(h, self.obj(o)) {
            return false;
        }
        let local = InlineCache::default();
        copy_ic(&local, &e.ic);
        let done = match head_kind(h) {
            kind::OWN_DATA => {
                let r = self.shapes.prims.raw_heap(v);
                self.obj_mut_storing(o, v)
                    .props
                    .set_slot_raw(head_slot(h), r)
            }
            kind::ADD => self.ic_store_add(&local, o, h, v),
            _ => false,
        };
        if done {
            install(site, &local);
        }
        done
    }

    /// Records a resolution (in `src`) in the megamorphic cache.
    pub(crate) fn mega_put(
        &mut self,
        proto: Option<ObjRef>,
        name: &crate::value::JsStr,
        store: bool,
        src: &InlineCache,
    ) {
        let h = src.0[0].get();
        if !matches!(
            head_kind(h),
            kind::OWN_DATA
                | kind::OWN_ACCESSOR
                | kind::PROTO_DATA
                | kind::PROTO_ACCESSOR
                | kind::MISSING
                | kind::ADD
        ) {
            return;
        }
        if self.mega.is_empty() {
            self.mega.resize_with(MEGA_SIZE, MegaEntry::default);
        }
        let e = &mut self.mega[mega_index(head_shape(h), proto, name, store)];
        e.name = Some(name.clone());
        e.store = store;
        copy_ic(&e.ic, src);
    }

    /// Records how a load of `key` on `recv` resolves, if it is cacheable.
    pub(crate) fn ic_fill_load(&self, ic: &InlineCache, recv: ObjRef, key: &PropertyKey) {
        let ob = self.obj(recv);
        if matches!(ob.kind, ObjectKind::Array { .. }) && is_length(key) {
            ic.0[0].set(head(0, kind::ARRAY_LENGTH, 0, 0));
            return;
        }
        if !plain_for_ic(&ob.kind) {
            return;
        }
        let Some(shape) = ob.props.shape() else {
            return;
        };
        if let Some((slot, a)) = ob.props.shaped_slot(&self.shapes, key) {
            if self.dynamic_function_key(&ob.kind, key) {
                return;
            }
            let k = if a & attrs::ACCESSOR == 0 {
                kind::OWN_DATA
            } else {
                kind::OWN_ACCESSOR
            };
            ic.0[0].set(head(shape, k, 0, slot) | length_flag(key));
            return;
        }
        let mut chain = [0u64; MAX_DEPTH];
        let mut shapes = [0u32; MAX_DEPTH];
        let mut p = ob.proto;
        let mut depth = 0;
        let (k, slot) = loop {
            let Some(cur) = p else {
                break (kind::MISSING, 0);
            };
            if depth == MAX_DEPTH {
                return;
            }
            let po = self.obj(cur);
            if !plain_for_ic(&po.kind)
                || (matches!(po.kind, ObjectKind::Array { .. }) && is_length(key))
            {
                return;
            }
            let Some(ps) = po.props.shape() else {
                return;
            };
            chain[depth] = cur.to_bits();
            shapes[depth] = ps;
            depth += 1;
            if let Some((slot, a)) = po.props.shaped_slot(&self.shapes, key) {
                if self.dynamic_function_key(&po.kind, key) {
                    return;
                }
                let k = if a & attrs::ACCESSOR == 0 {
                    kind::PROTO_DATA
                } else {
                    kind::PROTO_ACCESSOR
                };
                break (k, slot);
            }
            p = po.proto;
        };
        self.ic_write_chain(ic, &chain, &shapes);
        ic.0[0].set(head(shape, k, depth, slot) | length_flag(key));
    }

    fn ic_write_chain(
        &self,
        ic: &InlineCache,
        chain: &[u64; MAX_DEPTH],
        shapes: &[u32; MAX_DEPTH],
    ) {
        for (i, c) in chain.iter().enumerate() {
            ic.0[1 + i].set(*c);
        }
        ic.0[5].set(u64::from(shapes[0]) | (u64::from(shapes[1]) << 32));
        ic.0[6].set(u64::from(shapes[2]) | (u64::from(shapes[3]) << 32));
    }

    /// Store hit for kinds other than `OWN_DATA` (receiver guard passed).
    /// Returns whether the store was done.
    pub(crate) fn ic_store_add(&mut self, ic: &InlineCache, o: ObjRef, h: u64, v: &Value) -> bool {
        if head_kind(h) != kind::ADD {
            return false;
        }
        let ob = self.obj(o);
        if !ob.extensible {
            return false;
        }
        let depth = head_depth(h);
        if depth == 0 {
            if ob.proto.is_some() {
                return false;
            }
        } else if self.ic_chain(ic, ob, depth, true).is_none() {
            return false;
        }
        let new_shape = ic.0[7].get() as u32;
        let (ob, shapes) = self.obj_mut_storing_shapes(o, v);
        ob.props
            .push_shaped(shapes, head_shape(h), new_shape, Slot::Data(v.clone()))
    }

    /// `DefineNamed` through a site: true if done.
    #[inline]
    pub(crate) fn ic_define(&mut self, ic: &InlineCache, o: ObjRef, v: &Value) -> bool {
        let h = ic.0[0].get();
        if head_kind(h) != kind::DEFINE {
            return false;
        }
        let ob = self.obj(o);
        if !matches!(ob.kind, ObjectKind::Ordinary)
            || !ob.extensible
            || ob.props.shape() != Some(head_shape(h))
        {
            return false;
        }
        let new_shape = ic.0[7].get() as u32;
        let (ob, shapes) = self.obj_mut_storing_shapes(o, v);
        ob.props
            .push_shaped(shapes, head_shape(h), new_shape, Slot::Data(v.clone()))
    }

    /// Records how a `DefineNamed` of `key` on `recv` resolved (`before`:
    /// the receiver's shape before): cached if it added a data property
    /// with the default attributes through the plain transition.
    pub(crate) fn ic_fill_define(
        &self,
        ic: &InlineCache,
        recv: ObjRef,
        key: &PropertyKey,
        before: Option<u32>,
    ) {
        let ob = self.obj(recv);
        let (Some(before), Some(shape)) = (before, ob.props.shape()) else {
            return;
        };
        if !matches!(ob.kind, ObjectKind::Ordinary) || !ob.extensible || before == shape {
            return;
        }
        let Some((slot, a)) = ob.props.shaped_slot(&self.shapes, key) else {
            return;
        };
        if a != attrs::WEC || self.shapes.lookup_transition(before, key, attrs::WEC) != Some(shape)
        {
            return;
        }
        ic.0[7].set(u64::from(shape));
        ic.0[0].set(head(before, kind::DEFINE, 0, slot));
    }

    /// Records how a store of `key` on `recv` resolved. `before` is the
    /// receiver's shape before the store.
    pub(crate) fn ic_fill_store(
        &self,
        ic: &InlineCache,
        recv: ObjRef,
        key: &PropertyKey,
        before: Option<u32>,
    ) {
        let ob = self.obj(recv);
        if !plain_for_ic(&ob.kind)
            || (matches!(ob.kind, ObjectKind::Array { .. }) && is_length(key))
        {
            return;
        }
        let Some(shape) = ob.props.shape() else {
            return;
        };
        let Some((slot, a)) = ob.props.shaped_slot(&self.shapes, key) else {
            return;
        };
        if a & (attrs::ACCESSOR | attrs::WRITABLE) != attrs::WRITABLE {
            return;
        }
        let Some(before) = before else {
            return;
        };
        if before == shape {
            ic.0[0].set(head(shape, kind::OWN_DATA, 0, slot) | length_flag(key));
            return;
        }
        // A property was added: cache the transition if it is the plain
        // `[[Set]]` creation path (the key is missing from the chain or a
        // writable data property of it).
        if a != attrs::WEC
            || !ob.extensible
            || self.shapes.lookup_transition(before, key, attrs::WEC) != Some(shape)
        {
            return;
        }
        let mut chain = [0u64; MAX_DEPTH];
        let mut shapes = [0u32; MAX_DEPTH];
        let mut p = ob.proto;
        let mut depth = 0;
        while let Some(cur) = p {
            if depth == MAX_DEPTH {
                return;
            }
            let po = self.obj(cur);
            if !plain_for_ic(&po.kind)
                || (matches!(po.kind, ObjectKind::Array { .. }) && is_length(key))
            {
                return;
            }
            let Some(ps) = po.props.shape() else {
                return;
            };
            // A writable data property of the chain does not change what
            // `[[Set]]` does (it still creates an own data property on the
            // receiver), and the prototype's shape guard keeps it a
            // writable data property: classes whose prototypes hold
            // defaults (`x: 0` in the prototype, `this.x = x` in the
            // constructor) cache the transition too.
            if let Some((_, pa)) = po.props.shaped_slot(&self.shapes, key)
                && pa & (attrs::ACCESSOR | attrs::WRITABLE) != attrs::WRITABLE
            {
                return;
            }
            chain[depth] = cur.to_bits();
            shapes[depth] = ps;
            depth += 1;
            p = po.proto;
        }
        self.ic_write_chain(ic, &chain, &shapes);
        ic.0[7].set(u64::from(shape));
        ic.0[0].set(head(before, kind::ADD, depth, slot) | length_flag(key));
    }

    /// Global load through a site; `None` on a miss.
    #[inline]
    pub(crate) fn ic_global_load(&self, ic: &InlineCache, realm: u32) -> Option<Value> {
        let h = ic.0[0].get();
        let k = head_kind(h);
        if k == kind::EMPTY || ic.0[1].get() != u64::from(realm) {
            return None;
        }
        let r = &self.realms[realm as usize];
        let i = ic.0[2].get() as usize;
        match k {
            kind::GLOBAL_LEX => match r.global_lex_values.get(i)?.value {
                RawValue::Empty => None,
                v => Some(self.shapes.prims.val(&v)),
            },
            kind::GLOBAL_DICT => {
                if ic.0[4].get() != r.global_lex_values.len() as u64 {
                    return None;
                }
                let g = self.obj(r.global);
                if g.props.dict_epoch() != Some(ic.0[3].get() as u32) {
                    return None;
                }
                match g.props.dict_entry(i)? {
                    (_, RawSlot::Data(v)) => Some(self.shapes.prims.val(v)),
                    _ => None,
                }
            }
            kind::GLOBAL_SHAPED => {
                if ic.0[4].get() != r.global_lex_values.len() as u64 {
                    return None;
                }
                let g = self.obj(r.global);
                if g.props.shape() != Some(ic.0[3].get() as u32) {
                    return None;
                }
                g.props
                    .slot_raw(i as u32)
                    .map(|r| self.shapes.prims.val(&r))
            }
            _ => None,
        }
    }

    /// Global store through a site; returns whether it was done.
    #[inline]
    pub(crate) fn ic_global_store(&mut self, ic: &InlineCache, realm: u32, v: &Value) -> bool {
        let h = ic.0[0].get();
        let k = head_kind(h);
        if k == kind::EMPTY || ic.0[1].get() != u64::from(realm) {
            return false;
        }
        let i = ic.0[2].get() as usize;
        let lex_len = self.realms[realm as usize].global_lex_values.len() as u64;
        match k {
            kind::GLOBAL_LEX => {
                let Some(b) = self.realms[realm as usize].global_lex_values.get(i) else {
                    return false;
                };
                if b.is_const || matches!(b.value, crate::value::RawValue::Empty) {
                    return false;
                }
                let r = self.shapes.prims.raw_heap(v);
                self.realms[realm as usize].global_lex_values[i].value = r;
                true
            }
            kind::GLOBAL_DICT => {
                if ic.0[4].get() != lex_len {
                    return false;
                }
                let g = self.realms[realm as usize].global;
                let epoch = ic.0[3].get() as u32;
                let r = self.shapes.prims.raw_heap(v);
                let go = self.obj_mut_storing(g, v);
                go.props.dict_epoch() == Some(epoch) && go.props.dict_set_writable(i, r)
            }
            kind::GLOBAL_SHAPED => {
                if ic.0[4].get() != lex_len {
                    return false;
                }
                let g = self.realms[realm as usize].global;
                let shape = ic.0[3].get() as u32;
                let r = self.shapes.prims.raw_heap(v);
                let go = self.obj_mut_storing(g, v);
                go.props.shape() == Some(shape) && go.props.set_slot_raw(i as u32, r)
            }
            _ => false,
        }
    }

    /// Records how global `name` resolves in `realm` (after a successful
    /// slow-path access). With `store`, only writable bindings are cached.
    pub(crate) fn ic_fill_global(
        &self,
        ic: &InlineCache,
        realm: u32,
        name: &oxide_js_bytecode::JsStr,
        store: bool,
    ) {
        let r = &self.realms[realm as usize];
        let lex_len = r.global_lex_values.len() as u64;
        if let Some(&i) = r.global_lex.get(name) {
            if store && r.global_lex_values[i as usize].is_const {
                return;
            }
            ic.0[1].set(u64::from(realm));
            ic.0[2].set(u64::from(i));
            ic.0[0].set(head(0, kind::GLOBAL_LEX, 0, 0));
            return;
        }
        let g = self.obj(r.global);
        if !plain_for_ic(&g.kind) {
            return;
        }
        let key = PropertyKey::from_str_value(name.clone());
        if let Some(shape) = g.props.shape() {
            if let Some((slot, a)) = g.props.shaped_slot(&self.shapes, &key)
                && a & attrs::ACCESSOR == 0
                && (!store || a & attrs::WRITABLE != 0)
            {
                ic.0[1].set(u64::from(realm));
                ic.0[2].set(u64::from(slot));
                ic.0[3].set(u64::from(shape));
                ic.0[4].set(lex_len);
                ic.0[0].set(head(0, kind::GLOBAL_SHAPED, 0, 0));
            }
            return;
        }
        if let (Some(epoch), Some(i)) = (g.props.dict_epoch(), g.props.dict_find(&key))
            && let Some((a, RawSlot::Data(_))) = g.props.dict_entry(i)
            && (!store || a & attrs::WRITABLE != 0)
        {
            ic.0[1].set(u64::from(realm));
            ic.0[2].set(i as u64);
            ic.0[3].set(u64::from(epoch));
            ic.0[4].set(lex_len);
            ic.0[0].set(head(0, kind::GLOBAL_DICT, 0, 0));
        }
    }
}
