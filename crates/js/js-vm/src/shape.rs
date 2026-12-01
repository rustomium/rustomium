//! Hidden classes ("shapes") with transition trees, and object property
//! storage.
//!
//! An object's named properties live either in a *shaped* layout — the
//! shape maps keys to slot indices and attributes and is shared by all
//! objects that added the same keys in the same order — or, after deletes,
//! attribute changes or many properties, in a per-object *dictionary*.
//! Inline caches remember `(shape, slot)` pairs (see `interp.rs`).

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

/// A property value: data or accessor pair (the API form; named
/// properties are stored as [`RawSlot`]s).
#[derive(Clone, Debug)]
#[repr(u8)]
pub enum Slot {
    /// `[[Value]]`.
    Data(Value) = 0,
    /// `[[Get]]` / `[[Set]]`.
    Accessor(Option<ObjRef>, Option<ObjRef>) = 1,
}

/// A named property's storage: [`Slot`] with a raw data value (strings,
/// symbols and BigInts are entries of the VM's primitive table, see
/// `docs/design-optjit.md` §16). Layout defined for the baseline JIT (see
/// [`crate::jit::JitLayout`]).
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
}

impl std::fmt::Debug for AccessorPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Accessor({:?}, {:?})", self.getter(), self.setter())
    }
}

const _: () = assert!(std::mem::size_of::<RawSlot>() == 16);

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

/// Shapes of at most this many properties are searched by a scan; longer
/// chains keep a key index.
const SMALL_SHAPE: usize = 8;

/// A shape: the first `len` properties of a [`Chain`].
#[derive(Debug)]
struct Shape {
    chain: u32,
    len: u32,
    transitions: HashMap<(PropertyKey, u8), ShapeId>,
}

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
    /// Position of each key, kept once the chain is longer than
    /// [`SMALL_SHAPE`] (the key at position `i` belongs to the shapes with
    /// `len > i`).
    index: HashMap<PropertyKey, u32>,
}

impl Chain {
    fn push(&mut self, key: PropertyKey, a: u8) {
        self.props.push((key, a));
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

/// The shape table (owned by the VM; shapes are never freed).
///
/// Lookups of string keys go through a direct-mapped cache keyed by
/// (shape, key string identity), which saves hashing the key on the
/// non-inline-cached paths (keyed access, prototype walks, built-ins).
pub struct Shapes {
    shapes: Vec<Shape>,
    chains: Vec<Chain>,
    cache: std::cell::RefCell<Box<[LookupEntry]>>,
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
        Shapes {
            shapes: vec![Shape {
                chain: 0,
                len: 0,
                transitions: HashMap::default(),
            }],
            chains: vec![Chain::default()],
            cache: std::cell::RefCell::new(vec![None; LOOKUP_CACHE].into_boxed_slice()),
            named_store: std::cell::Cell::new(false),
            bufs: crate::pool::Bufs::default(),
            prims: Default::default(),
            dict_versions: std::cell::Cell::new(0),
        }
    }
}

impl Shapes {
    /// The properties of shape `shape`, in order.
    #[inline]
    fn props(&self, shape: ShapeId) -> &[(PropertyKey, u8)] {
        let sh = &self.shapes[shape as usize];
        &self.chains[sh.chain as usize].props[..sh.len as usize]
    }

    /// The number of properties of the longest shape on the transition
    /// chain of `shape`: how many named slots objects that got this shape
    /// have grown to so far (a hint for sizing slot buffers).
    #[inline]
    fn chain_len(&self, shape: ShapeId) -> usize {
        self.chains[self.shapes[shape as usize].chain as usize]
            .props
            .len()
    }

    /// Slot of `key` in shape `shape`.
    #[inline]
    fn find(&self, shape: ShapeId, key: &PropertyKey) -> Option<u32> {
        let sh = &self.shapes[shape as usize];
        let len = sh.len;
        let chain = &self.chains[sh.chain as usize];
        if len as usize <= SMALL_SHAPE {
            // Small shapes: a scan beats hashing the key.
            return chain.props[..len as usize]
                .iter()
                .position(|(k, _)| k == key)
                .map(|i| i as u32);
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

    fn transition(&mut self, from: ShapeId, key: &PropertyKey, a: u8) -> ShapeId {
        if let Some(&s) = self.shapes[from as usize]
            .transitions
            .get(&(key.clone(), a))
        {
            return s;
        }
        let (chain, len) = {
            let base = &self.shapes[from as usize];
            (base.chain, base.len)
        };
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
            transitions: HashMap::default(),
        });
        self.shapes[from as usize]
            .transitions
            .insert((key.clone(), a), id);
        id
    }

    /// The shape reached from `from` by adding `key` with attributes `a`,
    /// if that transition exists.
    pub fn lookup_transition(&self, from: ShapeId, key: &PropertyKey, a: u8) -> Option<ShapeId> {
        self.shapes
            .get(from as usize)?
            .transitions
            .get(&(key.clone(), a))
            .copied()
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
        let base = &self.shapes[from as usize];
        let sh = Shape {
            chain: base.chain,
            len: base.len,
            transitions: HashMap::default(),
        };
        self.shapes.push(sh);
        (self.shapes.len() - 1) as ShapeId
    }

    /// Approximate bytes held by the shape table: the shapes and their
    /// transition tables, the shared property lists and their key indexes,
    /// the lookup cache, and the recycled slot and element buffers.
    pub fn heap_bytes(&self) -> usize {
        use std::mem::size_of;
        let mut bytes = self.shapes.capacity() * size_of::<Shape>()
            + self.chains.capacity() * size_of::<Chain>()
            + LOOKUP_CACHE * size_of::<LookupEntry>()
            + self.bufs.held_bytes();
        for sh in &self.shapes {
            bytes += hash_bytes(
                sh.transitions.capacity(),
                size_of::<((PropertyKey, u8), ShapeId)>(),
            );
        }
        for c in &self.chains {
            bytes += c.props.capacity() * size_of::<(PropertyKey, u8)>()
                + hash_bytes(c.index.capacity(), size_of::<(PropertyKey, u32)>());
        }
        bytes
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

#[derive(Debug, Default, Clone)]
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

/// Named property storage (layout defined for the baseline JIT, see
/// [`crate::jit::JitLayout`]).
#[derive(Debug, Clone)]
#[repr(u8)]
enum Named {
    Shaped { shape: ShapeId, slots: Vec<RawSlot> } = 0,
    Dict(Box<Dict>) = 1,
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
    /// Named properties (slots of a shaped map, entries of a dictionary).
    pub(crate) named: u32,
    /// The shape (`None`: dictionary mode).
    pub(crate) shape: Option<ShapeId>,
    /// Accessor properties (named and indexed).
    pub(crate) accessors: u32,
    /// Indexed properties (the length of dense elements, holes included).
    pub(crate) elements: u32,
    /// Whether the elements are sparse.
    pub(crate) sparse: bool,
    /// Bytes of the named storage out of line (the slot buffer's capacity).
    pub(crate) named_bytes: usize,
    /// Bytes of the element storage.
    pub(crate) element_bytes: usize,
}

/// Property storage of an object.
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
                shape: 0,
                slots: Vec::new(),
            },
            elements: Elements::Dense(Vec::new()),
        }
    }
}

impl PropertyMap {
    /// Approximate bytes this map owns out of line (named slots or the
    /// dictionary, and the elements).
    pub fn heap_bytes(&self) -> usize {
        use std::mem::size_of;
        let named = match &self.named {
            Named::Shaped { slots, .. } => slots.capacity() * size_of::<RawSlot>(),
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
    pub(crate) fn summary(&self) -> PropSummary {
        use std::mem::size_of;
        let accessor = |s: &RawSlot| u32::from(matches!(s, RawSlot::Accessor(_)));
        let (named, shape, mut accessors, named_bytes) = match &self.named {
            Named::Shaped { shape, slots } => (
                slots.len(),
                Some(*shape),
                slots.iter().map(accessor).sum::<u32>(),
                slots.capacity() * size_of::<RawSlot>(),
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

    /// Whether the map is in dictionary mode.
    pub fn is_dict(&self) -> bool {
        matches!(self.named, Named::Dict(_))
    }

    /// Shaped storage with shape `shape` and its slot values (one per
    /// property of the shape, in order).
    pub fn from_shape(shape: ShapeId, slots: Vec<RawSlot>) -> PropertyMap {
        PropertyMap {
            named: Named::Shaped { shape, slots },
            elements: Elements::Dense(Vec::new()),
        }
    }
}

/// Offsets within [`PropertyMap`] for the baseline JIT (see
/// [`crate::jit::JitLayout`]): `(named, shape, shaped slots, elements,
/// dense elements)`, the last ones relative to their enums.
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

pub(crate) fn jit_offsets() -> (usize, usize, usize, usize, usize) {
    let named = Named::Shaped {
        shape: 0,
        slots: Vec::new(),
    };
    let (shape, slots) = match &named {
        Named::Shaped { shape, slots } => (
            std::ptr::from_ref(shape) as usize - std::ptr::from_ref(&named) as usize,
            std::ptr::from_ref(slots) as usize - std::ptr::from_ref(&named) as usize,
        ),
        Named::Dict(_) => (0, 0),
    };
    let elements = Elements::Dense(Vec::new());
    let dense = match &elements {
        Elements::Dense(v) => {
            std::ptr::from_ref(v) as usize - std::ptr::from_ref(&elements) as usize
        }
        Elements::Sparse(_) => 0,
    };
    (
        std::mem::offset_of!(PropertyMap, named),
        shape,
        slots,
        std::mem::offset_of!(PropertyMap, elements),
        dense,
    )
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
                let i = shapes.find(*shape, key)? as usize;
                Some(shapes.props(*shape)[i].1)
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
            Named::Shaped { shape, slots } => {
                let i = shapes.find(*shape, key)? as usize;
                Some((shapes.props(*shape)[i].1, slots[i]))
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

    fn make_dict(&mut self, shapes: &Shapes) {
        if let Named::Shaped { shape, slots } = &mut self.named {
            let props = shapes.props(*shape);
            let mut d = Dict::default();
            for (i, (k, a)) in props.iter().enumerate() {
                d.index.insert(k.clone(), i);
                d.entries.push(Some((k.clone(), *a, slots[i])));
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
    pub(crate) fn set_named_raw(
        &mut self,
        shapes: &mut Shapes,
        key: PropertyKey,
        a: u8,
        slot: RawSlot,
    ) {
        match &mut self.named {
            Named::Shaped { shape, slots } => {
                let found = shapes.find(*shape, &key);
                let props = shapes.props(*shape);
                if let Some(i) = found {
                    if props[i as usize].1 == a {
                        slots[i as usize] = slot;
                        return;
                    }
                } else if props.len() < MAX_SHAPED
                    || (props.len() < MAX_SHAPED_NAMED && shapes.named_store.get())
                {
                    let ns = shapes.transition(*shape, &key, a);
                    *shape = ns;
                    let hint = shapes.chain_len(ns);
                    shapes.bufs.slots.reserve_toward(slots, 1, hint);
                    slots.push(slot);
                    return;
                }
                self.make_dict(shapes);
                self.set_named_raw(shapes, key, a, slot);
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
            Named::Shaped { shape, .. } => shapes.find(*shape, key).map(|i| i as usize),
            Named::Dict(d) => d.index.get(key).copied(),
        };
        let Some(i) = i else {
            return false;
        };
        let r = RawSlot::Data(shapes.prims.raw_heap(&value));
        match &mut self.named {
            Named::Shaped { slots, .. } => slots[i] = r,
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
            Named::Shaped { slots, .. } => slots.iter().for_each(|s| raw(t, s)),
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

    /// The slot at position `i` (see [`PropertyMap::ic_find`]) in either
    /// mode.
    #[inline]
    pub fn ic_slot(&self, i: u32) -> Option<&RawSlot> {
        match &self.named {
            Named::Shaped { slots, .. } => slots.get(i as usize),
            Named::Dict(d) => d.entries.get(i as usize)?.as_ref().map(|(_, _, s)| s),
        }
    }

    /// The value of the data property at position `i` in either mode.
    #[inline]
    pub fn ic_slot_data(&self, i: u32) -> Option<RawValue> {
        match self.ic_slot(i)? {
            RawSlot::Data(v) => Some(*v),
            RawSlot::Accessor(_) => None,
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

    /// Slot index of `key` in shaped mode with its attributes.
    pub fn shaped_slot(&self, shapes: &Shapes, key: &PropertyKey) -> Option<(u32, u8)> {
        match &self.named {
            Named::Shaped { shape, .. } => {
                let i = shapes.find(*shape, key)?;
                Some((i, shapes.props(*shape)[i as usize].1))
            }
            Named::Dict(_) => None,
        }
    }

    /// Reads data slot `i` in shaped mode (raw: valid until the next
    /// safepoint unless copied into raw storage).
    #[inline]
    pub fn slot_raw(&self, i: u32) -> Option<RawValue> {
        match &self.named {
            Named::Shaped { slots, .. } => match slots.get(i as usize) {
                Some(RawSlot::Data(v)) => Some(*v),
                _ => None,
            },
            Named::Dict(_) => None,
        }
    }

    /// Slot `i` in shaped mode.
    pub fn slot(&self, i: u32) -> Option<&RawSlot> {
        match &self.named {
            Named::Shaped { slots, .. } => slots.get(i as usize),
            Named::Dict(_) => None,
        }
    }

    /// Appends a slot in shaped mode, moving from shape `from` to `to`
    /// (which must be `from` plus one property). Returns false (and does
    /// nothing) unless the object has shape `from`.
    pub fn push_shaped(
        &mut self,
        shapes: &mut Shapes,
        from: ShapeId,
        to: ShapeId,
        slot: Slot,
    ) -> bool {
        match &mut self.named {
            Named::Shaped { shape, slots } if *shape == from => {
                *shape = to;
                let hint = shapes.chain_len(to);
                shapes.bufs.slots.reserve_toward(slots, 1, hint);
                let slot = match slot {
                    Slot::Data(v) => RawSlot::Data(shapes.prims.raw_heap(&v)),
                    Slot::Accessor(g, s) => RawSlot::Accessor(AccessorPair::new(g, s)),
                };
                slots.push(slot);
                true
            }
            _ => false,
        }
    }

    /// Makes room for one more named slot in shaped mode (through the
    /// recycled buffers), for code that appends slots itself (the baseline
    /// JIT's property-add fast path).
    pub fn reserve_named_slot(&mut self, shapes: &mut Shapes) {
        if let Named::Shaped { shape, slots } = &mut self.named {
            let hint = shapes.chain_len(*shape);
            shapes.bufs.slots.reserve_toward(slots, 1, hint);
        }
    }

    /// Reads the map's slot and element buffers, one value per cache line,
    /// and returns a value derived from them (see `Bufs::defer`).
    pub(crate) fn touch_buffers(&self) -> usize {
        let mut sum = 0;
        if let Named::Shaped { slots, .. } = &self.named {
            // Slots are 24 bytes: one in three is one per 64-byte line.
            for s in slots.iter().step_by(3) {
                sum += usize::from(matches!(s, RawSlot::Data(_)));
            }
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
        if let Named::Shaped { slots, .. } = &mut self.named {
            bufs.slots.give(std::mem::take(slots));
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

    /// Writes data slot `i` in shaped mode (`v`: valid storage, escaped if
    /// it is a primitive table entry).
    #[inline]
    pub fn set_slot_raw(&mut self, i: u32, v: RawValue) -> bool {
        match &mut self.named {
            Named::Shaped { slots, .. } => match slots.get_mut(i as usize) {
                Some(s @ RawSlot::Data(_)) => {
                    *s = RawSlot::Data(v);
                    true
                }
                _ => false,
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

    #[test]
    fn memory_grows_linearly_with_object_size() {
        let mut shapes = Shapes::default();
        shapes.named_store.set(true);
        let _ = build(&mut shapes, 0..500);
        let props: usize = shapes.chains.iter().map(|c| c.props.len()).sum();
        assert_eq!(props, 500);
    }
}
