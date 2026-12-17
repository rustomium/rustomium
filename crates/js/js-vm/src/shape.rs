//! Hidden classes ("shapes") with transition trees, and object property
//! storage.
//!
//! An object's named properties live either in a *shaped* layout — the
//! shape maps keys to slot indices and attributes and is shared by all
//! objects that added the same keys in the same order — or, after deletes,
//! attribute changes or many properties, in a per-object *dictionary*.
//! Inline caches remember `(shape, slot)` pairs (see `ic.rs`).
//!
//! Shaped storage is 8-byte slot words, the first [`INLINE_SLOTS`] of them
//! in the object's cell (`docs/design-nursery.md` §10); see
//! [`PropertyMap`].

use std::collections::BTreeMap;

use oxide_js_bytecode::hash::FastHashMap as HashMap;

use crate::value::{JsStr, ObjRef, PropertyKey, RawValue, Value};

/// Attribute bits.
pub mod attrs {
    /// `[[Writable]]`.
    pub const WRITABLE: u8 = 1;
    /// `[[Enumerable]]`.
    pub const ENUMERABLE: u8 = 2;
    /// `[[Configurable]]`.
    pub const CONFIGURABLE: u8 = 4;
    /// Accessor property.
    pub const ACCESSOR: u8 = 8;
    /// Writable, enumerable, configurable data property.
    pub const WEC: u8 = WRITABLE | ENUMERABLE | CONFIGURABLE;
    /// Writable, configurable, non-enumerable (built-in methods).
    pub const WC: u8 = WRITABLE | CONFIGURABLE;
}

/// A property value: data or accessor pair (the API form; see
/// [`PropertyMap`] for how named properties are stored).
#[derive(Clone, Debug)]
#[repr(u8)]
pub enum Slot {
    /// `[[Value]]`.
    Data(Value) = 0,
    /// `[[Get]]` / `[[Set]]`.
    Accessor(Option<ObjRef>, Option<ObjRef>) = 1,
}

/// A property's storage out of line (a dictionary entry, a sparse
/// element) and the form lookups return: [`Slot`] with a raw data value
/// (strings, symbols and BigInts are entries of the VM's primitive table,
/// see `docs/design-optjit.md` §16). Layout defined for the baseline JIT
/// (see [`crate::jit::JitLayout`]), which reads dictionary entries.
///
/// The named properties of an object in shaped mode are not stored in this
/// form but as 8-byte words (see [`PropertyMap`]).
#[derive(Clone, Copy, Debug)]
#[repr(u8)]
pub enum RawSlot {
    /// `[[Value]]`.
    Data(RawValue) = 0,
    /// `[[Get]]` / `[[Set]]`.
    Accessor(AccessorPair) = 1,
}

/// An accessor property's getter and setter, packed into 12 bytes (handle
/// indices, then 16-bit generations, `0xFFFF` for none; see
/// [`oxide_js_gc::MAX_GENERATION`]) so that a [`RawSlot`] takes 16 bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct AccessorPair {
    index: [u32; 2],
    generation: [u16; 2],
}

impl AccessorPair {
    const NONE: u16 = 0xFFFF;

    /// A pair of `getter` and `setter`.
    #[inline]
    pub fn new(getter: Option<ObjRef>, setter: Option<ObjRef>) -> AccessorPair {
        let part = |o: Option<ObjRef>| match o {
            Some(o) => (o.0.index(), o.0.generation() as u16),
            None => (0, AccessorPair::NONE),
        };
        let (gi, gg) = part(getter);
        let (si, sg) = part(setter);
        AccessorPair {
            index: [gi, si],
            generation: [gg, sg],
        }
    }

    #[inline]
    fn get(&self, i: usize) -> Option<ObjRef> {
        (self.generation[i] != AccessorPair::NONE).then(|| {
            ObjRef(oxide_js_gc::Handle::from_parts(
                self.index[i],
                u32::from(self.generation[i]),
            ))
        })
    }

    /// The getter.
    #[inline]
    pub fn getter(&self) -> Option<ObjRef> {
        self.get(0)
    }

    /// The setter.
    #[inline]
    pub fn setter(&self) -> Option<ObjRef> {
        self.get(1)
    }

    /// The pair held by the two words of an accessor property in shaped
    /// storage (see [`PropertyMap`]): each an object or `undefined`.
    /// `None` if a word is anything else (the words are not an accessor's).
    #[inline]
    pub fn from_words(getter: RawValue, setter: RawValue) -> Option<AccessorPair> {
        let part = |w: RawValue| match w.as_object() {
            Some(o) => Some(Some(o)),
            None if w.is_undefined() => Some(None),
            None => None,
        };
        Some(AccessorPair::new(part(getter)?, part(setter)?))
    }

    /// The two words of the pair in shaped storage: getter, setter.
    #[inline]
    pub fn words(&self) -> [RawValue; 2] {
        let word = |o: Option<ObjRef>| o.map_or(RawValue::Undefined, RawValue::Object);
        [word(self.getter()), word(self.setter())]
    }
}

impl std::fmt::Debug for AccessorPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Accessor({:?}, {:?})", self.getter(), self.setter())
    }
}

const _: () = assert!(std::mem::size_of::<RawSlot>() == 16);
// Shaped storage: a header word, the inline words and the overflow word.
const _: () = assert!(std::mem::size_of::<Named>() == 8 * (INLINE_SLOTS + 2));

impl Shapes {
    /// Offset of the primitive table (for the JIT layout).
    pub(crate) fn prims_offset() -> usize {
        std::mem::offset_of!(Shapes, prims)
    }

    /// The storage form of `s` (a string, symbol or BigInt is entered in
    /// the primitive table and marked escaped: the caller stores it into a
    /// cell that passed the write barrier for it).
    #[inline]
    pub(crate) fn raw_slot(&mut self, s: Slot) -> RawSlot {
        match s {
            Slot::Data(v) => RawSlot::Data(self.prims.raw_heap(&v)),
            Slot::Accessor(g, s) => RawSlot::Accessor(AccessorPair::new(g, s)),
        }
    }

    /// The API form of `s`.
    #[inline]
    pub(crate) fn slot_val(&self, s: &RawSlot) -> Slot {
        match s {
            RawSlot::Data(r) => Slot::Data(self.prims.val(r)),
            RawSlot::Accessor(p) => Slot::Accessor(p.getter(), p.setter()),
        }
    }
}

/// Identifies a shape.
pub type ShapeId = u32;

/// Maximum named properties in shaped mode.
const MAX_SHAPED: usize = 64;

/// Maximum named properties in shaped mode for properties added by name
/// in the source (`o.x = …`, object literals; see `Shapes::named_store`):
/// objects built that way are records with a fixed layout, while objects
/// that grow through computed keys are usually used as dictionaries.
const MAX_SHAPED_NAMED: usize = 512;

/// Entries of the shape lookup cache (a power of two).
const LOOKUP_CACHE: usize = 4096;

/// A lookup cache entry: shape, key (kept alive, compared by identity)
/// and slot (`u32::MAX` = absent).
type LookupEntry = Option<(ShapeId, crate::value::JsStr, u32)>;

/// Entries of the transition cache (a power of two).
const TRANSITION_CACHE: usize = 1024;

/// A transition cache entry: from, key (kept alive, compared by
/// identity), attributes, to.
type TransitionEntry = Option<(ShapeId, crate::value::JsStr, u8, ShapeId)>;

/// The transition cache entry of (`from`, `key`, `a`).
#[inline]
fn transition_hash(from: ShapeId, key: &crate::value::JsStr, a: u8) -> usize {
    ((from as usize).wrapping_mul(0x9E37_79B9) ^ (key.addr() >> 4) ^ (usize::from(a) << 7))
        & (TRANSITION_CACHE - 1)
}

/// Shapes of at most this many properties are searched by a scan; longer
/// chains keep a key index.
const SMALL_SHAPE: usize = 8;

/// A shape: the first `len` properties of a [`Chain`], and a prototype.
///
/// The *canonical* shapes (the transition tree from root 0) are the
/// shapes of objects with a null prototype; a *prototype shape* is a
/// canonical shape's properties with another prototype (see
/// [`Shapes::with_proto`]): it shares the canonical shape's chain and has
/// transitions of its own, to prototype shapes of the same prototype.
#[derive(Debug)]
struct Shape {
    chain: u32,
    len: u32,
    /// The canonical shape with these properties (itself for a canonical
    /// shape).
    layout: ShapeId,
    /// The prototype's handle bits ([`NO_PROTO`] for null). Weak: objects
    /// of this shape keep the prototype alive through their own `proto`
    /// field (see `Shapes::prune_protos`).
    proto: u64,
    /// Slot words objects of this shape have: one per data property, two
    /// per accessor (see [`PropertyMap`]).
    nslots: u32,
    /// The transitions after the first.
    transitions: HashMap<(PropertyKey, u8), ShapeId>,
    /// The first transition made from this shape (most shapes have only
    /// it), found by key identity without hashing the key (see
    /// [`Shapes::cached_transition`]); not in `transitions`.
    first: Option<(PropertyKey, u8, ShapeId)>,
    /// The enumerable string keys, in order, as values (see
    /// [`Shapes::enum_keys`]), made on first use.
    /// Whether any key is a symbol, with them.
    enum_keys: std::cell::OnceCell<(std::rc::Rc<[Value]>, bool)>,
    /// Stable-shape state (`docs/design-jsir.md` §7.4): [`UNWATCHED`],
    /// [`STABLE`] or [`BROKEN`].
    stable: std::cell::Cell<u8>,
}

/// A shape nobody watches ([`Shapes::mark_stable`]).
const UNWATCHED: u8 = 0;
/// A watched shape no object has left yet.
const STABLE: u8 = 1;
/// A watched shape an object left (never stable again).
const BROKEN: u8 = 2;

/// A property list shared by the shapes along a transition chain (like
/// V8's descriptor arrays): adding a property to the shape at the end of
/// its chain appends to the chain, so building an object of `n` properties
/// costs O(n) memory instead of one copy of the list per intermediate
/// shape. A transition from a shape in the middle of a chain (a branch)
/// copies that shape's prefix into a new chain. Keys are distinct within a
/// chain (attribute changes and deletions switch objects to dictionary
/// mode).
#[derive(Debug, Default)]
struct Chain {
    props: Vec<(PropertyKey, u8)>,
    /// The first slot word of each property (parallel to `props`): its
    /// position plus the number of accessors before it.
    slots: Vec<u32>,
    /// Slot words of all of `props`.
    nslots: u32,
    /// The length of each string key (parallel to `props`; `u32::MAX` for
    /// a symbol): a scan by content skips keys of another length without
    /// reading their strings.
    lens: Vec<u32>,
    /// Position of each key, kept once the chain is longer than
    /// [`SMALL_SHAPE`] (the key at position `i` belongs to the shapes with
    /// `len > i`).
    index: HashMap<PropertyKey, u32>,
}

impl Chain {
    fn push(&mut self, key: PropertyKey, a: u8) {
        self.lens.push(key_len(&key));
        self.props.push((key, a));
        self.slots.push(self.nslots);
        self.nslots += slot_words(a);
        let len = self.props.len();
        if len > SMALL_SHAPE {
            if self.index.len() + 1 == len {
                self.index
                    .insert(self.props[len - 1].0.clone(), (len - 1) as u32);
            } else {
                self.index = self
                    .props
                    .iter()
                    .enumerate()
                    .map(|(i, (k, _))| (k.clone(), i as u32))
                    .collect();
            }
        }
    }
}

/// The length a [`Chain`] records for `key`.
#[inline]
fn key_len(key: &PropertyKey) -> u32 {
    match key {
        PropertyKey::String(s) => u32::try_from(s.len()).unwrap_or(u32::MAX - 1),
        _ => u32::MAX,
    }
}

/// Slot words of a property with attributes `a` in shaped storage.
#[inline]
fn slot_words(a: u8) -> u32 {
    if a & attrs::ACCESSOR != 0 { 2 } else { 1 }
}

/// The shape table (owned by the VM; shapes are never freed).
///
/// Lookups of string keys go through a direct-mapped cache keyed by
/// (shape, key string identity), which saves hashing the key on the
/// non-inline-cached paths (keyed access, prototype walks, built-ins).
pub struct Shapes {
    shapes: Vec<Shape>,
    chains: Vec<Chain>,
    cache: std::cell::RefCell<Box<[LookupEntry]>>,
    /// Transitions of shapes with more than one, by key identity (see
    /// [`Shapes::cached_transition`]).
    tcache: std::cell::RefCell<Box<[TransitionEntry]>>,
    /// Set while the interpreter performs a store of a property named in
    /// the source (raises the shaped-mode limit to `MAX_SHAPED_NAMED`).
    pub named_store: std::cell::Cell<bool>,
    /// Recycled slot and element buffers (kept here because every change
    /// of a property map has the shape table at hand).
    pub(crate) bufs: crate::pool::Bufs,
    /// The primitive table (kept here so that every property map access
    /// can decode and encode raw slots; `docs/design-optjit.md` §16).
    pub(crate) prims: crate::prims::Prims,
    /// The last dictionary layout version handed out (see
    /// [`PropertyMap::ic_guard_assign`]).
    dict_versions: std::cell::Cell<u32>,
    /// The prototype shapes: (canonical layout, prototype bits) to shape.
    by_proto: HashMap<(ShapeId, u64), ShapeId>,
    /// A direct-mapped cache of `by_proto` (layout, prototype bits,
    /// shape); entries never go stale (shape ids and handle bits are never
    /// reused).
    pcache: std::cell::RefCell<Box<[(ShapeId, u64, ShapeId)]>>,
    /// Live prototype shapes created by `[[SetPrototypeOf]]`, per
    /// canonical layout (see [`Shapes::set_proto_shape`]; decremented when
    /// [`Shapes::prune_protos`] empties one).
    proto_churn: HashMap<ShapeId, u32>,
    /// The live prototype shapes counted in `proto_churn`.
    churned: HashMap<ShapeId, ()>,
    /// Prototype shapes emptied because their prototype died (see
    /// [`Shapes::prune_protos`]).
    dead_proto_shapes: usize,
    /// The emptied prototype shapes the memory guard counts: those not
    /// explained by the death of a realm (see [`Shapes::prune_protos`]).
    guard_dead: usize,
    /// The memory guard's soft and hard limits on `guard_dead` (see
    /// [`Shapes::alloc_shape`]).
    guard_limits: (usize, usize),
    /// Objects the memory guard sent to dictionary mode instead of giving
    /// them a new prototype shape (see [`Shapes::alloc_shape`]).
    guard_dicts: usize,
    /// Objects the churn guard sent to dictionary mode on a prototype
    /// change (see [`Shapes::set_proto_shape`]).
    churn_dicts: usize,
    /// Nesting depth of realm setup by native code (see
    /// [`PropertyMap::start_building`]).
    pub(crate) building: u32,
    /// Stable shapes that broke since the last [`Shapes::take_broken`].
    broken: std::cell::RefCell<Vec<ShapeId>>,
    /// Incremented whenever a stable shape breaks (compiled code compares
    /// it with the epoch its dependencies were validated at).
    stable_epoch: std::cell::Cell<u64>,
    /// The layout of each shape, by id (`Shape::layout`), as a dense table
    /// for compiled code (`docs/design-jsir.md` §14.17).
    layouts: Vec<ShapeId>,
    /// The address of `layouts`' buffer (updated when it grows; read by
    /// compiled code at [`Shapes::layouts_offset`]).
    layouts_ptr: std::cell::Cell<usize>,
}

/// `Shape::proto` of a null prototype (never the bits of a handle: a
/// generation is at most `oxide_js_gc::MAX_GENERATION`).
pub const NO_PROTO: u64 = u64::MAX;

/// Entries of the prototype shape cache (a power of two).
const PROTO_CACHE: usize = 512;

/// Live prototype shapes one canonical layout may have through
/// `[[SetPrototypeOf]]` before objects of that layout whose prototype is
/// changed go to dictionary mode instead.
const MAX_PROTO_CHURN: u32 = 64;

/// Counted emptied prototype shapes (`Shapes::guard_dead`) after which
/// only old prototypes (ones that survived a collection) get new
/// prototype shapes; objects given a young prototype that has no shape of
/// their layout yet go to dictionary mode (see [`Shapes::alloc_shape`]).
const MAX_DEAD_PROTO_SHAPES: usize = 1 << 18;

/// Counted emptied prototype shapes after which no prototype gets new
/// prototype shapes.
const HARD_DEAD_PROTO_SHAPES: usize = 1 << 20;

/// Emptied prototype shapes the memory guard does not count per realm
/// freed by the same collection: the prototype shapes of the realm's
/// prototype objects (a window realm leaves about 1 000 after
/// `PropertyMap::start_building`, its scripts' classes and objects add
/// theirs). The records are still kept (ids are not reused), so this
/// bounds the guard's blind spot to a constant per realm, like the
/// realm's own record in `Vm::realms`.
const REALM_PROTO_SHAPES: usize = 1 << 14;

/// Properties an object being built in realm setup may get along
/// prototype shapes before it is built in dictionary mode instead (see
/// [`PropertyMap::start_building`]): functions (`length`, `name`,
/// `prototype`) stay shaped.
const BUILD_SHAPED: usize = 3;

/// The handle bits of `proto` as `Shape::proto` holds them.
#[inline]
pub fn proto_bits(proto: Option<ObjRef>) -> u64 {
    proto.map_or(NO_PROTO, ObjRef::to_bits)
}

/// Bit 31 of an inline-cache guard word: the word is a dictionary layout
/// version, not a shape id (see [`PropertyMap::ic_guard`]).
pub const DICT_GUARD: u32 = 0x8000_0000;

/// Dictionary positions an inline cache can hold (16 bits of a site head).
const MAX_IC_DICT_SLOT: usize = 0xFFFF;

impl std::fmt::Debug for Shapes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shapes")
            .field("len", &self.shapes.len())
            .field("chains", &self.chains.len())
            .finish()
    }
}

impl Default for Shapes {
    fn default() -> Self {
        let s = Shapes {
            shapes: vec![Shape {
                chain: 0,
                len: 0,
                layout: 0,
                proto: NO_PROTO,
                nslots: 0,
                transitions: HashMap::default(),
                first: None,
                enum_keys: Default::default(),
                stable: Default::default(),
            }],
            chains: vec![Chain::default()],
            cache: std::cell::RefCell::new(vec![None; LOOKUP_CACHE].into_boxed_slice()),
            tcache: std::cell::RefCell::new(vec![None; TRANSITION_CACHE].into_boxed_slice()),
            named_store: std::cell::Cell::new(false),
            bufs: crate::pool::Bufs::default(),
            prims: Default::default(),
            dict_versions: std::cell::Cell::new(0),
            by_proto: HashMap::default(),
            pcache: std::cell::RefCell::new(vec![(u32::MAX, 0, 0); PROTO_CACHE].into_boxed_slice()),
            proto_churn: HashMap::default(),
            churned: HashMap::default(),
            dead_proto_shapes: 0,
            guard_dead: 0,
            guard_limits: (MAX_DEAD_PROTO_SHAPES, HARD_DEAD_PROTO_SHAPES),
            guard_dicts: 0,
            churn_dicts: 0,
            building: 0,
            broken: Default::default(),
            stable_epoch: std::cell::Cell::new(0),
            layouts: vec![0],
            layouts_ptr: std::cell::Cell::new(0),
        };
        s.layouts_ptr.set(s.layouts.as_ptr() as usize);
        s
    }
}

impl Shapes {
    /// The properties of shape `shape`, in order.
    #[inline]
    fn props(&self, shape: ShapeId) -> &[(PropertyKey, u8)] {
        let sh = &self.shapes[shape as usize];
        &self.chains[sh.chain as usize].props[..sh.len as usize]
    }

    /// The slot words of the longest shape on the transition chain of
    /// `shape`: how many named slots objects that got this shape have
    /// grown to so far (a hint for sizing overflow buffers).
    #[inline]
    fn chain_slots(&self, shape: ShapeId) -> usize {
        self.chains[self.shapes[shape as usize].chain as usize].nslots as usize
    }

    /// The slot words objects of shape `shape` have (one per data
    /// property, two per accessor).
    #[inline]
    pub fn nslots(&self, shape: ShapeId) -> u32 {
        self.shapes[shape as usize].nslots
    }

    /// The first slot word and the attributes of the property at position
    /// `pos` of shape `shape`.
    #[inline]
    fn slot_at(&self, shape: ShapeId, pos: u32) -> (u32, u8) {
        let chain = &self.chains[self.shapes[shape as usize].chain as usize];
        (chain.slots[pos as usize], chain.props[pos as usize].1)
    }

    /// Position of `key` among the properties of shape `shape` (see
    /// [`Shapes::slot_at`] for its slot).
    #[inline]
    fn find(&self, shape: ShapeId, key: &PropertyKey) -> Option<u32> {
        let sh = &self.shapes[shape as usize];
        let len = sh.len;
        let chain = &self.chains[sh.chain as usize];
        if len as usize <= SMALL_SHAPE {
            // Small shapes: a scan beats hashing the key. One pass over the
            // per-chain lengths (no key is read unless its length matches),
            // comparing a candidate by identity first (names from the same
            // script are one string, interned per compilation unit), then by
            // content. A key that is absent, the case of every property add,
            // costs one pass instead of two.
            let len = len as usize;
            let n = key_len(key);
            let props = &chain.props[..len];
            return match key {
                PropertyKey::String(s) => chain.lens[..len]
                    .iter()
                    .zip(props)
                    .position(|(&l, (k, _))| {
                        l == n
                            && match k {
                                PropertyKey::String(t) => t.ptr_eq(s) || t.units() == s.units(),
                                _ => false,
                            }
                    })
                    .map(|i| i as u32),
                _ => props.iter().position(|(k, _)| k == key).map(|i| i as u32),
            };
        }
        let PropertyKey::String(s) = key else {
            return chain.index.get(key).copied().filter(|&i| i < len);
        };
        let h = ((shape as usize).wrapping_mul(0x9E37_79B9) ^ (s.addr() >> 4)) & (LOOKUP_CACHE - 1);
        if let Ok(c) = self.cache.try_borrow()
            && let Some((cs, ck, slot)) = &c[h]
            && *cs == shape
            && ck.ptr_eq(s)
        {
            return (*slot != u32::MAX).then_some(*slot);
        }
        let r = chain.index.get(key).copied().filter(|&i| i < len);
        if let Ok(mut c) = self.cache.try_borrow_mut() {
            c[h] = Some((shape, s.clone(), r.unwrap_or(u32::MAX)));
        }
        r
    }

    /// The transition from `from` by `key` and `a`, if it exists.
    #[inline]
    fn cached_transition(&self, from: ShapeId, key: &PropertyKey, a: u8) -> Option<ShapeId> {
        let sh = self.shapes.get(from as usize)?;
        if let Some((k, fa, to)) = &sh.first
            && *fa == a
            && match (k, key) {
                // Names of one script are one string: no hashing, no
                // reading of the strings.
                (PropertyKey::String(x), PropertyKey::String(y)) => x.ptr_eq(y),
                (PropertyKey::String(_), _) => false,
                _ => k == key,
            }
        {
            return Some(*to);
        }
        // The first transition is not in the table (most shapes have no
        // other): compared by content when the identity test missed.
        let first = || match &sh.first {
            Some((k, fa, to)) if *fa == a && k == key => Some(*to),
            _ => None,
        };
        if sh.transitions.is_empty() {
            return first();
        }
        let PropertyKey::String(s) = key else {
            return sh
                .transitions
                .get(&(key.clone(), a))
                .copied()
                .or_else(first);
        };
        // Shapes with several transitions (the root shape, shapes of
        // records built in different orders): a direct-mapped cache by
        // (shape, key identity, attributes) saves hashing the key's code
        // units. Transitions never change, so an entry never goes stale.
        let h = transition_hash(from, s, a);
        if let Ok(c) = self.tcache.try_borrow()
            && let Some((cf, ck, ca, to)) = &c[h]
            && *cf == from
            && *ca == a
            && ck.ptr_eq(s)
        {
            return Some(*to);
        }
        let to = sh
            .transitions
            .get(&(key.clone(), a))
            .copied()
            .or_else(first)?;
        if let Ok(mut c) = self.tcache.try_borrow_mut() {
            c[h] = Some((from, s.clone(), a, to));
        }
        Some(to)
    }

    fn transition(&mut self, from: ShapeId, key: &PropertyKey, a: u8) -> ShapeId {
        if let Some(s) = self.cached_transition(from, key, a) {
            return s;
        }
        let (chain, len, nslots, layout, proto) = {
            let base = &self.shapes[from as usize];
            (base.chain, base.len, base.nslots, base.layout, base.proto)
        };
        if layout != from {
            // A prototype shape: the canonical transition with the same
            // prototype.
            let to = self.transition(layout, key, a);
            let id = self.proto_shape(to, proto);
            // A transition out of a stable shape: objects can leave it.
            self.leave(from);
            let base = &mut self.shapes[from as usize];
            if base.first.is_none() {
                base.first = Some((key.clone(), a, id));
            } else {
                base.transitions.insert((key.clone(), a), id);
            }
            return id;
        }
        let chain = if self.chains[chain as usize].props.len() == len as usize {
            // The end of its chain: extend the chain.
            self.chains[chain as usize].push(key.clone(), a);
            chain
        } else {
            // A branch: a new chain starting with this shape's properties.
            let mut c = Chain::default();
            c.props.reserve(len as usize + 1);
            for (k, at) in &self.chains[chain as usize].props[..len as usize] {
                c.push(k.clone(), *at);
            }
            c.push(key.clone(), a);
            self.chains.push(c);
            (self.chains.len() - 1) as u32
        };
        let id = self.shapes.len() as ShapeId;
        // Shape ids stay below `DICT_GUARD` (a shape takes far more than
        // two bytes, so the table cannot get there).
        assert!(id < DICT_GUARD, "shape table overflow");
        self.shapes.push(Shape {
            chain,
            len: len + 1,
            layout: id,
            proto: NO_PROTO,
            nslots: nslots + slot_words(a),
            transitions: HashMap::default(),
            first: None,
            enum_keys: Default::default(),
            stable: Default::default(),
        });
        self.note_layout();
        self.leave(from);
        let base = &mut self.shapes[from as usize];
        if base.first.is_none() {
            base.first = Some((key.clone(), a, id));
        } else {
            base.transitions.insert((key.clone(), a), id);
        }
        id
    }

    /// Marks `shape` stable (`docs/design-jsir.md` §7.4): optimized code may
    /// assume that an object which has it keeps it, as long as no object
    /// leaves it (a new transition out of it, dictionary mode, a rebuilt
    /// map, a prototype change: each breaks it, [`Shapes::stable_epoch`]
    /// moves on and the shape goes to [`Shapes::take_broken`]). Refused
    /// (false) for a shape with a transition out of it already or one that
    /// broke before.
    pub fn mark_stable(&self, shape: ShapeId) -> bool {
        let Some(sh) = self.shapes.get(shape as usize) else {
            return false;
        };
        match sh.stable.get() {
            STABLE => true,
            UNWATCHED if sh.first.is_none() && sh.transitions.is_empty() => {
                sh.stable.set(STABLE);
                true
            }
            _ => false,
        }
    }

    /// Whether `shape` is stable (marked and not broken since).
    pub fn is_stable(&self, shape: ShapeId) -> bool {
        self.shapes
            .get(shape as usize)
            .is_some_and(|s| s.stable.get() == STABLE)
    }

    /// An object leaves `shape` (or may from now on): a stable shape breaks.
    pub(crate) fn leave(&self, shape: ShapeId) {
        if let Some(sh) = self.shapes.get(shape as usize)
            && sh.stable.get() == STABLE
        {
            sh.stable.set(BROKEN);
            self.broken.borrow_mut().push(shape);
            self.stable_epoch.set(self.stable_epoch.get() + 1);
        }
    }

    /// The stable shapes broken since the last call.
    pub fn take_broken(&self) -> Vec<ShapeId> {
        std::mem::take(&mut *self.broken.borrow_mut())
    }

    /// The number of stable shapes broken so far.
    pub fn stable_epoch(&self) -> u64 {
        self.stable_epoch.get()
    }

    /// Records the layout of the shape just pushed in the dense table.
    #[inline]
    fn note_layout(&mut self) {
        let l = self.shapes.last().map_or(0, |s| s.layout);
        self.layouts.push(l);
        self.layouts_ptr.set(self.layouts.as_ptr() as usize);
    }

    /// Offset within `Shapes` of the address of the dense layout table
    /// (a `usize`; entry `i`, a `u32`, is the layout of shape `i`), for
    /// compiled code.
    pub(crate) fn layouts_offset() -> usize {
        std::mem::offset_of!(Shapes, layouts_ptr)
    }

    /// Offset of the stable epoch (a `u64`) within `Shapes`, for compiled
    /// code.
    pub(crate) fn stable_epoch_offset() -> usize {
        std::mem::offset_of!(Shapes, stable_epoch)
    }

    /// The shape reached from `from` by adding `key` with attributes `a`,
    /// if that transition exists.
    pub fn lookup_transition(&self, from: ShapeId, key: &PropertyKey, a: u8) -> Option<ShapeId> {
        self.cached_transition(from, key, a)
    }

    /// The shape reached from `from` by adding `key` with attributes `a`
    /// (created if needed).
    pub fn transition_to(&mut self, from: ShapeId, key: &PropertyKey, a: u8) -> ShapeId {
        self.transition(from, key, a)
    }

    /// A new shape with the properties of `from` that no transition leads
    /// to (objects with it are told apart from those with `from`; see the
    /// pending `prototype` of closures in `call.rs`).
    pub fn fork(&mut self, from: ShapeId) -> ShapeId {
        let (layout, proto) = {
            let base = &self.shapes[from as usize];
            (base.layout, base.proto)
        };
        let base = &self.shapes[layout as usize];
        let id = self.shapes.len() as ShapeId;
        let sh = Shape {
            chain: base.chain,
            len: base.len,
            layout: id,
            proto: NO_PROTO,
            nslots: base.nslots,
            transitions: HashMap::default(),
            first: None,
            enum_keys: Default::default(),
            stable: Default::default(),
        };
        self.shapes.push(sh);
        self.note_layout();
        self.proto_shape(id, proto)
    }

    /// The canonical shape with the properties of `shape` (the shape of
    /// an object with those properties and a null prototype). Two shapes
    /// with the same layout differ only in their prototype.
    #[inline]
    pub fn layout(&self, shape: ShapeId) -> ShapeId {
        self.shapes[shape as usize].layout
    }

    /// The prototype of the objects of shape `shape`. The handle is not
    /// kept alive by the shape: it is live while an object has the shape.
    #[inline]
    pub fn proto(&self, shape: ShapeId) -> Option<ObjRef> {
        let bits = self.shapes[shape as usize].proto;
        (bits != NO_PROTO).then(|| ObjRef::from_bits(bits))
    }

    /// The prototype bits ([`proto_bits`]) of shape `shape`.
    #[inline]
    pub fn proto_bits_of(&self, shape: ShapeId) -> u64 {
        self.shapes[shape as usize].proto
    }

    /// The shape with the properties of `shape` and prototype `proto`
    /// (created if needed).
    #[inline]
    pub fn with_proto(&mut self, shape: ShapeId, proto: Option<ObjRef>) -> ShapeId {
        let bits = proto_bits(proto);
        let sh = &self.shapes[shape as usize];
        if sh.proto == bits {
            return shape;
        }
        self.proto_shape(sh.layout, bits)
    }

    /// The shape of an object with prototype `proto` and no properties,
    /// if it exists (read only: what `alloc_shape(0, proto, ..)` returns
    /// without making a new shape).
    pub fn empty_shape_with_proto(&self, proto: Option<ObjRef>) -> Option<ShapeId> {
        self.find_proto_shape(0, proto_bits(proto))
    }

    /// The shape of canonical `layout` with prototype bits `bits`, if it
    /// exists.
    #[inline]
    fn find_proto_shape(&self, layout: ShapeId, bits: u64) -> Option<ShapeId> {
        if bits == NO_PROTO {
            return Some(layout);
        }
        let h = (u64::from(layout).wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ bits.wrapping_mul(0xC2B2_AE3D_27D4_EB4F))
            >> (64 - PROTO_CACHE.trailing_zeros());
        let h = h as usize;
        if let Ok(c) = self.pcache.try_borrow()
            && c[h].0 == layout
            && c[h].1 == bits
        {
            return Some(c[h].2);
        }
        let s = *self.by_proto.get(&(layout, bits))?;
        if let Ok(mut c) = self.pcache.try_borrow_mut() {
            c[h] = (layout, bits, s);
        }
        Some(s)
    }

    /// The shape of canonical `layout` with prototype bits `bits`
    /// (created if needed).
    fn proto_shape(&mut self, layout: ShapeId, bits: u64) -> ShapeId {
        if let Some(s) = self.find_proto_shape(layout, bits) {
            return s;
        }
        let base = &self.shapes[layout as usize];
        let id = self.shapes.len() as ShapeId;
        assert!(id < DICT_GUARD, "shape table overflow");
        let sh = Shape {
            chain: base.chain,
            len: base.len,
            layout,
            proto: bits,
            nslots: base.nslots,
            transitions: HashMap::default(),
            first: None,
            enum_keys: Default::default(),
            stable: Default::default(),
        };
        self.shapes.push(sh);
        self.note_layout();
        self.by_proto.insert((layout, bits), id);
        id
    }

    /// The shape for a new object that was built with shape `shape` and
    /// has prototype `proto` (also for [`Vm::set_proto_raw`], which built-ins
    /// and embedders use to set up objects); `None` when the memory guard
    /// says that the object should start in dictionary mode. `old` says
    /// whether `proto` survived a collection; it is asked only when the
    /// guard is up.
    ///
    /// The guard bounds the shape records that dead prototypes leave
    /// behind (ids are never reused, see [`Shapes::prune_protos`]): past
    /// the soft limit of counted emptied prototype shapes, a young
    /// prototype gets no new shape (the churn the guard is for:
    /// `Object.create(fresh)` in a loop, where every prototype dies
    /// young), while an old one (a realm's prototypes, a class that stayed)
    /// still does; past the hard limit, none does.
    ///
    /// [`Vm::set_proto_raw`]: crate::Vm::set_proto_raw
    #[inline]
    pub(crate) fn alloc_shape(
        &mut self,
        shape: ShapeId,
        proto: Option<ObjRef>,
        old: impl FnOnce() -> bool,
    ) -> Option<ShapeId> {
        let bits = proto_bits(proto);
        let sh = &self.shapes[shape as usize];
        if sh.proto == bits {
            return Some(shape);
        }
        let layout = sh.layout;
        if let Some(s) = self.find_proto_shape(layout, bits) {
            return Some(s);
        }
        if self.guard_dead > self.guard_limits.0 && !self.guard_allows(old) {
            self.guard_dicts += 1;
            return None;
        }
        Some(self.proto_shape(layout, bits))
    }

    /// Past the guard's soft limit: whether a prototype that survived a
    /// collection (`old`) may still get a new shape.
    #[cold]
    fn guard_allows(&self, old: impl FnOnce() -> bool) -> bool {
        self.guard_dead <= self.guard_limits.1 && old()
    }

    /// The first slot word and the attributes of own property `key` of the
    /// objects of shape `shape`.
    #[inline]
    pub fn own_slot(&self, shape: ShapeId, key: &PropertyKey) -> Option<(u32, u8)> {
        let pos = self.find(shape, key)?;
        Some(self.slot_at(shape, pos))
    }

    /// The shape after adding named property `key` (which the shape lacks)
    /// with attributes `a` to an object of shape `shape`, as
    /// `PropertyMap::put_named_raw` does it; `None` when such an object
    /// would go to dictionary mode instead.
    pub fn add_shape(&mut self, shape: ShapeId, key: &PropertyKey, a: u8) -> Option<ShapeId> {
        let n = self.shapes[shape as usize].len as usize;
        (n < MAX_SHAPED || (n < MAX_SHAPED_NAMED && self.named_store.get()))
            .then(|| self.transition(shape, key, a))
    }

    /// The shape an object of shape `shape` gets when `[[SetPrototypeOf]]`
    /// gives it prototype `proto`; `None` when the layout has too many
    /// live prototype shapes made that way, or the memory guard is up
    /// (see [`Shapes::alloc_shape`]), and the object goes to dictionary
    /// mode instead.
    fn set_proto_shape(&mut self, shape: ShapeId, proto: Option<ObjRef>) -> Option<ShapeId> {
        let bits = proto_bits(proto);
        let sh = &self.shapes[shape as usize];
        if sh.proto == bits {
            return Some(shape);
        }
        let layout = sh.layout;
        if let Some(s) = self.find_proto_shape(layout, bits) {
            return Some(s);
        }
        if self.guard_dead > self.guard_limits.0 {
            self.guard_dicts += 1;
            return None;
        }
        let n = self.proto_churn.entry(layout).or_insert(0);
        if *n >= MAX_PROTO_CHURN {
            self.churn_dicts += 1;
            return None;
        }
        *n += 1;
        let s = self.proto_shape(layout, bits);
        self.churned.insert(s, ());
        Some(s)
    }

    /// After a full collection: forgets the prototype shapes whose
    /// prototype died (`live` says which handle bits are live objects) and
    /// frees what they hold. No object has such a shape (an object keeps
    /// its prototype alive), and no transition of a live shape leads to
    /// one; the shape records stay (ids are never reused).
    ///
    /// `freed_realms` realms were freed by the collection: up to
    /// `REALM_PROTO_SHAPES` emptied shapes per freed realm are the
    /// realm's own prototypes dying with it, not churn, and the memory
    /// guard does not count them (one VM hosts every frame of a page; a
    /// benchmark harness creates a realm per test).
    pub fn prune_protos(&mut self, live: impl Fn(u64) -> bool, freed_realms: usize) {
        let mut dead = Vec::new();
        self.by_proto.retain(|&(_, bits), &mut s| {
            let keep = live(bits);
            if !keep {
                dead.push(s);
            }
            keep
        });
        self.dead_proto_shapes += dead.len();
        self.guard_dead += dead
            .len()
            .saturating_sub(freed_realms.saturating_mul(REALM_PROTO_SHAPES));
        for s in dead {
            if self.churned.remove(&s).is_some() {
                let layout = self.shapes[s as usize].layout;
                if let Some(n) = self.proto_churn.get_mut(&layout) {
                    *n = n.saturating_sub(1);
                    if *n == 0 {
                        self.proto_churn.remove(&layout);
                    }
                }
            }
            let sh = &mut self.shapes[s as usize];
            sh.transitions = HashMap::default();
            sh.first = None;
            sh.enum_keys = Default::default();
        }
    }

    /// Prototype shapes: those of live prototypes, and those emptied
    /// because their prototype died.
    pub fn proto_shape_counts(&self) -> (usize, usize) {
        (self.by_proto.len(), self.dead_proto_shapes)
    }

    /// The emptied prototype shapes the memory guard counts (see
    /// [`Shapes::prune_protos`]).
    pub fn guard_dead(&self) -> usize {
        self.guard_dead
    }

    /// Sets the memory guard's soft and hard limits on counted emptied
    /// prototype shapes (see [`Shapes::alloc_shape`]; for tests).
    #[doc(hidden)]
    pub fn set_guard_limits(&mut self, soft: usize, hard: usize) {
        self.guard_limits = (soft, hard.max(soft));
    }

    /// Objects the memory guard on emptied prototype shapes sent to
    /// dictionary mode so far.
    pub fn guard_dicts(&self) -> usize {
        self.guard_dicts
    }

    /// Objects the churn guard sent to dictionary mode on a prototype
    /// change so far.
    pub fn churn_dicts(&self) -> usize {
        self.churn_dicts
    }

    /// Approximate bytes held by the shape table: the shapes and their
    /// transition tables, the shared property lists and their key indexes,
    /// the lookup cache, and the recycled slot and element buffers.
    pub fn heap_bytes(&self) -> usize {
        use std::mem::size_of;
        let mut bytes = self.shapes.capacity() * size_of::<Shape>()
            + self.chains.capacity() * size_of::<Chain>()
            + self.layouts.capacity() * size_of::<ShapeId>()
            + LOOKUP_CACHE * size_of::<LookupEntry>()
            + TRANSITION_CACHE * size_of::<TransitionEntry>()
            + PROTO_CACHE * size_of::<(ShapeId, u64, ShapeId)>()
            + hash_bytes(
                self.by_proto.capacity(),
                size_of::<((ShapeId, u64), ShapeId)>(),
            )
            + hash_bytes(self.proto_churn.capacity(), size_of::<(ShapeId, u32)>())
            + hash_bytes(self.churned.capacity(), size_of::<ShapeId>())
            + self.bufs.held_bytes();
        for sh in &self.shapes {
            bytes += hash_bytes(
                sh.transitions.capacity(),
                size_of::<((PropertyKey, u8), ShapeId)>(),
            );
            if let Some((k, _)) = sh.enum_keys.get() {
                bytes += 16 + k.len() * size_of::<Value>();
            }
        }
        for c in &self.chains {
            bytes += c.props.capacity() * size_of::<(PropertyKey, u8)>()
                + (c.slots.capacity() + c.lens.capacity()) * size_of::<u32>()
                + hash_bytes(c.index.capacity(), size_of::<(PropertyKey, u32)>());
        }
        bytes
    }

    /// The keys and attributes of the properties of shape `shape`, in
    /// order (an accessor's attributes have [`attrs::ACCESSOR`]).
    #[inline]
    pub fn shape_props(&self, shape: ShapeId) -> &[(PropertyKey, u8)] {
        self.props(shape)
    }

    /// The first slot word of the property at position `pos` of shape
    /// `shape` (see [`PropertyMap::slot_raw`]).
    #[inline]
    pub fn shape_slot(&self, shape: ShapeId, pos: u32) -> u32 {
        self.slot_at(shape, pos).0
    }

    /// The enumerable string keys of shape `shape`, in property order:
    /// what for-in visits of an object with this shape and no elements
    /// (the enum cache; shapes are immutable, so it never goes stale).
    pub fn enum_keys(&self, shape: ShapeId) -> std::rc::Rc<[Value]> {
        self.enum_cache(shape).0.clone()
    }

    /// [`Shapes::enum_keys`], and whether the shape has keys the list
    /// leaves out (a symbol, or a key that is not enumerable).
    pub fn enum_cache(&self, shape: ShapeId) -> &(std::rc::Rc<[Value]>, bool) {
        // Kept on the canonical shape (the keys do not depend on the
        // prototype).
        let shape = self.shapes[shape as usize].layout;
        self.shapes[shape as usize].enum_keys.get_or_init(|| {
            let props = self.props(shape);
            let keys = props
                .iter()
                .filter(|(k, a)| a & attrs::ENUMERABLE != 0 && !k.is_symbol())
                .map(|(k, _)| k.to_value())
                .collect();
            let partial = props
                .iter()
                .any(|(k, a)| k.is_symbol() || a & attrs::ENUMERABLE == 0);
            (keys, partial)
        })
    }

    /// The shape table's numbers as JSON (for `OXJS_GC_STATS`, printed
    /// when the VM is dropped and when a collection frees a realm):
    /// shapes, property chains, prototype shapes (live and emptied, see
    /// [`Shapes::prune_protos`]), the emptied ones the memory guard counts,
    /// the objects the memory guard and the churn guard sent to dictionary
    /// mode (see `Shapes::alloc_shape`, `Shapes::set_proto_shape`),
    /// approximate bytes.
    pub fn stats_json(&self) -> String {
        format!(
            "{{\"shapes\":{},\"chains\":{},\"proto_shapes\":{},\"dead_proto_shapes\":{},\"guard_dead\":{},\"guard_dicts\":{},\"churn_dicts\":{},\"bytes\":{}}}",
            self.shapes.len(),
            self.chains.len(),
            self.by_proto.len(),
            self.dead_proto_shapes,
            self.guard_dead,
            self.guard_dicts,
            self.churn_dicts,
            self.heap_bytes()
        )
    }

    /// Number of shapes created.
    pub fn len(&self) -> usize {
        self.shapes.len()
    }

    /// Always false (the root shape exists).
    pub fn is_empty(&self) -> bool {
        false
    }
}

#[derive(Debug, Default)]
struct Dict {
    entries: Vec<Option<(PropertyKey, u8, RawSlot)>>,
    index: HashMap<PropertyKey, usize>,
    /// Changes whenever entry positions change (inline caches keep
    /// positions), and when an entry is removed or changes its attributes
    /// or kind (compiled code reads an entry guarded by the epoch alone).
    epoch: u32,
    /// The layout version inline caches guard on (see
    /// [`PropertyMap::ic_guard`]): a number no other dictionary layout of
    /// the VM has, given out when a cache first needs one, or 0 (none).
    /// Reset by every change of the layout: a key added or removed, an
    /// entry's attributes or kind (data / accessor) changed, positions
    /// moved. Writing the value of a data entry keeps it.
    version: std::cell::Cell<u32>,
    /// Built in dictionary mode during realm setup, to go back to shaped
    /// mode when the setup ends (see [`PropertyMap::start_building`]).
    rebuild: bool,
}

impl Clone for Dict {
    /// A copy without a layout version: versions are per object (a
    /// version also implies the object's prototype).
    fn clone(&self) -> Dict {
        Dict {
            entries: self.entries.clone(),
            index: self.index.clone(),
            epoch: self.epoch,
            version: std::cell::Cell::new(0),
            rebuild: false,
        }
    }
}

impl Dict {
    fn compact(&mut self) {
        if self.entries.len() > 16 && self.index.len() * 2 < self.entries.len() {
            self.entries.retain(Option::is_some);
            self.version.set(0);
            self.epoch = self.epoch.wrapping_add(1);
            self.index.clear();
            for (i, e) in self.entries.iter().enumerate() {
                if let Some((k, _, _)) = e {
                    self.index.insert(k.clone(), i);
                }
            }
        }
    }
}

/// Approximate bytes of a hash table with `capacity` entries of `entry`
/// bytes (buckets are a power of two at 7/8 load, one control byte each).
pub(crate) fn hash_bytes(capacity: usize, entry: usize) -> usize {
    if capacity == 0 {
        return 0;
    }
    let buckets = (capacity * 8 / 7).next_power_of_two();
    buckets * (entry + 1)
}

/// Named slot words kept in the object's cell (see [`PropertyMap`]).
pub const INLINE_SLOTS: usize = 6;

/// The slot words beyond [`INLINE_SLOTS`]: out of line and boxed, so that
/// the objects without them (most) pay one word for the possibility.
#[allow(clippy::box_collection)]
type Overflow = Option<Box<Vec<RawValue>>>;

/// Named property storage (layout defined for the baseline JIT, see
/// [`crate::jit::JitLayout`]).
///
/// Shaped storage is `len` slot *words* (8 bytes each): the first
/// [`INLINE_SLOTS`] in `inline` (the unused ones hold `undefined`), the
/// rest in `overflow`, which holds exactly `len - INLINE_SLOTS` words
/// when there are any (an empty buffer may stay behind otherwise). `len`
/// is the shape's [`Shapes::nslots`]. Which words are a data property's
/// value and which are an accessor's getter and setter is the shape's to
/// say.
#[derive(Debug, Clone)]
#[repr(u8)]
enum Named {
    Shaped {
        len: u16,
        shape: ShapeId,
        inline: [RawValue; INLINE_SLOTS],
        overflow: Overflow,
    } = 0,
    Dict(Box<Dict>) = 1,
}

/// Slot word `i` of shaped storage.
#[inline]
fn word(
    len: u16,
    inline: &[RawValue; INLINE_SLOTS],
    overflow: &Overflow,
    i: u32,
) -> Option<RawValue> {
    let i = i as usize;
    if i >= usize::from(len) {
        return None;
    }
    if i < INLINE_SLOTS {
        Some(inline[i])
    } else {
        overflow.as_ref()?.get(i - INLINE_SLOTS).copied()
    }
}

/// Slot word `i` of shaped storage, mutably.
#[inline]
fn word_mut<'a>(
    len: u16,
    inline: &'a mut [RawValue; INLINE_SLOTS],
    overflow: &'a mut Overflow,
    i: u32,
) -> Option<&'a mut RawValue> {
    let i = i as usize;
    if i >= usize::from(len) {
        return None;
    }
    if i < INLINE_SLOTS {
        Some(&mut inline[i])
    } else {
        overflow.as_mut()?.get_mut(i - INLINE_SLOTS)
    }
}

/// Appends slot word `v` to shaped storage (`hint`: the words the object
/// is expected to reach, see [`Shapes::chain_slots`]).
#[inline]
fn push_word(
    bufs: &mut crate::pool::Bufs,
    hint: usize,
    len: &mut u16,
    inline: &mut [RawValue; INLINE_SLOTS],
    overflow: &mut Overflow,
    v: RawValue,
) {
    let i = usize::from(*len);
    if i < INLINE_SLOTS {
        inline[i] = v;
    } else {
        push_overflow(bufs, hint, overflow, v);
    }
    *len += 1;
}

#[cold]
fn push_overflow(bufs: &mut crate::pool::Bufs, hint: usize, overflow: &mut Overflow, v: RawValue) {
    let ov = match overflow {
        Some(ov) => ov,
        None => overflow.insert(bufs.overflow_box()),
    };
    bufs.slots
        .reserve_toward(ov, 1, hint.saturating_sub(INLINE_SLOTS));
    ov.push(v);
}

/// The pair in slot words `i` and `i + 1` of shaped storage.
#[inline]
fn pair(
    len: u16,
    inline: &[RawValue; INLINE_SLOTS],
    overflow: &Overflow,
    i: u32,
) -> Option<AccessorPair> {
    AccessorPair::from_words(
        word(len, inline, overflow, i)?,
        word(len, inline, overflow, i + 1)?,
    )
}

/// Integer-indexed storage.
///
/// The layout is defined (`repr(u8)`) for the baseline JIT (see
/// [`crate::jit::JitLayout`]).
#[derive(Debug, Clone)]
#[repr(u8)]
pub enum Elements {
    /// Plain data properties with default attributes (raw values, see
    /// [`RawSlot`]); holes are `RawValue::Empty`.
    Dense(Vec<RawValue>) = 0,
    /// Arbitrary attributes.
    Sparse(BTreeMap<u32, (u8, RawSlot)>) = 1,
}

/// A [`PropertyMap`] as the collector's statistics see it
/// ([`PropertyMap::summary`]).
#[derive(Debug, Clone, Copy)]
pub(crate) struct PropSummary {
    /// Named slot words of a shaped map (one per data property, two per
    /// accessor), entries of a dictionary.
    pub(crate) named: u32,
    /// The shape (`None`: dictionary mode).
    pub(crate) shape: Option<ShapeId>,
    /// Accessor properties (named and indexed).
    pub(crate) accessors: u32,
    /// Indexed properties (the length of dense elements, holes included).
    pub(crate) elements: u32,
    /// Whether the elements are sparse.
    pub(crate) sparse: bool,
    /// Bytes of the named storage out of line (the overflow buffer of a
    /// shaped map with more than [`INLINE_SLOTS`] words, or the
    /// dictionary).
    pub(crate) named_bytes: usize,
    /// Bytes of the element storage.
    pub(crate) element_bytes: usize,
}

/// Property storage of an object.
///
/// Named properties in shaped mode are 8-byte slot words ([`RawValue`]s):
/// a data property takes one, an accessor two adjacent ones (the getter,
/// then the setter, each an object or `undefined`). The shape gives each
/// key its first word ([`PropertyMap::shaped_slot`]) and says through the
/// attribute bit [`attrs::ACCESSOR`] which kind it is, so a slot index is
/// not a property's position once an accessor precedes it. The first
/// [`INLINE_SLOTS`] words are in the object's cell, the rest in an
/// overflow buffer. Dictionary entries and sparse elements hold
/// [`RawSlot`]s.
#[derive(Debug, Clone)]
pub struct PropertyMap {
    named: Named,
    /// Indexed properties.
    pub elements: Elements,
}

impl Default for PropertyMap {
    fn default() -> Self {
        PropertyMap {
            named: Named::Shaped {
                len: 0,
                shape: 0,
                inline: [RawValue::Undefined; INLINE_SLOTS],
                overflow: None,
            },
            elements: Elements::Dense(Vec::new()),
        }
    }
}

/// Bytes of an overflow buffer.
fn overflow_bytes(overflow: &Overflow) -> usize {
    use std::mem::size_of;
    overflow.as_ref().map_or(0, |v| {
        size_of::<Vec<RawValue>>() + v.capacity() * size_of::<RawValue>()
    })
}

impl PropertyMap {
    /// Approximate bytes this map owns out of line (overflow slots or the
    /// dictionary, and the elements).
    pub fn heap_bytes(&self) -> usize {
        use std::mem::size_of;
        let named = match &self.named {
            Named::Shaped { overflow, .. } => overflow_bytes(overflow),
            Named::Dict(d) => {
                size_of::<Dict>()
                    + d.entries.capacity() * size_of::<Option<(PropertyKey, u8, RawSlot)>>()
                    + hash_bytes(d.index.capacity(), size_of::<(PropertyKey, usize)>())
            }
        };
        let elements = match &self.elements {
            Elements::Dense(v) => v.capacity() * size_of::<RawValue>(),
            Elements::Sparse(m) => m.len() * (size_of::<(u32, (u8, RawSlot))>() + 16),
        };
        named + elements
    }

    /// Calls `f` with every string key of a dictionary-mode map.
    pub fn for_each_dict_key(&self, mut f: impl FnMut(&JsStr)) {
        if let Named::Dict(d) = &self.named {
            for (k, _, _) in d.entries.iter().flatten() {
                if let PropertyKey::String(s) = k {
                    f(s);
                }
            }
        }
    }

    /// What the collector's statistics read of the map (see
    /// `crate::gcstats`).
    pub(crate) fn summary(&self, shapes: &Shapes) -> PropSummary {
        use std::mem::size_of;
        let accessor = |s: &RawSlot| u32::from(matches!(s, RawSlot::Accessor(_)));
        let (named, shape, mut accessors, named_bytes) = match &self.named {
            Named::Shaped {
                len,
                shape,
                overflow,
                ..
            } => (
                usize::from(*len),
                Some(*shape),
                // Two words per accessor.
                u32::from(*len).saturating_sub(shapes.shapes[*shape as usize].len),
                overflow_bytes(overflow),
            ),
            Named::Dict(d) => (
                d.index.len(),
                None,
                d.entries.iter().flatten().map(|e| accessor(&e.2)).sum(),
                size_of::<Dict>()
                    + d.entries.capacity() * size_of::<Option<(PropertyKey, u8, RawSlot)>>()
                    + hash_bytes(d.index.capacity(), size_of::<(PropertyKey, usize)>()),
            ),
        };
        let (elements, sparse, element_bytes) = match &self.elements {
            Elements::Dense(v) => (v.len(), false, v.capacity() * size_of::<RawValue>()),
            Elements::Sparse(m) => {
                accessors += m.values().map(|e| accessor(&e.1)).sum::<u32>();
                (
                    m.len(),
                    true,
                    m.len() * (size_of::<(u32, (u8, RawSlot))>() + 16),
                )
            }
        };
        PropSummary {
            named: named as u32,
            shape,
            accessors,
            elements: elements as u32,
            sparse,
            named_bytes,
            element_bytes,
        }
    }

    /// Gives a new object's map the shape for the object's prototype
    /// `proto` (see [`Shapes::with_proto`]): maps are built with shapes of
    /// templates, which may have another prototype. Called before the
    /// object is published (`Vm::alloc`).
    /// (`old`: whether `proto` survived a collection, see
    /// [`Shapes::alloc_shape`].)
    #[inline]
    pub(crate) fn rebase(
        &mut self,
        shapes: &mut Shapes,
        proto: Option<ObjRef>,
        old: impl FnOnce() -> bool,
    ) {
        if let Named::Shaped { shape, .. } = &mut self.named {
            if shapes.shapes[*shape as usize].proto == proto_bits(proto) {
                return;
            }
            match shapes.alloc_shape(*shape, proto, old) {
                Some(s) => *shape = s,
                None => self.make_dict(shapes),
            }
        }
    }

    /// Moves the map to the shape for prototype `proto` after the
    /// object's prototype changed: another shape, or dictionary mode when
    /// a guard says so; a dictionary's layout version is reset (a version
    /// implies the prototype too). `churn`: a change by
    /// `[[SetPrototypeOf]]`, under the churn guard of
    /// [`Shapes::set_proto_shape`]; otherwise one by built-ins and
    /// embedders setting up objects (`Vm::set_proto_raw`), which is an
    /// allocation for the guards ([`Shapes::alloc_shape`], `old` as
    /// there).
    pub(crate) fn set_proto(
        &mut self,
        shapes: &mut Shapes,
        proto: Option<ObjRef>,
        churn: bool,
        old: impl FnOnce() -> bool,
    ) {
        match &mut self.named {
            Named::Shaped { shape, .. } => {
                shapes.leave(*shape);
                let s = if churn {
                    shapes.set_proto_shape(*shape, proto)
                } else {
                    shapes.alloc_shape(*shape, proto, old)
                };
                match s {
                    Some(s) => *shape = s,
                    None => self.make_dict(shapes),
                }
            }
            Named::Dict(d) => d.version.set(0),
        }
    }

    /// Makes every property non-configurable, and read-only if `frozen`,
    /// with another shape instead of dictionary mode: the one with the same
    /// keys in the same order and the new attributes (the slots stay where
    /// they are). Only for a map in shaped mode without elements and
    /// without accessors, of at most [`MAX_SHAPED`] properties; returns
    /// whether it did. `proto` is the object's prototype, `old` as in
    /// [`Shapes::alloc_shape`].
    pub(crate) fn restrict(
        &mut self,
        shapes: &mut Shapes,
        frozen: bool,
        proto: Option<ObjRef>,
        old: impl FnOnce() -> bool,
    ) -> bool {
        if !self.dense().is_some_and(Vec::is_empty) {
            return false;
        }
        let Named::Shaped { shape, .. } = &mut self.named else {
            return false;
        };
        let off = attrs::CONFIGURABLE | if frozen { attrs::WRITABLE } else { 0 };
        let props = shapes.props(*shape);
        if props.len() > MAX_SHAPED || props.iter().any(|(_, a)| a & attrs::ACCESSOR != 0) {
            return false;
        }
        if props.iter().all(|(_, a)| a & off == 0) {
            return true;
        }
        let props = props.to_vec();
        let mut to = 0;
        for (k, a) in &props {
            to = shapes.transition(to, k, a & !off);
        }
        let Some(to) = shapes.alloc_shape(to, proto, old) else {
            return false;
        };
        shapes.leave(*shape);
        *shape = to;
        true
    }

    /// Realm setup by native code (`Vm::begin_building`) is about to add
    /// own property `key` with attributes `a` (the accessor bit set for an
    /// accessor). An object of a prototype shape that already has
    /// [`BUILD_SHAPED`] properties and would get a new prototype shape
    /// for it (a realm's prototype objects, namespaces and constructors:
    /// one shape per member, all dead when the realm dies) goes to
    /// dictionary mode now and back to shaped mode when the setup ends
    /// ([`PropertyMap::finish_building`]), along the canonical transitions
    /// that all realms share: one prototype shape per object instead of
    /// one per member. Returns whether it did (the caller remembers the
    /// object).
    pub(crate) fn start_building(&mut self, shapes: &mut Shapes, key: &PropertyKey, a: u8) -> bool {
        let Named::Shaped { shape, .. } = &self.named else {
            return false;
        };
        let shape = *shape;
        let sh = &shapes.shapes[shape as usize];
        if sh.layout == shape
            || (sh.len as usize) < BUILD_SHAPED
            || matches!(key, PropertyKey::Index(_))
            || shapes.lookup_transition(shape, key, a).is_some()
            || shapes.find(shape, key).is_some()
        {
            return false;
        }
        self.make_dict(shapes);
        if let Named::Dict(d) = &mut self.named {
            d.rebuild = true;
        }
        true
    }

    /// An empty map in dictionary mode that
    /// [`PropertyMap::finish_building`] turns into shaped mode (for a
    /// class's constructor and prototype, see `Vm::create_class`).
    pub(crate) fn building() -> PropertyMap {
        PropertyMap {
            named: Named::Dict(Box::new(Dict {
                rebuild: true,
                ..Dict::default()
            })),
            elements: Elements::Dense(Vec::new()),
        }
    }

    /// The end of realm setup for an object that
    /// [`PropertyMap::start_building`] put in dictionary mode: back to
    /// shaped mode, with the canonical shape of its properties (in order)
    /// and prototype `proto`, unless it has more properties than shaped
    /// mode holds or the memory guard refuses the shape (`old` as in
    /// [`Shapes::alloc_shape`]).
    pub(crate) fn finish_building(
        &mut self,
        shapes: &mut Shapes,
        proto: Option<ObjRef>,
        old: impl FnOnce() -> bool,
    ) {
        let Named::Dict(d) = &mut self.named else {
            return;
        };
        if !std::mem::take(&mut d.rebuild) || d.index.len() > MAX_SHAPED {
            return;
        }
        let mut layout = 0;
        for (k, a, slot) in d.entries.iter().flatten() {
            let a = match slot {
                RawSlot::Data(_) => a & !attrs::ACCESSOR,
                RawSlot::Accessor(_) => a | attrs::ACCESSOR,
            };
            layout = shapes.transition(layout, k, a);
        }
        let Some(shape) = shapes.alloc_shape(layout, proto, old) else {
            return;
        };
        let hint = shapes.chain_slots(shape);
        let mut len = 0;
        let mut inline = [RawValue::Undefined; INLINE_SLOTS];
        let mut overflow = None;
        for (_, _, slot) in d.entries.iter().flatten() {
            match slot {
                RawSlot::Data(v) => {
                    push_word(
                        &mut shapes.bufs,
                        hint,
                        &mut len,
                        &mut inline,
                        &mut overflow,
                        *v,
                    );
                }
                RawSlot::Accessor(p) => {
                    for v in p.words() {
                        push_word(
                            &mut shapes.bufs,
                            hint,
                            &mut len,
                            &mut inline,
                            &mut overflow,
                            v,
                        );
                    }
                }
            }
        }
        debug_assert_eq!(u32::from(len), shapes.nslots(shape));
        self.named = Named::Shaped {
            len,
            shape,
            inline,
            overflow,
        };
    }

    /// Whether the map is in dictionary mode.
    pub fn is_dict(&self) -> bool {
        matches!(self.named, Named::Dict(_))
    }

    /// A map of shape `shape`, which has no slot words (an object without
    /// own named properties), and elements `elements`.
    #[inline(always)]
    pub(crate) fn empty_of_shape(shape: ShapeId, elements: Elements) -> PropertyMap {
        PropertyMap {
            named: Named::Shaped {
                len: 0,
                shape,
                inline: [RawValue::Undefined; INLINE_SLOTS],
                overflow: None,
            },
            elements,
        }
    }

    /// Shaped storage with shape `shape` and its slot words, in order
    /// ([`Shapes::nslots`] of them: one per data property, the getter and
    /// the setter of an accessor; valid storage, escaped if they are
    /// primitive table entries).
    #[inline]
    pub fn from_shape(shapes: &mut Shapes, shape: ShapeId, words: &[RawValue]) -> PropertyMap {
        assert_eq!(
            words.len(),
            shapes.nslots(shape) as usize,
            "slot words of a shape"
        );
        let mut inline = [RawValue::Undefined; INLINE_SLOTS];
        let n = words.len().min(INLINE_SLOTS);
        inline[..n].copy_from_slice(&words[..n]);
        let overflow = (words.len() > INLINE_SLOTS).then(|| {
            let mut ov = shapes.bufs.overflow_box();
            let rest = &words[INLINE_SLOTS..];
            shapes.bufs.slots.reserve(&mut ov, rest.len());
            ov.extend_from_slice(rest);
            ov
        });
        PropertyMap {
            named: Named::Shaped {
                len: words.len() as u16,
                shape,
                inline,
                overflow,
            },
            elements: Elements::Dense(Vec::new()),
        }
    }
}

impl PropertyMap {
    /// Shaped storage with shape `shape` and slot words `words`
    /// ([`Shapes::nslots`] of them) for a snapshot of a compact object
    /// (`crate::compact`): no buffer comes from the pools, since the
    /// snapshot is dropped without them.
    pub(crate) fn snapshot(shape: ShapeId, words: &[RawValue]) -> PropertyMap {
        let mut inline = [RawValue::Undefined; INLINE_SLOTS];
        let n = words.len().min(INLINE_SLOTS);
        inline[..n].copy_from_slice(&words[..n]);
        #[allow(clippy::box_collection)]
        let overflow =
            (words.len() > INLINE_SLOTS).then(|| Box::new(words[INLINE_SLOTS..].to_vec()));
        PropertyMap {
            named: Named::Shaped {
                len: words.len() as u16,
                shape,
                inline,
                overflow,
            },
            elements: Elements::Dense(Vec::new()),
        }
    }
}

/// Offsets within [`PropertyMap`] for the baseline JIT (see
/// [`crate::jit::JitLayout`]); those of shaped storage and of dense
/// elements are relative to their enums.
#[derive(Debug, Clone, Copy)]
pub(crate) struct JitPropOffsets {
    pub(crate) named: usize,
    pub(crate) shape: usize,
    pub(crate) len: usize,
    pub(crate) inline: usize,
    pub(crate) overflow: usize,
    pub(crate) elements: usize,
    pub(crate) dense: usize,
}

/// Offsets for the baseline JIT's global-variable fast path within a
/// dictionary: `(entries, epoch, entry size, slot within an entry, attributes
/// within an entry)`; the dictionary is boxed at offset 8 of dictionary
/// storage (`repr(u8)`).
pub(crate) fn jit_dict_offsets() -> (usize, usize, usize, usize, usize) {
    let e: Option<(PropertyKey, u8, RawSlot)> = Some((
        PropertyKey::Index(0),
        attrs::WEC,
        RawSlot::Data(RawValue::Undefined),
    ));
    let (slot, a) = match &e {
        Some((_, a, s)) => (
            std::ptr::from_ref(s) as usize - std::ptr::from_ref(&e) as usize,
            std::ptr::from_ref(a) as usize - std::ptr::from_ref(&e) as usize,
        ),
        None => (0, 0),
    };
    (
        std::mem::offset_of!(Dict, entries),
        std::mem::offset_of!(Dict, epoch),
        std::mem::size_of::<Option<(PropertyKey, u8, RawSlot)>>(),
        slot,
        a,
    )
}

/// See [`JitPropOffsets`]; `None` if the overflow word is not a plain
/// address.
pub(crate) fn jit_offsets() -> Option<JitPropOffsets> {
    let named = Named::Shaped {
        len: 0,
        shape: 0,
        inline: [RawValue::Undefined; INLINE_SLOTS],
        overflow: None,
    };
    let base = std::ptr::from_ref(&named) as usize;
    let (shape, len, inline, overflow) = match &named {
        Named::Shaped {
            len,
            shape,
            inline,
            overflow,
        } => (
            std::ptr::from_ref(shape) as usize - base,
            std::ptr::from_ref(len) as usize - base,
            std::ptr::from_ref(inline) as usize - base,
            std::ptr::from_ref(overflow) as usize - base,
        ),
        Named::Dict(_) => return None,
    };
    // The overflow word is the buffer's address or 0 (`Option<Box<_>>`).
    if std::mem::size_of::<Overflow>() != std::mem::size_of::<usize>() {
        return None;
    }
    let elements = Elements::Dense(Vec::new());
    let dense = match &elements {
        Elements::Dense(v) => {
            std::ptr::from_ref(v) as usize - std::ptr::from_ref(&elements) as usize
        }
        Elements::Sparse(_) => 0,
    };
    Some(JitPropOffsets {
        named: std::mem::offset_of!(PropertyMap, named),
        shape,
        len,
        inline,
        overflow,
        elements: std::mem::offset_of!(PropertyMap, elements),
        dense,
    })
}

/// Maximum gap allowed when growing dense elements.
const MAX_DENSE_GAP: usize = 1024;

impl PropertyMap {
    /// Looks up an own property.
    pub fn get(&self, shapes: &Shapes, key: &PropertyKey) -> Option<(u8, Slot)> {
        if let PropertyKey::Index(i) = key {
            return match &self.elements {
                Elements::Dense(v) => match v.get(*i as usize) {
                    Some(&RawValue::Empty) | None => None,
                    Some(val) => Some((attrs::WEC, Slot::Data(shapes.prims.val(val)))),
                },
                Elements::Sparse(m) => m.get(i).map(|(a, s)| (*a, shapes.slot_val(s))),
            };
        }
        let (a, s) = self.get_named_raw(shapes, key)?;
        Some((a, shapes.slot_val(&s)))
    }

    /// The attributes of an own property, without reading its value.
    pub fn attrs(&self, shapes: &Shapes, key: &PropertyKey) -> Option<u8> {
        if let PropertyKey::Index(i) = key {
            return match &self.elements {
                Elements::Dense(v) => match v.get(*i as usize) {
                    Some(&RawValue::Empty) | None => None,
                    Some(_) => Some(attrs::WEC),
                },
                Elements::Sparse(m) => m.get(i).map(|(a, _)| *a),
            };
        }
        match &self.named {
            Named::Shaped { shape, .. } => {
                let i = shapes.find(*shape, key)?;
                Some(shapes.slot_at(*shape, i).1)
            }
            Named::Dict(d) => {
                let i = *d.index.get(key)?;
                d.entries[i].as_ref().map(|(_, a, _)| *a)
            }
        }
    }

    /// Looks up an own named property (not an index), in storage form.
    #[inline]
    pub(crate) fn get_named_raw(
        &self,
        shapes: &Shapes,
        key: &PropertyKey,
    ) -> Option<(u8, RawSlot)> {
        match &self.named {
            Named::Shaped {
                len,
                shape,
                inline,
                overflow,
            } => {
                let pos = shapes.find(*shape, key)?;
                let (i, a) = shapes.slot_at(*shape, pos);
                let slot = if a & attrs::ACCESSOR == 0 {
                    RawSlot::Data(word(*len, inline, overflow, i)?)
                } else {
                    RawSlot::Accessor(pair(*len, inline, overflow, i)?)
                };
                Some((a, slot))
            }
            Named::Dict(d) => {
                let i = *d.index.get(key)?;
                d.entries[i].as_ref().map(|(_, a, s)| (*a, *s))
            }
        }
    }

    /// Fast path: the value of an own data property (no clone of accessors).
    pub fn get_data(&self, shapes: &Shapes, key: &PropertyKey) -> Option<Value> {
        match self.get(shapes, key)? {
            (_, Slot::Data(v)) => Some(v),
            _ => None,
        }
    }

    /// Whether an own property exists.
    pub fn contains(&self, shapes: &Shapes, key: &PropertyKey) -> bool {
        if let PropertyKey::Index(i) = key {
            return match &self.elements {
                Elements::Dense(v) => v.get(*i as usize).is_some_and(|r| !r.is_empty()),
                Elements::Sparse(m) => m.contains_key(i),
            };
        }
        match &self.named {
            Named::Shaped { shape, .. } => shapes.find(*shape, key).is_some(),
            Named::Dict(d) => d.index.contains_key(key),
        }
    }

    fn make_sparse_inner(&mut self) {
        if let Elements::Dense(v) = &mut self.elements {
            let mut m = BTreeMap::new();
            for (i, val) in std::mem::take(v).into_iter().enumerate() {
                if !matches!(val, RawValue::Empty) {
                    m.insert(i as u32, (attrs::WEC, RawSlot::Data(val)));
                }
            }
            self.elements = Elements::Sparse(m);
        }
    }

    pub(crate) fn make_dict(&mut self, shapes: &Shapes) {
        if let Named::Shaped {
            len,
            shape,
            inline,
            overflow,
        } = &self.named
        {
            shapes.leave(*shape);
            let props = shapes.props(*shape);
            let mut d = Dict::default();
            for (pos, (k, a)) in props.iter().enumerate() {
                let (i, _) = shapes.slot_at(*shape, pos as u32);
                let slot = if a & attrs::ACCESSOR == 0 {
                    word(*len, inline, overflow, i).map(RawSlot::Data)
                } else {
                    pair(*len, inline, overflow, i).map(RawSlot::Accessor)
                };
                let slot = slot.expect("shaped storage has the words of its shape");
                d.index.insert(k.clone(), pos);
                d.entries.push(Some((k.clone(), *a, slot)));
            }
            self.named = Named::Dict(Box::new(d));
        }
    }

    /// Inserts or replaces an own property.
    pub fn set(&mut self, shapes: &mut Shapes, key: PropertyKey, a: u8, slot: Slot) {
        let slot = shapes.raw_slot(slot);
        if let PropertyKey::Index(i) = key {
            self.set_index_raw(shapes, i, a, slot);
            return;
        }
        self.set_named_raw(shapes, key, a, slot);
    }

    /// Inserts or replaces an own index property (`slot`: valid storage,
    /// escaped if it is a primitive table entry).
    pub(crate) fn set_index_raw(&mut self, shapes: &mut Shapes, i: u32, a: u8, slot: RawSlot) {
        let dense_ok = a == attrs::WEC && matches!(slot, RawSlot::Data(_));
        if let Elements::Dense(v) = &mut self.elements {
            let i = i as usize;
            if dense_ok && i <= v.len() + MAX_DENSE_GAP {
                let RawSlot::Data(val) = slot else {
                    unreachable!()
                };
                if i >= v.len() {
                    shapes.bufs.raws.reserve(v, i + 1 - v.len());
                    v.resize(i + 1, RawValue::Empty);
                }
                v[i] = val;
                return;
            }
            self.make_sparse_inner();
        }
        if let Elements::Sparse(m) = &mut self.elements {
            m.insert(i, (a, slot));
        }
    }

    /// Inserts or replaces an own named property (`slot`: valid storage,
    /// escaped if it is a primitive table entry).
    #[inline]
    pub(crate) fn set_named_raw(
        &mut self,
        shapes: &mut Shapes,
        key: PropertyKey,
        a: u8,
        slot: RawSlot,
    ) {
        self.put_named_raw(shapes, key, a, slot, false);
    }

    /// Adds own property `key`, which the caller found absent (no lookup
    /// of the key in shaped mode).
    pub fn add_absent(&mut self, shapes: &mut Shapes, key: PropertyKey, a: u8, slot: Slot) {
        debug_assert!(!self.contains(shapes, &key), "add_absent of a present key");
        let slot = shapes.raw_slot(slot);
        if let PropertyKey::Index(i) = key {
            self.set_index_raw(shapes, i, a, slot);
            return;
        }
        self.put_named_raw(shapes, key, a, slot, true);
    }

    /// [`PropertyMap::set_named_raw`]; `absent`: the caller knows that
    /// the key is not an own property (shaped mode then skips the lookup).
    fn put_named_raw(
        &mut self,
        shapes: &mut Shapes,
        key: PropertyKey,
        a: u8,
        slot: RawSlot,
        absent: bool,
    ) {
        // The accessor bit of the attributes is what says, in shaped mode,
        // how many words the property has and what they are.
        let a = match slot {
            RawSlot::Data(_) => a & !attrs::ACCESSOR,
            RawSlot::Accessor(_) => a | attrs::ACCESSOR,
        };
        match &mut self.named {
            Named::Shaped {
                len,
                shape,
                inline,
                overflow,
            } => {
                let found = if absent {
                    None
                } else {
                    shapes.find(*shape, &key)
                };
                if let Some(pos) = found {
                    let (i, old) = shapes.slot_at(*shape, pos);
                    if old == a {
                        match slot {
                            RawSlot::Data(v) => {
                                if let Some(w) = word_mut(*len, inline, overflow, i) {
                                    *w = v;
                                }
                            }
                            RawSlot::Accessor(p) => {
                                for (n, v) in p.words().into_iter().enumerate() {
                                    if let Some(w) = word_mut(*len, inline, overflow, i + n as u32)
                                    {
                                        *w = v;
                                    }
                                }
                            }
                        }
                        return;
                    }
                } else {
                    let n = shapes.shapes[*shape as usize].len as usize;
                    if n < MAX_SHAPED || (n < MAX_SHAPED_NAMED && shapes.named_store.get()) {
                        let ns = shapes.transition(*shape, &key, a);
                        *shape = ns;
                        let hint = shapes.chain_slots(ns);
                        match slot {
                            RawSlot::Data(v) => {
                                push_word(&mut shapes.bufs, hint, len, inline, overflow, v);
                            }
                            RawSlot::Accessor(p) => {
                                for v in p.words() {
                                    push_word(&mut shapes.bufs, hint, len, inline, overflow, v);
                                }
                            }
                        }
                        return;
                    }
                }
                self.make_dict(shapes);
                self.put_named_raw(shapes, key, a, slot, absent);
            }
            Named::Dict(d) => match d.index.get(&key) {
                Some(&i) => {
                    // Compiled code reads cached entries guarded by the
                    // epoch only: a change of attributes or of the kind
                    // of slot invalidates them.
                    let same = matches!(&d.entries[i], Some((_, old, RawSlot::Data(_)))
                        if *old == a && matches!(slot, RawSlot::Data(_)));
                    if !same {
                        d.epoch = d.epoch.wrapping_add(1);
                        d.version.set(0);
                    }
                    d.entries[i] = Some((key, a, slot));
                }
                None => {
                    d.version.set(0);
                    d.index.insert(key.clone(), d.entries.len());
                    d.entries.push(Some((key, a, slot)));
                }
            },
        }
    }

    /// `[[Set]]` of own property `key` when it is a writable data
    /// property, with one lookup: writes `value` and returns `Some(true)`.
    /// `Some(false)` (nothing written) if the property is an accessor or
    /// read-only, `None` if there is no such own property.
    pub fn write_own_data(
        &mut self,
        shapes: &mut Shapes,
        key: &PropertyKey,
        value: &Value,
    ) -> Option<bool> {
        let writable = |a: u8| a & (attrs::ACCESSOR | attrs::WRITABLE) == attrs::WRITABLE;
        if let PropertyKey::Index(i) = key {
            match &mut self.elements {
                Elements::Dense(v) => {
                    let w = v.get_mut(*i as usize).filter(|r| !r.is_empty())?;
                    *w = shapes.prims.raw_heap(value);
                }
                Elements::Sparse(m) => {
                    let (a, s) = m.get_mut(i)?;
                    if !writable(*a) || !matches!(s, RawSlot::Data(_)) {
                        return Some(false);
                    }
                    *s = RawSlot::Data(shapes.prims.raw_heap(value));
                }
            }
            return Some(true);
        }
        match &mut self.named {
            Named::Shaped {
                len,
                shape,
                inline,
                overflow,
            } => {
                let pos = shapes.find(*shape, key)?;
                let (i, a) = shapes.slot_at(*shape, pos);
                if !writable(a) {
                    return Some(false);
                }
                let Some(w) = word_mut(*len, inline, overflow, i) else {
                    return Some(false);
                };
                *w = shapes.prims.raw_heap(value);
            }
            Named::Dict(d) => {
                let i = *d.index.get(key)?;
                match &mut d.entries[i] {
                    Some((_, a, s @ RawSlot::Data(_))) if writable(*a) => {
                        // Same kind and attributes: cached positions and
                        // the layout version stay valid.
                        *s = RawSlot::Data(shapes.prims.raw_heap(value));
                    }
                    Some(_) => return Some(false),
                    None => return None,
                }
            }
        }
        Some(true)
    }

    /// Replaces the value of an existing own data property (attributes
    /// unchanged). Returns false if the property does not exist.
    pub fn set_value(&mut self, shapes: &mut Shapes, key: &PropertyKey, value: Value) -> bool {
        if let PropertyKey::Index(i) = key {
            let present = match &self.elements {
                Elements::Dense(v) => v.get(*i as usize).is_some_and(|r| !r.is_empty()),
                Elements::Sparse(m) => m.contains_key(i),
            };
            if !present {
                return false;
            }
            let r = shapes.prims.raw_heap(&value);
            match &mut self.elements {
                Elements::Dense(v) => v[*i as usize] = r,
                Elements::Sparse(m) => {
                    if let Some((_, s)) = m.get_mut(i) {
                        *s = RawSlot::Data(r);
                    }
                }
            }
            return true;
        }
        let i = match &self.named {
            Named::Shaped { shape, .. } => {
                let Some(pos) = shapes.find(*shape, key) else {
                    return false;
                };
                let (i, a) = shapes.slot_at(*shape, pos);
                if a & attrs::ACCESSOR != 0 {
                    // Not a value write (callers pass data properties): the
                    // property becomes a data property, which is a change
                    // of layout.
                    let r = RawSlot::Data(shapes.prims.raw_heap(&value));
                    self.set_named_raw(shapes, key.clone(), a & !attrs::ACCESSOR, r);
                    return true;
                }
                i as usize
            }
            Named::Dict(d) => match d.index.get(key) {
                Some(&i) => i,
                None => return false,
            },
        };
        let v = shapes.prims.raw_heap(&value);
        let r = RawSlot::Data(v);
        match &mut self.named {
            Named::Shaped {
                len,
                inline,
                overflow,
                ..
            } => {
                if let Some(w) = word_mut(*len, inline, overflow, i as u32) {
                    *w = v;
                }
            }
            Named::Dict(d) => {
                if let Some((_, _, s)) = &mut d.entries[i] {
                    if !matches!(s, RawSlot::Data(_)) {
                        // Not a value write (callers pass data properties;
                        // kept exact for the caches all the same).
                        d.version.set(0);
                        d.epoch = d.epoch.wrapping_add(1);
                    }
                    *s = r;
                }
            }
        }
        true
    }

    /// Removes an own property.
    pub fn remove(&mut self, shapes: &Shapes, key: &PropertyKey) {
        if let PropertyKey::Index(i) = key {
            match &mut self.elements {
                Elements::Dense(v) => {
                    let i = *i as usize;
                    if i + 1 == v.len() {
                        v.pop();
                        while v.last().is_some_and(RawValue::is_empty) {
                            v.pop();
                        }
                    } else if i < v.len() {
                        v[i] = RawValue::Empty;
                    }
                }
                Elements::Sparse(m) => {
                    m.remove(i);
                }
            }
            return;
        }
        if !self.contains(shapes, key) {
            return;
        }
        self.make_dict(shapes);
        if let Named::Dict(d) = &mut self.named
            && let Some(i) = d.index.remove(key)
        {
            d.entries[i] = None;
            d.version.set(0);
            // Cached positions stay valid, but compiled code relies on the
            // epoch alone (see `set`).
            d.epoch = d.epoch.wrapping_add(1);
            d.compact();
        }
    }

    /// Own keys in `[[OwnPropertyKeys]]` order: indices ascending, then
    /// strings and symbols in insertion order.
    pub fn keys(&self, shapes: &Shapes) -> Vec<PropertyKey> {
        let mut out = self.index_keys();
        let mut syms = Vec::new();
        let mut push = |k: &PropertyKey| {
            if k.is_symbol() {
                syms.push(k.clone());
            } else {
                out.push(k.clone());
            }
        };
        match &self.named {
            Named::Shaped { shape, .. } => {
                for (k, _) in shapes.props(*shape) {
                    push(k);
                }
            }
            Named::Dict(d) => {
                for (k, _, _) in d.entries.iter().flatten() {
                    push(k);
                }
            }
        }
        out.extend(syms);
        out
    }

    /// Makes the configurable named properties that `pick` selects (by key
    /// and current attributes) enumerable, keeping their values, kinds, other
    /// attributes and order. A shaped map stays shaped: its properties are
    /// added again from the root along the transitions of the new
    /// attributes (shared by every object rebuilt the same way), where
    /// changing the attribute of one property at a time turns it into a
    /// dictionary. Returns whether a property changed.
    pub(crate) fn make_enumerable(
        &mut self,
        shapes: &mut Shapes,
        pick: impl Fn(&PropertyKey, u8) -> bool,
    ) -> bool {
        // Only configurable properties may change their attributes.
        let change = |k: &PropertyKey, a: u8| {
            a & (attrs::ENUMERABLE | attrs::CONFIGURABLE) == attrs::CONFIGURABLE && pick(k, a)
        };
        let entries = match &mut self.named {
            Named::Shaped {
                len,
                shape,
                inline,
                overflow,
            } => {
                let props = shapes.props(*shape);
                if !props.iter().any(|(k, a)| change(k, *a)) {
                    return false;
                }
                let mut entries = Vec::with_capacity(props.len());
                for (pos, (k, a)) in props.iter().enumerate() {
                    let (i, _) = shapes.slot_at(*shape, pos as u32);
                    let slot = if a & attrs::ACCESSOR == 0 {
                        word(*len, inline, overflow, i).map(RawSlot::Data)
                    } else {
                        pair(*len, inline, overflow, i).map(RawSlot::Accessor)
                    };
                    let slot = slot.expect("shaped storage has the words of its shape");
                    let a = if change(k, *a) {
                        a | attrs::ENUMERABLE
                    } else {
                        *a
                    };
                    entries.push((k.clone(), a, slot));
                }
                entries
            }
            Named::Dict(d) => {
                let mut changed = false;
                for (k, a, _) in d.entries.iter_mut().flatten() {
                    if change(k, *a) {
                        *a |= attrs::ENUMERABLE;
                        changed = true;
                    }
                }
                if changed {
                    // As for any change of attributes (see `set_named_raw`).
                    d.epoch = d.epoch.wrapping_add(1);
                    d.version.set(0);
                }
                return changed;
            }
        };
        // Rebuilt from the root shape of the same prototype.
        let root = match &self.named {
            Named::Shaped { shape, .. } => {
                shapes.leave(*shape);
                let bits = shapes.proto_bits_of(*shape);
                shapes.proto_shape(0, bits)
            }
            Named::Dict(_) => 0,
        };
        self.named = PropertyMap::default().named;
        if let Named::Shaped { shape, .. } = &mut self.named {
            *shape = root;
        }
        for (k, a, slot) in entries {
            self.set_named_raw(shapes, k, a, slot);
        }
        true
    }

    /// The number of own string keys (named properties not keyed by a
    /// symbol), without collecting them.
    pub fn string_key_count(&self, shapes: &Shapes) -> usize {
        match &self.named {
            Named::Shaped { shape, .. } => shapes
                .props(*shape)
                .iter()
                .filter(|(k, _)| !k.is_symbol())
                .count(),
            Named::Dict(d) => d
                .entries
                .iter()
                .flatten()
                .filter(|(k, _, _)| !k.is_symbol())
                .count(),
        }
    }

    /// Index keys ascending.
    pub fn index_keys(&self) -> Vec<PropertyKey> {
        match &self.elements {
            Elements::Dense(v) => v
                .iter()
                .enumerate()
                .filter(|(_, x)| !x.is_empty())
                .map(|(i, _)| PropertyKey::Index(i as u32))
                .collect(),
            Elements::Sparse(m) => m.keys().map(|&i| PropertyKey::Index(i)).collect(),
        }
    }

    /// Prefetches the out-of-line storage [`PropertyMap::trace`] reads
    /// first (see [`oxide_js_gc::Trace::prefetch`]).
    #[inline]
    pub(crate) fn prefetch(&self) {
        if let Named::Shaped {
            overflow: Some(ov), ..
        } = &self.named
        {
            oxide_js_gc::prefetch(std::ptr::from_ref::<Vec<RawValue>>(ov));
        }
        if let Elements::Dense(v) = &self.elements
            && !v.is_empty()
        {
            oxide_js_gc::prefetch(v.as_ptr());
        }
    }

    /// Traces every value (objects marked, primitive table entries of raw
    /// slots recorded, see `heap::trace_raw_cell`).
    pub(crate) fn trace(&self, t: &mut oxide_js_gc::Tracer) {
        fn raw(t: &mut oxide_js_gc::Tracer, s: &RawSlot) {
            match s {
                RawSlot::Data(v) => crate::heap::trace_raw_cell(v, t),
                RawSlot::Accessor(p) => {
                    let (g, s) = (p.getter(), p.setter());
                    if let Some(g) = g {
                        t.mark(g.0);
                    }
                    if let Some(s) = s {
                        t.mark(s.0);
                    }
                }
            }
        }
        match &self.named {
            // An accessor's words are objects (or `undefined`) like any
            // other word.
            Named::Shaped {
                len,
                inline,
                overflow,
                ..
            } => {
                let n = usize::from(*len).min(INLINE_SLOTS);
                for v in &inline[..n] {
                    crate::heap::trace_raw_cell(v, t);
                }
                if let Some(ov) = overflow {
                    ov.iter().for_each(|v| crate::heap::trace_raw_cell(v, t));
                }
            }
            Named::Dict(d) => d.entries.iter().flatten().for_each(|(_, _, s)| raw(t, s)),
        }
        match &self.elements {
            Elements::Dense(v) => v.iter().for_each(|x| crate::heap::trace_raw_cell(x, t)),
            Elements::Sparse(m) => m.values().for_each(|(_, s)| raw(t, s)),
        }
    }

    /// Whether any own property (named or indexed) is enumerable.
    pub fn has_enumerable(&self, shapes: &Shapes) -> bool {
        let named = match &self.named {
            Named::Shaped { shape, .. } => shapes
                .props(*shape)
                .iter()
                .any(|(_, a)| a & attrs::ENUMERABLE != 0),
            Named::Dict(d) => d
                .entries
                .iter()
                .flatten()
                .any(|(_, a, _)| a & attrs::ENUMERABLE != 0),
        };
        named
            || match &self.elements {
                Elements::Dense(v) => v.iter().any(|x| !x.is_empty()),
                Elements::Sparse(m) => m.values().any(|(a, _)| a & attrs::ENUMERABLE != 0),
            }
    }

    /// The shape id when in shaped mode (for inline caches).
    #[inline]
    pub fn shape(&self) -> Option<ShapeId> {
        match &self.named {
            Named::Shaped { shape, .. } => Some(*shape),
            Named::Dict(_) => None,
        }
    }

    /// The word inline caches compare to know that the named properties
    /// have the layout they recorded (keys, their positions, attributes
    /// and kinds): the shape id in shaped mode, [`DICT_GUARD`] plus the
    /// dictionary's layout version in dictionary mode. A dictionary without
    /// a version gives `DICT_GUARD` alone, which no cache holds.
    #[inline]
    pub fn ic_guard(&self) -> u32 {
        match &self.named {
            Named::Shaped { shape, .. } => *shape,
            Named::Dict(d) => DICT_GUARD | d.version.get(),
        }
    }

    /// [`PropertyMap::ic_guard`] for a cache being filled: a dictionary
    /// without a layout version gets one. `None` when the versions ran out
    /// (2^31 of them; such layouts are then not cached).
    pub fn ic_guard_assign(&self, shapes: &Shapes) -> Option<u32> {
        match &self.named {
            Named::Shaped { shape, .. } => Some(*shape),
            Named::Dict(d) => {
                let mut v = d.version.get();
                if v == 0 {
                    v = shapes.dict_versions.get();
                    if v >= DICT_GUARD - 2 {
                        return None;
                    }
                    v += 1;
                    shapes.dict_versions.set(v);
                    d.version.set(v);
                }
                Some(DICT_GUARD | v)
            }
        }
    }

    /// Position of own named property `key` for an inline cache, with its
    /// attributes: the slot in shaped mode, the entry in dictionary mode
    /// (`None` also for entries beyond what a cache can hold).
    pub fn ic_find(&self, shapes: &Shapes, key: &PropertyKey) -> Option<(u32, u8)> {
        match &self.named {
            Named::Shaped { .. } => self.shaped_slot(shapes, key),
            Named::Dict(d) => {
                let i = *d.index.get(key)?;
                if i > MAX_IC_DICT_SLOT {
                    return None;
                }
                d.entries[i].as_ref().map(|(_, a, _)| (i as u32, *a))
            }
        }
    }

    /// The accessor at position `i` (see [`PropertyMap::ic_find`]) in
    /// either mode. In shaped mode the caller's guard established that the
    /// position is an accessor's (the shape says so, the words do not);
    /// `None` if there is no accessor there.
    #[inline]
    pub fn ic_slot_pair(&self, i: u32) -> Option<AccessorPair> {
        match &self.named {
            Named::Shaped {
                len,
                inline,
                overflow,
                ..
            } => pair(*len, inline, overflow, i),
            Named::Dict(d) => match d.entries.get(i as usize)?.as_ref()? {
                (_, _, RawSlot::Accessor(p)) => Some(*p),
                _ => None,
            },
        }
    }

    /// The value of the data property at position `i` in either mode (in
    /// shaped mode the caller's guard established that it is one, as for
    /// [`PropertyMap::ic_slot_pair`]).
    #[inline]
    pub fn ic_slot_data(&self, i: u32) -> Option<RawValue> {
        match &self.named {
            Named::Shaped {
                len,
                inline,
                overflow,
                ..
            } => word(*len, inline, overflow, i),
            Named::Dict(d) => match d.entries.get(i as usize)?.as_ref()? {
                (_, _, RawSlot::Data(v)) => Some(*v),
                _ => None,
            },
        }
    }

    /// Writes the data property at position `i` in either mode (`v`: valid
    /// storage, escaped if it is a primitive table entry). The caller's
    /// guard established that it is a writable data property; false if
    /// there is no data property there.
    #[inline]
    pub fn ic_set_data(&mut self, i: u32, v: RawValue) -> bool {
        match &mut self.named {
            Named::Shaped { .. } => self.set_slot_raw(i, v),
            Named::Dict(_) => self.dict_set_writable(i as usize, v),
        }
    }

    /// The first slot word of `key` in shaped mode with its attributes
    /// (an accessor's getter is in that word and its setter in the next).
    pub fn shaped_slot(&self, shapes: &Shapes, key: &PropertyKey) -> Option<(u32, u8)> {
        match &self.named {
            Named::Shaped { shape, .. } => {
                let pos = shapes.find(*shape, key)?;
                Some(shapes.slot_at(*shape, pos))
            }
            Named::Dict(_) => None,
        }
    }

    /// Reads slot word `i` in shaped mode (raw: valid until the next
    /// safepoint unless copied into raw storage). The word is a data
    /// property's value if the shape says so: the caller knows from the
    /// shape (an inline cache's guard, [`PropertyMap::shaped_slot`]).
    #[inline]
    pub fn slot_raw(&self, i: u32) -> Option<RawValue> {
        match &self.named {
            Named::Shaped {
                len,
                inline,
                overflow,
                ..
            } => word(*len, inline, overflow, i),
            Named::Dict(_) => None,
        }
    }

    /// The accessor in slot words `i` and `i + 1` in shaped mode (the
    /// caller knows from the shape that it is one, as for
    /// [`PropertyMap::slot_raw`]).
    #[inline]
    pub fn slot_pair(&self, i: u32) -> Option<AccessorPair> {
        match &self.named {
            Named::Shaped {
                len,
                inline,
                overflow,
                ..
            } => pair(*len, inline, overflow, i),
            Named::Dict(_) => None,
        }
    }

    /// The number of slot words in shaped mode.
    #[inline]
    pub fn slot_count(&self) -> Option<u32> {
        match &self.named {
            Named::Shaped { len, .. } => Some(u32::from(*len)),
            Named::Dict(_) => None,
        }
    }

    /// Appends a property in shaped mode, moving from shape `from` to `to`
    /// (which must be `from` plus one property of the kind of `slot`).
    /// Returns false (and does nothing) unless the object has shape `from`.
    pub fn push_shaped(
        &mut self,
        shapes: &mut Shapes,
        from: ShapeId,
        to: ShapeId,
        slot: Slot,
    ) -> bool {
        match &mut self.named {
            Named::Shaped {
                len,
                shape,
                inline,
                overflow,
            } if *shape == from => {
                let (words, n) = match slot {
                    Slot::Data(v) => ([shapes.prims.raw_heap(&v), RawValue::Undefined], 1),
                    Slot::Accessor(g, s) => (AccessorPair::new(g, s).words(), 2),
                };
                debug_assert_eq!(
                    shapes.nslots(to),
                    u32::from(*len) + n as u32,
                    "the transition adds the pushed property"
                );
                // Not always a transition in `from`'s table (closures'
                // lazy properties): the object leaves `from` either way.
                shapes.leave(from);
                *shape = to;
                let hint = shapes.chain_slots(to);
                for v in &words[..n] {
                    push_word(&mut shapes.bufs, hint, len, inline, overflow, *v);
                }
                true
            }
            _ => false,
        }
    }

    /// [`PropertyMap::push_shaped`] with canonical shapes (see
    /// [`Shapes::layout`]): appends a property, moving from a shape with
    /// layout `from` to the shape with layout `to` and the same prototype.
    /// Returns false (and does nothing) unless the object's shape has
    /// layout `from`.
    pub fn push_shaped_layout(
        &mut self,
        shapes: &mut Shapes,
        from: ShapeId,
        to: ShapeId,
        slot: Slot,
    ) -> bool {
        let Some(cur) = self.shape() else {
            return false;
        };
        if shapes.layout(cur) != from {
            return false;
        }
        let bits = shapes.proto_bits_of(cur);
        let to = shapes.proto_shape(to, bits);
        self.push_shaped(shapes, cur, to, slot)
    }

    /// Makes room for one more slot word in shaped mode beyond the inline
    /// ones (through the recycled buffers), for code that appends words
    /// itself (the baseline JIT's property-add fast path).
    pub fn reserve_named_slot(&mut self, shapes: &mut Shapes) {
        if let Named::Shaped {
            len,
            shape,
            overflow,
            ..
        } = &mut self.named
            && usize::from(*len) >= INLINE_SLOTS
        {
            let hint = shapes.chain_slots(*shape).saturating_sub(INLINE_SLOTS);
            let ov = match overflow {
                Some(ov) => ov,
                None => overflow.insert(shapes.bufs.overflow_box()),
            };
            shapes.bufs.slots.reserve_toward(ov, 1, hint);
        }
    }

    /// Reads the map's slot and element buffers, one value per cache line,
    /// and returns a value derived from them (see `Bufs::defer`).
    pub(crate) fn touch_buffers(&self) -> usize {
        let mut sum = 0;
        if let Named::Shaped {
            overflow: Some(ov), ..
        } = &self.named
        {
            sum += crate::pool::touch_raws(ov);
        }
        if let Elements::Dense(v) = &self.elements {
            sum += crate::pool::touch_raws(v);
        }
        sum
    }

    /// Gives the map's slot and element buffers to the recycled buffers,
    /// dropping their contents (the map is left empty; used when its object
    /// is freed).
    pub(crate) fn recycle_buffers(&mut self, bufs: &mut crate::pool::Bufs) {
        if let Named::Shaped { overflow, .. } = &mut self.named
            && let Some(ov) = overflow.take()
        {
            bufs.give_overflow(ov);
        }
        if let Elements::Dense(v) = &mut self.elements {
            bufs.raws.give(std::mem::take(v));
        }
    }

    /// The dictionary epoch in dictionary mode (see inline caches).
    pub fn dict_epoch(&self) -> Option<u32> {
        match &self.named {
            Named::Dict(d) => Some(d.epoch),
            Named::Shaped { .. } => None,
        }
    }

    /// Position of `key` in dictionary mode.
    pub fn dict_find(&self, key: &PropertyKey) -> Option<usize> {
        match &self.named {
            Named::Dict(d) => d.index.get(key).copied(),
            Named::Shaped { .. } => None,
        }
    }

    /// Attributes and slot of dictionary entry `i`.
    pub fn dict_entry(&self, i: usize) -> Option<(u8, &RawSlot)> {
        match &self.named {
            Named::Dict(d) => d.entries.get(i)?.as_ref().map(|(_, a, s)| (*a, s)),
            Named::Shaped { .. } => None,
        }
    }

    /// Writes dictionary entry `i` if it is a writable data property
    /// (`v`: valid storage, escaped if it is a primitive table entry).
    pub fn dict_set_writable(&mut self, i: usize, v: RawValue) -> bool {
        match &mut self.named {
            Named::Dict(d) => match d.entries.get_mut(i) {
                Some(Some((_, a, s @ RawSlot::Data(_)))) if *a & attrs::WRITABLE != 0 => {
                    *s = RawSlot::Data(v);
                    true
                }
                _ => false,
            },
            Named::Shaped { .. } => false,
        }
    }

    /// Writes slot word `i` in shaped mode (`v`: valid storage, escaped if
    /// it is a primitive table entry). The caller knows from the shape
    /// that the word is a data property's value (see
    /// [`PropertyMap::slot_raw`]); false if there is no such word.
    #[inline]
    pub fn set_slot_raw(&mut self, i: u32, v: RawValue) -> bool {
        match &mut self.named {
            Named::Shaped {
                len,
                inline,
                overflow,
                ..
            } => match word_mut(*len, inline, overflow, i) {
                Some(w) => {
                    *w = v;
                    true
                }
                None => false,
            },
            Named::Dict(_) => false,
        }
    }

    /// Dense element vector, if dense.
    pub fn dense(&self) -> Option<&Vec<RawValue>> {
        match &self.elements {
            Elements::Dense(v) => Some(v),
            Elements::Sparse(_) => None,
        }
    }

    /// Mutable dense element vector, if dense.
    pub fn dense_mut(&mut self) -> Option<&mut Vec<RawValue>> {
        match &mut self.elements {
            Elements::Dense(v) => Some(v),
            Elements::Sparse(_) => None,
        }
    }

    /// Removes all index properties `>= len` (array length truncation);
    /// returns the indices that could not be removed (non-configurable),
    /// highest first is not needed: returns the smallest new length allowed.
    pub fn truncate_elements(&mut self, len: u32) -> u32 {
        match &mut self.elements {
            Elements::Dense(v) => {
                if (len as usize) < v.len() {
                    v.truncate(len as usize);
                }
                len
            }
            Elements::Sparse(m) => {
                let keys: Vec<u32> = m.range(len..).map(|(k, _)| *k).rev().collect();
                for k in keys {
                    if m[&k].0 & attrs::CONFIGURABLE == 0 {
                        return k + 1;
                    }
                    m.remove(&k);
                }
                len
            }
        }
    }

    /// Converts dense elements to sparse (before attribute changes).
    pub fn make_sparse(&mut self) {
        self.make_sparse_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(i: usize) -> PropertyKey {
        PropertyKey::from(format!("k{i}").as_str())
    }

    fn build(shapes: &mut Shapes, keys: impl Iterator<Item = usize>) -> PropertyMap {
        let mut m = PropertyMap::default();
        for i in keys {
            m.set(
                shapes,
                key(i),
                attrs::WEC,
                Slot::Data(Value::Number(i as f64)),
            );
        }
        m
    }

    #[test]
    fn chain_shares_properties_and_finds_keys() {
        let mut shapes = Shapes::default();
        let a = build(&mut shapes, 0..40);
        // One chain holds all 40 properties; every intermediate shape uses
        // a prefix of it.
        assert_eq!(shapes.chains.len(), 1);
        assert_eq!(shapes.chains[0].props.len(), 40);
        for i in 0..40 {
            assert!(
                matches!(a.get_data(&shapes, &key(i)), Some(Value::Number(n)) if n == i as f64)
            );
        }
        assert!(!a.contains(&shapes, &key(40)));
        // A shorter object of the same lineage does not see later keys,
        // in the scanned and the indexed range.
        let b = build(&mut shapes, 0..12);
        assert_eq!(a.shape().map(|s| shapes.props(s).len()), Some(40));
        assert_eq!(b.shape().map(|s| shapes.props(s).len()), Some(12));
        assert!(b.contains(&shapes, &key(11)));
        assert!(!b.contains(&shapes, &key(12)));
        assert!(!b.contains(&shapes, &key(39)));
        let c = build(&mut shapes, 0..5);
        assert!(!c.contains(&shapes, &key(5)));
        assert_eq!(shapes.chains.len(), 1);
    }

    #[test]
    fn small_shapes_find_keys_by_identity_and_content() {
        let mut shapes = Shapes::default();
        let sym = PropertyKey::Symbol(crate::value::Symbol::new(None));
        let mut m = PropertyMap::default();
        // Keys of one length ("ab", "cd") around a symbol and a longer key.
        for k in ["ab", "cd", "abc"] {
            m.set(
                &mut shapes,
                PropertyKey::from(k),
                attrs::WEC,
                Slot::Data(Value::Number(1.0)),
            );
        }
        m.set(
            &mut shapes,
            sym.clone(),
            attrs::WEC,
            Slot::Data(Value::Number(2.0)),
        );
        let shape = m.shape().expect("shaped");
        // Fresh strings: equal content, other identity.
        for (k, pos) in [("ab", 0), ("cd", 1), ("abc", 2)] {
            let fresh = PropertyKey::String(JsStr::from(k.to_owned().as_str()));
            assert_eq!(shapes.find(shape, &fresh), Some(pos), "{k}");
        }
        assert_eq!(shapes.find(shape, &sym), Some(3));
        let other = PropertyKey::Symbol(crate::value::Symbol::new(None));
        assert_eq!(shapes.find(shape, &other), None);
        for k in ["ba", "a", "abcd", ""] {
            assert_eq!(shapes.find(shape, &PropertyKey::from(k)), None, "{k}");
        }
    }

    #[test]
    fn transitions_by_identity_and_content() {
        let mut shapes = Shapes::default();
        // The root shape gets many transitions (the hashed and cached path).
        let to: Vec<ShapeId> = (0..50)
            .map(|i| shapes.transition_to(0, &key(i), attrs::WEC))
            .collect();
        for round in 0..2 {
            for (i, &t) in to.iter().enumerate() {
                // The same key by content in a fresh string, then the key
                // the cache now holds.
                let k = key(i);
                assert_eq!(
                    shapes.lookup_transition(0, &k, attrs::WEC),
                    Some(t),
                    "{round} {i}"
                );
                assert_eq!(shapes.transition_to(0, &k, attrs::WEC), t);
                // Other attributes are another transition.
                assert_eq!(shapes.lookup_transition(0, &k, attrs::WC), None);
            }
        }
        let wc = shapes.transition_to(0, &key(3), attrs::WC);
        assert_ne!(wc, to[3]);
        assert_eq!(shapes.lookup_transition(0, &key(3), attrs::WC), Some(wc));
        assert_eq!(
            shapes.lookup_transition(0, &key(3), attrs::WEC),
            Some(to[3])
        );
        assert_eq!(shapes.lookup_transition(0, &key(99), attrs::WEC), None);
        let sym = PropertyKey::Symbol(crate::value::Symbol::new(None));
        let s = shapes.transition_to(0, &sym, attrs::WEC);
        assert_eq!(shapes.lookup_transition(0, &sym, attrs::WEC), Some(s));
    }

    #[test]
    fn branches_copy_the_prefix() {
        let mut shapes = Shapes::default();
        let a = build(&mut shapes, 0..20);
        // Diverges after 10 properties: a new chain with the 10 shared
        // keys plus its own.
        let b = build(&mut shapes, (0..10).chain(100..115));
        assert_eq!(shapes.chains.len(), 2);
        for i in (0..10).chain(100..115) {
            assert!(b.contains(&shapes, &key(i)), "k{i}");
        }
        assert!(!b.contains(&shapes, &key(10)));
        assert!(!a.contains(&shapes, &key(100)));
        let keys: Vec<_> = b.keys(&shapes);
        assert_eq!(keys.len(), 25);
        assert_eq!(keys[10], key(100));
        // The same transitions again reuse the shapes.
        let n = shapes.len();
        let b2 = build(&mut shapes, (0..10).chain(100..115));
        assert_eq!(shapes.len(), n);
        assert_eq!(b2.shape(), b.shape());
    }

    #[test]
    fn forked_shapes_branch_on_their_own() {
        let mut shapes = Shapes::default();
        let a = build(&mut shapes, 0..3);
        let s = a.shape().expect("shaped");
        let f = shapes.fork(s);
        assert_eq!(shapes.props(f), shapes.props(s));
        let t1 = shapes.transition_to(s, &key(7), attrs::WEC);
        let t2 = shapes.transition_to(f, &key(7), attrs::WEC);
        assert_ne!(t1, t2);
        assert_eq!(shapes.props(t1), shapes.props(t2));
        assert_eq!(shapes.find(t2, &key(7)), Some(3));
    }

    fn obj(i: u32) -> ObjRef {
        ObjRef(oxide_js_gc::Handle::from_parts(i, 1))
    }

    fn num(m: &PropertyMap, shapes: &Shapes, k: usize) -> Option<f64> {
        match m.get_data(shapes, &key(k)) {
            Some(Value::Number(n)) => Some(n),
            _ => None,
        }
    }

    #[test]
    fn slot_words_inline_and_overflow() {
        let mut shapes = Shapes::default();
        let mut m = build(&mut shapes, 0..INLINE_SLOTS);
        assert_eq!(m.slot_count(), Some(INLINE_SLOTS as u32));
        assert_eq!(m.heap_bytes(), 0, "no buffer up to the inline words");
        // The next properties go to the overflow buffer.
        for i in INLINE_SLOTS..INLINE_SLOTS + 5 {
            m.set(
                &mut shapes,
                key(i),
                attrs::WEC,
                Slot::Data(Value::Number(i as f64)),
            );
        }
        assert!(m.heap_bytes() > 0);
        for i in 0..INLINE_SLOTS + 5 {
            assert_eq!(num(&m, &shapes, i), Some(i as f64));
            assert_eq!(
                m.shaped_slot(&shapes, &key(i)),
                Some((i as u32, attrs::WEC))
            );
            assert_eq!(
                m.slot_raw(i as u32).and_then(|r| r.as_number()),
                Some(i as f64)
            );
        }
        assert_eq!(m.slot_raw((INLINE_SLOTS + 5) as u32), None);
        assert!(m.set_slot_raw(INLINE_SLOTS as u32 + 1, RawValue::Number(-1.0)));
        assert!(m.set_slot_raw(1, RawValue::Number(-2.0)));
        assert!(!m.set_slot_raw((INLINE_SLOTS + 5) as u32, RawValue::Undefined));
        assert_eq!(num(&m, &shapes, INLINE_SLOTS + 1), Some(-1.0));
        assert_eq!(num(&m, &shapes, 1), Some(-2.0));
        // The same words through `from_shape`, and a clone owns its own.
        let words: Vec<RawValue> = (0..INLINE_SLOTS + 5)
            .map(|i| RawValue::Number(i as f64 * 2.0))
            .collect();
        let shape = m.shape().expect("shaped");
        let f = PropertyMap::from_shape(&mut shapes, shape, &words);
        let mut g = f.clone();
        g.set_slot_raw(INLINE_SLOTS as u32, RawValue::Number(0.5));
        assert_eq!(
            num(&f, &shapes, INLINE_SLOTS),
            Some(INLINE_SLOTS as f64 * 2.0)
        );
        assert_eq!(num(&g, &shapes, INLINE_SLOTS), Some(0.5));
        // Dictionary mode keeps every value.
        m.remove(&shapes, &key(0));
        assert!(m.is_dict());
        assert_eq!(
            num(&m, &shapes, INLINE_SLOTS + 4),
            Some(INLINE_SLOTS as f64 + 4.0)
        );
        assert_eq!(num(&m, &shapes, 0), None);
    }

    #[test]
    fn accessors_take_two_words() {
        let mut shapes = Shapes::default();
        let acc = attrs::ENUMERABLE | attrs::CONFIGURABLE | attrs::ACCESSOR;
        let mut m = build(&mut shapes, 0..2);
        m.set(
            &mut shapes,
            key(100),
            acc,
            Slot::Accessor(Some(obj(7)), None),
        );
        m.set(
            &mut shapes,
            key(2),
            attrs::WEC,
            Slot::Data(Value::Number(2.0)),
        );
        // k0, k1, the pair, k2: five words, and the slot of k2 is not its
        // position.
        assert_eq!(m.slot_count(), Some(5));
        assert_eq!(m.shaped_slot(&shapes, &key(100)), Some((2, acc)));
        assert_eq!(m.shaped_slot(&shapes, &key(2)), Some((4, attrs::WEC)));
        assert_eq!(m.summary(&shapes).accessors, 1);
        assert_eq!(m.slot_raw(2).and_then(|r| r.as_object()), Some(obj(7)));
        assert!(m.slot_raw(3).is_some_and(|r| r.is_undefined()));
        let p = m.slot_pair(2).expect("pair");
        assert_eq!((p.getter(), p.setter()), (Some(obj(7)), None));
        assert!(matches!(
            m.get(&shapes, &key(100)),
            Some((a, Slot::Accessor(Some(g), None))) if a == acc && g == obj(7)
        ));
        assert_eq!(num(&m, &shapes, 2), Some(2.0));
        // Keys keep their order.
        assert_eq!(m.keys(&shapes), vec![key(0), key(1), key(100), key(2)]);
        // Replacing the functions keeps the shape; the attribute bit is
        // forced to what the slot is.
        let shape = m.shape();
        m.set(
            &mut shapes,
            key(100),
            acc & !attrs::ACCESSOR,
            Slot::Accessor(None, Some(obj(8))),
        );
        assert_eq!(m.shape(), shape);
        let p = m.ic_slot_pair(2).expect("pair");
        assert_eq!((p.getter(), p.setter()), (None, Some(obj(8))));
        // A pair across the inline boundary (words 5 and 6).
        m.set(
            &mut shapes,
            key(101),
            acc,
            Slot::Accessor(Some(obj(1)), Some(obj(2))),
        );
        assert_eq!(m.shaped_slot(&shapes, &key(101)), Some((5, acc)));
        assert_eq!(m.slot_count(), Some(7));
        let p = m.slot_pair(5).expect("pair");
        assert_eq!((p.getter(), p.setter()), (Some(obj(1)), Some(obj(2))));
        // Another object along the same transitions gets the same shape.
        let mut n = build(&mut shapes, 0..2);
        n.set(&mut shapes, key(100), acc, Slot::Accessor(None, None));
        n.set(
            &mut shapes,
            key(2),
            attrs::WEC,
            Slot::Data(Value::Number(9.0)),
        );
        n.set(&mut shapes, key(101), acc, Slot::Accessor(None, None));
        assert_eq!(n.shape(), m.shape());
        // Data in place of the accessor is a change of layout: dictionary
        // mode, with the other accessor intact.
        m.set(
            &mut shapes,
            key(100),
            attrs::WEC,
            Slot::Data(Value::Number(5.0)),
        );
        assert!(m.is_dict());
        assert_eq!(num(&m, &shapes, 100), Some(5.0));
        assert_eq!(num(&m, &shapes, 2), Some(2.0));
        assert!(matches!(
            m.get(&shapes, &key(101)),
            Some((_, Slot::Accessor(Some(g), Some(s)))) if g == obj(1) && s == obj(2)
        ));
        assert_eq!(m.summary(&shapes).accessors, 1);
    }

    #[test]
    fn memory_grows_linearly_with_object_size() {
        let mut shapes = Shapes::default();
        shapes.named_store.set(true);
        let _ = build(&mut shapes, 0..500);
        let props: usize = shapes.chains.iter().map(|c| c.props.len()).sum();
        assert_eq!(props, 500);
    }
}
