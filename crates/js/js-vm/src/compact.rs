//! Allocation-site feedback and compact objects (`docs/design-nursery.md`
//! §4.3 and stage 4a).
//!
//! # Compact objects
//!
//! With `OXJS_COMPACT=1` ([`Vm::set_compact`]), ordinary objects created by
//! object literals and as the receivers of `new` live in the collector's
//! compact space ([`oxide_js_gc::CompactSpace`]) as plain words:
//!
//! ```text
//! word 0  header: shape id, allocation epoch, flags (OLD, REMEMBERED),
//!         capacity in slots (oxide_js_gc::header)
//! word 1  the prototype (a RawValue: an object or null); a forwarded
//!         object: its slot-table cell (an object RawValue)
//! word 2… `capacity` slot words (RawValues; those past the shape's
//!         `nslots` hold undefined)
//! ```
//!
//! A compact object is referenced by an [`ObjRef`] whose handle has
//! [`COMPACT_BIT`] set (`ObjRef::is_compact`): the index of its first word
//! and its epoch. Nothing about the reference changes over the object's
//! life.
//!
//! Shapes are shared with slot-table objects: a slot index means the same
//! word in both representations, so inline caches need no representation
//! bit in the interpreter. Compact objects are always extensible, shaped,
//! ordinary and without elements, accessors of their own or private
//! elements. Anything else *forwards* the object ([`Vm::fat_mut`]): its
//! words move to a new slot-table cell, its header gets the reserved shape
//! [`FORWARDED`] and its second word the cell, which from then on holds
//! the whole object; the reference (the identity) stays the compact one.
//! Every mutable borrow of a compact object's [`JsObject`]
//! ([`Vm::obj_mut`]) forwards it. Read-only borrows ([`Vm::obj`]) of a
//! compact object that is not forwarded get a *snapshot*: a temporary
//! [`JsObject`] with its words ([`ObjView`]), so all read-only code works
//! on both representations; the paths that matter (inline-cache hits,
//! property adds through caches, object literals) read and write the words
//! in place.
//!
//! Compiled code reads and writes compact objects in place (stage 4b):
//! see `oxide_js_vm::jit::JitLayout` for what it relies on.

use oxide_js_bytecode::CodeBlock;
use oxide_js_gc::{COMPACT_BIT, Handle, class_capacity, class_for, header};

use crate::heap::Cell;
use crate::object::{JsObject, ObjectKind};
use crate::shape::{PropertyMap, ShapeId};
use crate::value::{ObjRef, Raw, RawValue, Value};
use crate::vm::Vm;

/// The header shape of a forwarded compact object (no real shape id gets
/// this large: see `DICT_GUARD`). [`header::POISON`] is the only larger
/// id, so compiled code reads a header shape at or above this as "none".
pub const FORWARDED: u32 = u32::MAX - 1;

/// The capacity given to a constructor's receivers before its site has
/// seen enough of them, and to literals of unknown size.
const DEFAULT_CAPACITY: usize = 14;
/// The capacity of an empty literal `{}` (often used as a map).
const EMPTY_LITERAL_CAPACITY: usize = 6;
/// Receivers a constructor's site observes before it is sized.
const SIZED_AFTER: u32 = 8;
/// Slots a sized constructor's receivers get beyond the most its final
/// states had (properties added after the constructor, as splay's tree
/// nodes get `left` and `right`; then rounded up to a size class).
const RECEIVER_SLACK: usize = 2;

/// Prototypes whose receivers are sized per prototype at most (the table
/// is emptied when it is full: sizing is only a hint).
const RECV_SIZES_MAX: usize = 1 << 16;

/// Receiver sizing per prototype for constructors whose receivers end in
/// different shapes, and for prototypes whose compact objects outgrew
/// their capacity (`Vm::new_receiver`): the prototype's handle bits to
/// (receivers observed, the most slot words one had when its constructor
/// returned, the most slot words a compact object of the prototype
/// needed). A stale handle only sizes another prototype's receivers.
pub(crate) type RecvSizes =
    std::collections::HashMap<u64, (u32, u8, u8), std::hash::BuildHasherDefault<WordHasher>>;

/// A hasher for handle bits (one multiplication).
#[derive(Default)]
pub(crate) struct WordHasher(u64);

impl std::hash::Hasher for WordHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(8) ^ u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    fn write_u64(&mut self, x: u64) {
        self.0 = (x ^ (x >> 29)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

/// A read-only view of an object: the slot-table cell's [`JsObject`], or a
/// snapshot of a compact object (see the module docs). Dereferences to a
/// [`JsObject`].
pub enum ObjView<'a> {
    /// A slot-table object (or a forwarded compact object's cell).
    Fat(&'a JsObject),
    /// A copy of a compact object's words.
    Snap(Box<JsObject>),
}

impl std::ops::Deref for ObjView<'_> {
    type Target = JsObject;
    #[inline(always)]
    fn deref(&self) -> &JsObject {
        match self {
            ObjView::Fat(o) => o,
            ObjView::Snap(o) => o,
        }
    }
}

impl std::fmt::Debug for ObjView<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        (**self).fmt(f)
    }
}

/// Counters of compact objects (`OXJS_GC_STATS=2`).
#[derive(Debug, Default)]
pub(crate) struct CompactCounters {
    /// Compact objects allocated for literals.
    pub(crate) literals: u64,
    /// Compact objects allocated as receivers.
    pub(crate) receivers: u64,
    /// Objects that would have been compact but were not (no compact
    /// shape for the prototype).
    pub(crate) declined: u64,
    /// Forwarded objects, by reason.
    pub(crate) forwarded: u64,
    /// ... because they outgrew their capacity.
    pub(crate) forwarded_capacity: u64,
    /// Property adds done in place.
    pub(crate) adds: u64,
    /// Snapshots made for read-only borrows (`Vm::obj`).
    pub(crate) snapshots: std::cell::Cell<u64>,
}

impl ObjRef {
    /// Whether this is a compact object's reference (see
    /// `docs/design-nursery.md` §3.3). Such an object may have been
    /// forwarded to a slot-table cell.
    #[inline(always)]
    pub fn is_compact(self) -> bool {
        self.0.is_compact()
    }
}

#[cold]
#[inline(never)]
fn stale_compact(r: ObjRef) -> ! {
    panic!("oxide-js-gc: use of a collected compact object {r:?} (missing root)")
}

impl Vm {
    /// Turns the allocation of compact objects on or off (on if the
    /// environment variable `OXJS_COMPACT` is `1`). Existing compact
    /// objects stay valid either way.
    pub fn set_compact(&mut self, on: bool) {
        self.compact_on = on;
    }

    /// Whether compact objects are allocated.
    pub fn compact(&self) -> bool {
        self.compact_on
    }

    /// The counters of the compact space and the number of forwarded
    /// compact objects.
    pub fn compact_stats(&self) -> (oxide_js_gc::CompactStats, u64) {
        (self.heap.compact().stats(), self.compact_counters.forwarded)
    }

    /// The counters of compact objects and of the compact space, as JSON
    /// (`OXJS_GC_STATS`).
    pub(crate) fn compact_stats_json(&self) -> String {
        let c = &self.compact_counters;
        let s = self.heap.compact().stats();
        format!(
            "{{\"literals\":{},\"receivers\":{},\"declined\":{},\"forwarded\":{},\"forwarded_capacity\":{},\"adds\":{},\"snapshots\":{},\"cells\":{},\"bytes\":{},\"refills\":{},\"fresh_blocks\":{},\"chunks\":{},\"blocks_in_use\":{},\"live_cells\":{},\"live_bytes\":{},\"blocks_freed\":{}}}",
            c.literals,
            c.receivers,
            c.declined,
            c.forwarded,
            c.forwarded_capacity,
            c.adds,
            c.snapshots.get(),
            s.allocated,
            s.allocated_words * 8,
            s.refills,
            s.fresh_blocks,
            s.chunks,
            s.blocks_in_use,
            s.live_cells,
            s.live_words * 8,
            s.blocks_freed,
        )
    }

    /// `CreateObject` at allocation site `site` of frame `fi`'s code (see
    /// [`oxide_js_bytecode::code::AllocSite`]); `props` is the literal's
    /// static size.
    #[inline]
    pub(crate) fn new_literal_object(&mut self, fi: usize, site: u32, props: u32) -> ObjRef {
        if let Some(s) = self.frames[fi].code.alloc.get(site as usize) {
            s.count.set(s.count.get().wrapping_add(1));
        }
        if self.compact_on {
            let cap = match props {
                0 => EMPTY_LITERAL_CAPACITY,
                oxide_js_bytecode::code::ALLOC_UNKNOWN => DEFAULT_CAPACITY,
                n => n as usize,
            };
            let p = self.intrinsics().object_prototype;
            if let Some(o) = self.c_alloc(Some(p), cap) {
                self.compact_counters.literals += 1;
                return o;
            }
        }
        self.new_object()
    }

    /// An ordinary receiver for `new` of bytecode function `code` with
    /// prototype `proto`: compact when enabled, sized from the code's
    /// receiver site.
    pub(crate) fn new_receiver(&mut self, code: &CodeBlock, proto: ObjRef) -> ObjRef {
        let s = &code.jit.receivers;
        s.count.set(s.count.get().wrapping_add(1));
        if self.compact_on {
            let cap = if s.poly.get() {
                // A site whose receivers end in different shapes (a class
                // factory's constructor serving every class): sized per
                // prototype instead, through a one-entry cache in the
                // site (valid while the sizing table's epoch is the same).
                let pb = proto.to_bits();
                let c = s.cache_cap.get();
                if c & 0xFF != 0
                    && s.cache_proto.get() == pb
                    && c >> 8 == self.recv_epoch & 0xFF_FFFF
                {
                    (c & 0xFF) as usize
                } else {
                    let cap = match self.recv_sizes.get(&pb) {
                        Some(e) if e.0 >= SIZED_AFTER => (usize::from(e.1) + RECEIVER_SLACK)
                            .max(usize::from(e.2) + RECEIVER_SLACK),
                        Some(e) => DEFAULT_CAPACITY.max(usize::from(e.2) + RECEIVER_SLACK),
                        None => DEFAULT_CAPACITY,
                    };
                    s.cache_proto.set(pb);
                    s.cache_cap
                        .set(((self.recv_epoch & 0xFF_FFFF) << 8) | cap.min(255) as u32);
                    cap
                }
            } else {
                let mut cap = if s.observed.get() >= SIZED_AFTER {
                    usize::from(s.slots.get()) + RECEIVER_SLACK
                } else {
                    DEFAULT_CAPACITY
                };
                if !self.recv_sizes.is_empty()
                    && let Some(e) = self.recv_sizes.get(&proto.to_bits())
                {
                    // Receivers of this prototype outgrew their capacity
                    // (properties added after the constructor).
                    cap = cap.max(usize::from(e.2) + RECEIVER_SLACK);
                }
                cap
            };
            // A constructor that stores more names than a compact cell
            // holds (gbemu's emulator object, with hundreds): its receivers
            // would be forwarded to slot-table cells soon after, and every
            // compiled access to them would go to the helpers (forwarded
            // cells fail the inline guards).
            if usize::from(s.stored_names_of(code)) <= oxide_js_gc::MAX_CAPACITY
                && let Some(o) = self.c_alloc(Some(proto), cap)
            {
                self.compact_counters.receivers += 1;
                return o;
            }
        }
        self.alloc_fresh(
            proto,
            ObjectKind::Ordinary,
            crate::shape::Elements::Dense(Vec::new()),
        )
    }

    /// A receiver `this` that a construct frame of `code` returned: its
    /// final state is recorded in the code's receiver site.
    #[inline]
    pub(crate) fn observe_receiver(&mut self, code: &CodeBlock, this: ObjRef) {
        let (slots, shape) = self.named_state(this);
        let site = &code.jit.receivers;
        site.observe(slots, shape);
        // Per prototype, about one return in 8 (picked by a hash of the
        // object, so that classes built in turn are all sampled): a hash
        // update per construction cost raytrace 4%.
        if site.poly.get()
            && self.compact_on
            && this.to_bits().wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 61 == 0
            && let Some(p) = self.proto_raw(this)
        {
            if self.recv_sizes.len() >= RECV_SIZES_MAX {
                self.recv_sizes.clear();
                self.recv_epoch = self.recv_epoch.wrapping_add(1);
            }
            let e = self.recv_sizes.entry(p.to_bits()).or_insert((0, 0, 0));
            e.0 = e.0.saturating_add(1);
            let s = u8::try_from(slots).unwrap_or(u8::MAX);
            if e.0 == SIZED_AFTER || s > e.1 {
                e.1 = e.1.max(s);
                self.recv_epoch = self.recv_epoch.wrapping_add(1);
            }
        }
    }

    /// Records that the instruction frame `fi` is at (its `pc` is past
    /// it) had a compact receiver (`JitInfo::SEEN_COMPACT`: the optimizing
    /// tier does not compile field operations for it yet).
    #[inline]
    pub(crate) fn note_compact(&self, fi: usize) {
        let f = &self.frames[fi];
        f.code.jit.note(
            f.pc.wrapping_sub(1),
            oxide_js_bytecode::code::JitInfo::SEEN_COMPACT,
        );
    }

    /// The named slot words and the shape of object `o` (in dictionary
    /// mode: the number of entries, and 0).
    pub(crate) fn named_state(&self, o: ObjRef) -> (u32, u32) {
        if let Some((w, h)) = self.c_unforwarded(o) {
            let _ = w;
            let s = header::shape(h);
            return (self.shapes.nslots(s), s);
        }
        let ob = self.obj(o);
        match ob.props.shape() {
            Some(s) => (self.shapes.nslots(s), s),
            None => (ob.props.summary(&self.shapes).named, 0),
        }
    }

    /// Allocates a compact object with prototype `proto`, no properties
    /// and room for `cap` slot words (rounded up to a size class); `None`
    /// if `cap` is too large or the shape table wants objects with this
    /// prototype in dictionary mode. In native code the object is rooted
    /// until the native call returns, as for [`Vm::alloc`]. Never
    /// collects.
    pub(crate) fn c_alloc(&mut self, proto: Option<ObjRef>, cap: usize) -> Option<ObjRef> {
        let Some(class) = class_for(cap.max(2)) else {
            self.compact_counters.declined += 1;
            return None;
        };
        let heap = &self.heap;
        let old = || proto.is_some_and(|p| heap.is_old(p.0));
        let Some(shape) = self.shapes.alloc_shape(0, proto, old) else {
            self.compact_counters.declined += 1;
            return None;
        };
        let cap = class_capacity(class);
        let epoch = (self.heap.stats().collections % 0xFFFF) as u32;
        let space = self.heap.compact_mut();
        let w = space.alloc(class);
        let flags = space.alloc_flags();
        let words = space.words_mut(w, 2 + cap);
        words[0] = header::make(shape, epoch, flags, cap);
        words[1] = proto.map_or(RawValue::Null, RawValue::Object).bits();
        words[2..].fill(RawValue::Undefined.bits());
        let r = ObjRef(Handle::from_parts(w as u32 | COMPACT_BIT, epoch));
        self.roots.push(Value::Object(r));
        Some(r)
    }

    /// The header of compact object `r`.
    ///
    /// # Panics
    /// If `r` is stale (its epoch does not match, or the cell is poisoned),
    /// as for a stale slot-table handle.
    #[inline]
    pub(crate) fn c_head(&self, r: ObjRef) -> u64 {
        match self.heap.compact().try_word(r.0.compact_word()) {
            Some(h)
                if header::epoch(h) == r.0.generation() & 0xFFFF
                    && header::shape(h) != header::POISON =>
            {
                h
            }
            _ => stale_compact(r),
        }
    }

    /// For a compact object that is not forwarded: its first word and its
    /// header. `None` for slot-table objects and forwarded ones.
    #[inline]
    pub(crate) fn c_unforwarded(&self, r: ObjRef) -> Option<(usize, u64)> {
        if !r.0.is_compact() {
            return None;
        }
        let h = self.c_head(r);
        (header::shape(h) != FORWARDED).then(|| (r.0.compact_word(), h))
    }

    /// The slot-table handle that holds object `r`: its own, or a
    /// forwarded compact object's cell; `None` for a compact object that
    /// is not forwarded.
    #[inline]
    pub(crate) fn fat_of(&self, r: ObjRef) -> Option<Handle> {
        if !r.0.is_compact() {
            return Some(r.0);
        }
        let h = self.c_head(r);
        if header::shape(h) != FORWARDED {
            return None;
        }
        let w = self.heap.compact().word(r.0.compact_word() + 1);
        Some(
            RawValue::from_word(w)
                .as_object()
                .expect("a forwarded compact object holds its cell")
                .0,
        )
    }

    /// The slot-table handle of object `r` for a mutable borrow: a compact
    /// object is forwarded first (see the module docs).
    #[inline]
    pub(crate) fn fat_mut(&mut self, r: ObjRef) -> Handle {
        match self.fat_of(r) {
            Some(h) => h,
            None => self.forward(r),
        }
    }

    /// Forwards compact object `r` (not forwarded yet) to a new slot-table
    /// cell and returns the cell's handle.
    #[cold]
    #[inline(never)]
    fn forward(&mut self, r: ObjRef) -> Handle {
        let w = r.0.compact_word();
        let h = self.c_head(r);
        let shape = header::shape(h);
        let n = self.shapes.nslots(shape) as usize;
        let mut words = [RawValue::Undefined; oxide_js_gc::MAX_CAPACITY];
        for (i, x) in words[..n].iter_mut().enumerate() {
            *x = RawValue::from_word(self.heap.compact().word(w + 2 + i));
        }
        let proto = RawValue::from_word(self.heap.compact().word(w + 1)).as_object();
        let props = PropertyMap::from_shape(&mut self.shapes, shape, &words[..n]);
        let mut ob = JsObject::new(proto, ObjectKind::Ordinary);
        ob.props = props;
        let fat = self.heap.alloc(Cell::Object(ob));
        // Compiled code may read the compact cell's words as an object of
        // this shape (a stable prototype level): they move, so the shape
        // breaks.
        self.shapes.leave(shape);
        // The compact cell now only refers to its cell (an old compact
        // cell must be traced by the next minor collection to keep a young
        // cell alive).
        let space = self.heap.compact_mut();
        space.barrier(w);
        let cap = header::capacity(h);
        let cell = space.words_mut(w, 2 + cap);
        cell[0] = header::with_shape(h, FORWARDED);
        cell[1] = RawValue::Object(ObjRef(fat)).bits();
        cell[2..].fill(RawValue::Undefined.bits());
        self.compact_counters.forwarded += 1;
        fat
    }

    /// A snapshot of compact object `r` (not forwarded) with header `h`.
    #[cold]
    #[inline(never)]
    pub(crate) fn c_snapshot(&self, r: ObjRef, h: u64) -> Box<JsObject> {
        let c = &self.compact_counters.snapshots;
        c.set(c.get() + 1);
        let w = r.0.compact_word();
        let shape = header::shape(h);
        let n = self.shapes.nslots(shape) as usize;
        let mut words = [RawValue::Undefined; oxide_js_gc::MAX_CAPACITY];
        for (i, x) in words[..n].iter_mut().enumerate() {
            *x = RawValue::from_word(self.heap.compact().word(w + 2 + i));
        }
        let proto = RawValue::from_word(self.heap.compact().word(w + 1)).as_object();
        let mut ob = JsObject::new(proto, ObjectKind::Ordinary);
        ob.props = PropertyMap::snapshot(shape, &words[..n]);
        Box::new(ob)
    }

    /// Slot word `i` of compact object (first word `w`, header `h`), if
    /// its shape has it.
    #[inline]
    pub(crate) fn c_slot(&self, w: usize, h: u64, i: u32) -> Option<RawValue> {
        (i < self.shapes.nslots(header::shape(h)))
            .then(|| RawValue::from_word(self.heap.compact().word(w + 2 + i as usize)))
    }

    /// Stores raw value `v` (valid) into slot word `i` (below the shape's
    /// `nslots`, checked by the caller) of the compact object at word `w`,
    /// through the write barrier: an old object that receives an object or
    /// a primitive-table entry (which is marked escaped) is remembered.
    #[inline]
    pub(crate) fn c_store(&mut self, w: usize, i: u32, v: RawValue) {
        match v.unpack() {
            Raw::Object(_) => {
                self.heap.compact_mut().barrier(w);
            }
            Raw::String(p) | Raw::Symbol(p) | Raw::BigInt(p) => {
                self.shapes.prims.escape(p);
                self.heap.compact_mut().barrier(w);
            }
            _ => {}
        }
        self.heap
            .compact_mut()
            .set_word(w + 2 + i as usize, v.bits());
    }

    /// Adds a data property to the compact object at word `w` (header
    /// `h`) by the transition from shape `from` (its shape) to `to`, which
    /// appends one slot word, with value `v` (valid). False (nothing done)
    /// if the object has no room: the caller's generic path forwards it.
    #[inline]
    pub(crate) fn c_add(
        &mut self,
        w: usize,
        h: u64,
        from: ShapeId,
        to: ShapeId,
        v: RawValue,
    ) -> bool {
        if header::shape(h) != from {
            return false;
        }
        let n = self.shapes.nslots(to);
        if n as usize > header::capacity(h) || n != self.shapes.nslots(from) + 1 {
            if n as usize > header::capacity(h) {
                self.c_overflow(w, n);
            }
            return false;
        }
        self.shapes.leave(from);
        self.c_store(w, n - 1, v);
        let space = self.heap.compact_mut();
        let h = space.word(w);
        space.set_word(w, header::with_shape(h, to));
        self.compact_counters.adds += 1;
        true
    }

    /// What inline caches check of receiver `o`, and its guard word: a
    /// compact object that is not forwarded is answered by the kind
    /// template (ordinary; its properties must be read with
    /// [`Vm::slot_of`], which [`Vm::ic_load_hit`] does) and its shape.
    #[inline]
    pub(crate) fn recv_view(&self, o: ObjRef) -> (ObjView<'_>, u32) {
        if let Some((_, h)) = self.c_unforwarded(o) {
            return (ObjView::Fat(&self.kind_template), header::shape(h));
        }
        let ob = self.obj(o);
        let g = ob.props.ic_guard();
        (ob, g)
    }

    /// The shape of live object `r` in shaped mode.
    #[inline]
    pub(crate) fn shape_of(&self, r: ObjRef) -> Option<ShapeId> {
        if let Some((_, h)) = self.c_unforwarded(r) {
            return Some(header::shape(h));
        }
        self.try_obj(r)?.props.shape()
    }

    /// Slot word `i` of shaped object `r` (see `PropertyMap::slot_raw`).
    /// Like any raw word, valid until the next safepoint.
    #[inline]
    pub fn slot_of(&self, r: ObjRef, i: u32) -> Option<RawValue> {
        if let Some((w, h)) = self.c_unforwarded(r) {
            return self.c_slot(w, h, i);
        }
        self.try_obj(r)?.props.slot_raw(i)
    }

    /// `[[Set]]` of an own data property, or the addition of one, on a
    /// compact object (first word `w`, header `h`) that is its own
    /// receiver, in place: `Some(true)` when done, `None` when the generic
    /// path must handle it (elements, accessors, read-only properties, a
    /// prototype chain that does not allow the addition, no room: the
    /// generic path forwards the object where needed).
    pub(crate) fn c_set(
        &mut self,
        w: usize,
        h: u64,
        key: &crate::value::PropertyKey,
        v: &Value,
    ) -> Option<bool> {
        use crate::shape::attrs;
        if matches!(key, crate::value::PropertyKey::Index(_)) {
            return None;
        }
        let shape = header::shape(h);
        if let Some((i, a)) = self.shapes.own_slot(shape, key) {
            if a & (attrs::ACCESSOR | attrs::WRITABLE) != attrs::WRITABLE {
                return None;
            }
            let r = self.shapes.prims.raw_heap(v);
            self.c_store(w, i, r);
            return Some(true);
        }
        let n = self.shapes.nslots(shape);
        if n as usize >= header::capacity(h) {
            self.c_overflow(w, n + 1);
            return None;
        }
        let proto = self.c_proto(w);
        if !self.chain_allows_add(proto, key) {
            return None;
        }
        let to = self.shapes.add_shape(shape, key, attrs::WEC)?;
        debug_assert_eq!(self.shapes.nslots(to), n + 1);
        let r = self.shapes.prims.raw_heap(v);
        self.c_store(w, n, r);
        let space = self.heap.compact_mut();
        let hd = space.word(w);
        space.set_word(w, header::with_shape(hd, to));
        self.compact_counters.adds += 1;
        Some(true)
    }

    /// The shape of `o` if it is a compact object that is not forwarded
    /// (ordinary, shaped, without elements: its own keys are its shape's).
    pub fn compact_shape(&self, o: ObjRef) -> Option<ShapeId> {
        self.c_unforwarded(o).map(|(_, h)| header::shape(h))
    }

    /// The prototype of object `o` (of a compact object without a
    /// snapshot).
    #[inline]
    pub(crate) fn proto_raw(&self, o: ObjRef) -> Option<ObjRef> {
        match self.c_unforwarded(o) {
            Some((w, _)) => self.c_proto(w),
            None => self.obj(o).proto,
        }
    }

    /// CreateDataProperty of a named key on a compact object (first word
    /// `w`, header `h`), in place: `Some(true)` when done (a new property
    /// with room for it, or an existing writable, enumerable, configurable
    /// data property), `None` when the generic path must handle it (it
    /// forwards the object where needed). Object literals define their
    /// properties this way when their site has no transition yet (the
    /// first object of a shape, a prototype literal run once).
    pub(crate) fn c_define(
        &mut self,
        w: usize,
        h: u64,
        key: &crate::value::PropertyKey,
        v: &Value,
    ) -> Option<bool> {
        use crate::shape::attrs;
        if matches!(key, crate::value::PropertyKey::Index(_)) {
            return None;
        }
        let shape = header::shape(h);
        if let Some((i, a)) = self.shapes.own_slot(shape, key) {
            if a != attrs::WEC {
                return None;
            }
            let r = self.shapes.prims.raw_heap(v);
            self.c_store(w, i, r);
            return Some(true);
        }
        let n = self.shapes.nslots(shape);
        if n as usize >= header::capacity(h) {
            self.c_overflow(w, n + 1);
            return None;
        }
        let to = self.shapes.add_shape(shape, key, attrs::WEC)?;
        debug_assert_eq!(self.shapes.nslots(to), n + 1);
        let r = self.shapes.prims.raw_heap(v);
        self.c_store(w, n, r);
        let space = self.heap.compact_mut();
        let hd = space.word(w);
        space.set_word(w, header::with_shape(hd, to));
        self.compact_counters.adds += 1;
        Some(true)
    }

    /// The compact object at word `w` needs `need` slot words, more than
    /// its capacity (the caller forwards it): counted, and its prototype's
    /// receivers sized for that many from now on where they are sized per
    /// prototype (properties added after the constructor).
    #[cold]
    fn c_overflow(&mut self, w: usize, need: u32) {
        self.compact_counters.forwarded_capacity += 1;
        if let Some(p) = self.c_proto(w) {
            if self.recv_sizes.len() >= RECV_SIZES_MAX {
                self.recv_sizes.clear();
            }
            let e = self.recv_sizes.entry(p.to_bits()).or_insert((0, 0, 0));
            e.2 = e.2.max(u8::try_from(need).unwrap_or(u8::MAX));
            self.recv_epoch = self.recv_epoch.wrapping_add(1);
        }
    }

    /// The prototype of compact object (first word `w`).
    #[inline]
    pub(crate) fn c_proto(&self, w: usize) -> Option<ObjRef> {
        RawValue::from_word(self.heap.compact().word(w + 1)).as_object()
    }
}

/// Reports the handles of a compact cell's words (the second word, then
/// the slots): objects are marked, primitive-table entries recorded (see
/// [`crate::heap::trace_raw_cell`]).
pub(crate) fn trace_compact_words(words: &[u64], t: &mut oxide_js_gc::Tracer) {
    for &x in words {
        crate::heap::trace_raw_cell(&RawValue::from_word(x), t);
    }
}
