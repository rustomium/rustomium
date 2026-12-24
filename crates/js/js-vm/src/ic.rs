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
//! with `depth > 0`, each cached prototype object still has its cached
//! shape. A shape also fixes the prototype (`docs/design-jsir.md` §15):
//! the receiver's shape implies that its prototype is `w1`, `w1`'s shape
//! that the next level is `w2`, and so on, and the last level's shape
//! whether the chain ends there (`MISSING`), so no prototype is loaded or
//! compared. The cached objects are not kept alive by the site; they are
//! read only after the guards before them passed, which proves that a
//! live object refers to them. A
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
//! # Extended sites
//!
//! The form above (the *plain* form) needs every guarded object in shaped
//! mode and at most four prototype levels, and compiled code reads it in
//! place. Kinds with the [`kind::X`] bit use the *extended* form, which
//! only the VM reads (compiled code reaches it through its VM helper):
//!
//! ```text
//! w0  receiver guard (bits 0..32) | kind | depth (up to 15) | flags | slot
//! w1  prototype chain: index in the VM's chain table (0..32) | the
//!     table's epoch (32..64); unused at depth 0
//! w7  kind-specific (X_ADD: the shape after the transition)
//! ```
//!
//! A *guard* word is `PropertyMap::ic_guard`: the shape id of an object in
//! shaped mode, or `DICT_GUARD` plus the layout version of a dictionary.
//! A version is a number no other dictionary layout of the VM has (given
//! out when a cache first asks, reset by every change of the dictionary's
//! keys, positions, attributes or data / accessor kinds), so like a shape
//! id it fixes where a key is and what it is; `slot` is then the entry's
//! position. A version, like a shape, also implies the prototype (it is
//! reset when the prototype changes). The chain table (`IcChains`) holds,
//! per chain, the `(object, guard)` pair of each level; a hit compares
//! each level's object's guard with its pair, exactly as the plain form
//! does with `w1..=6`. Nothing is ever told that a cache
//! exists: an entry is valid when its guards hold, so adding a property
//! anywhere on the chain (a new shape or a reset version), redefining or
//! deleting one, or replacing a prototype (the object then has another
//! shape or version) makes it miss. Extended sites cover dictionary-mode receivers
//! and prototypes (prototypes with more than 64 properties or with
//! redefined or deleted ones: `jQuery.fn`, the DOM interface prototypes)
//! and chains of five to fifteen levels (DOM wrappers).
//!
//! `SETTER` / `X_SETTER` are store kinds: the key is an accessor property
//! of the receiver (depth 0) or of prototype `depth`, and the store calls
//! its setter.
//!
//! # Notes for the baseline JIT (D-07)
//!
//! Compiled code can test a site exactly like the interpreter: load the
//! receiver's shape (`PropertyMap::shape`, `None` in dictionary mode),
//! compare it with `w0 & 0xffff_ffff`, check `kind` and, for prototype
//! kinds, the shape of each cached object; on success read slot `w0 >> 48`. A miss calls
//! back into the VM (the interpreter's `get_named_miss` / `set_named_miss`
//! paths), which refills the site, so generated code can keep reading the
//! site's words instead of baking shapes into the code. Shapes are never
//! freed, so a shape id stays meaningful for the VM's lifetime.
//!
//! # Keyed sites (`GetKeyed`)
//!
//! A `GetKeyed` instruction owns a [`KeyedCache`]: up to
//! `KEYED_ENTRIES` head words of own-property resolutions (the kinds
//! `OWN_DATA`, `OWN_ACCESSOR` and their extended forms, which use no other
//! word), each with the identity of its key string (the site keeps the
//! string alive, so the address cannot be reused while the entry names it).
//! A load `o[s]` with a string key that is not an array index hits an
//! entry whose key is `s` (by identity) and whose guard is `o`'s; no key is
//! hashed and no shape is searched. Every cacheable resolution (also from
//! the prototype chain) is recorded in a second VM-wide direct-mapped
//! megamorphic table of `KEYED_MEGA_SIZE` entries (two-way set
//! associative) with the layout of the named one, probed after the site: a site whose loop runs over many keys
//! (`for (k in props) ... props[k]`) keeps hitting there. Keys are the
//! property's own strings in the common cases (the enum cache of a shape,
//! `Object.keys`, string constants), so identity is enough; another string
//! with the same contents only misses and is resolved by the lookup.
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
use oxide_js_bytecode::code::{InlineCache, KEYED_ENTRIES, KeyedCache};

use crate::icstats::C;
use crate::object::{HostNamed, JsObject, ObjectKind};
use crate::shape::{DICT_GUARD, RawSlot, Slot, attrs};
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
    /// `length` of an Array receiver (any shape). At a store site: the
    /// site stored an Array's `length` before (`Vm::array_length_store`).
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
    /// Store: the key is an accessor at `slot` of the receiver (`depth`
    /// 0) or of prototype `depth`; calls its setter.
    pub const SETTER: u8 = 11;
    /// Primitive receiver: the key is not found on the `depth` prototypes
    /// of its chain (laid out as for [`PRIM_DATA`]), the last of which has
    /// a null prototype: `undefined`.
    pub const PRIM_MISSING: u8 = 12;
    /// Keyed megamorphic table only: the key is not an own property of a
    /// receiver with guard `head_shape` (the prototype chain was not looked
    /// at). Answers `hasOwnProperty` (`Vm::keyed_has_own`), never a load.
    pub const ABSENT: u8 = 13;
    /// Bit of the kinds in the extended form (see the module docs); the
    /// other bits say what the plain kind of that number says.
    pub const X: u8 = 0x20;
    /// Own data property at position `slot` of a dictionary-mode receiver
    /// (loads, and stores to a writable one).
    pub const X_OWN_DATA: u8 = X | OWN_DATA;
    /// Own accessor of a dictionary-mode receiver.
    pub const X_OWN_ACCESSOR: u8 = X | OWN_ACCESSOR;
    /// [`PROTO_DATA`] in the extended form.
    pub const X_PROTO_DATA: u8 = X | PROTO_DATA;
    /// [`PROTO_ACCESSOR`] in the extended form.
    pub const X_PROTO_ACCESSOR: u8 = X | PROTO_ACCESSOR;
    /// [`MISSING`] in the extended form.
    pub const X_MISSING: u8 = X | MISSING;
    /// [`ADD`] in the extended form (the receiver is in shaped mode).
    pub const X_ADD: u8 = X | ADD;
    /// [`SETTER`] in the extended form.
    pub const X_SETTER: u8 = X | SETTER;
    /// [`PRIM_DATA`] in the extended form: the chain (`w1`, as for every
    /// extended kind) starts at the realm's prototype for the primitive's
    /// type, which a hit compares with the chain's first object.
    pub const X_PRIM_DATA: u8 = X | PRIM_DATA;
    /// [`PRIM_MISSING`] in the extended form.
    pub const X_PRIM_MISSING: u8 = X | PRIM_MISSING;
    /// Global lexical binding `w2`.
    pub const GLOBAL_LEX: u8 = 16;
    /// Global object dictionary entry `w2`.
    pub const GLOBAL_DICT: u8 = 17;
    /// Global object (shaped) slot `w2`.
    pub const GLOBAL_SHAPED: u8 = 18;
}

/// Maximum prototype levels a plain site guards.
const MAX_DEPTH: usize = 4;

/// Maximum prototype levels an extended site guards (the head's depth
/// field has four bits).
const MAX_X_DEPTH: usize = 15;

/// Chains the chain table holds before it starts over.
const MAX_CHAINS: usize = 1 << 14;

/// One level of a prototype chain guard: the object (`ObjRef::to_bits`)
/// and its guard word.
type Level = (u64, u32);

/// The prototype chains extended sites guard on (see the module docs):
/// each distinct chain once, referred to by index. Objects are named by
/// their handle bits and not kept alive: an entry whose object died can
/// only fail to match. When the table is full it is emptied and its epoch
/// changes, which makes every site referring to the old contents miss.
#[derive(Debug, Default)]
pub(crate) struct IcChains {
    entries: Vec<Box<[Level]>>,
    index: oxide_js_bytecode::hash::FastHashMap<Box<[Level]>, u32>,
    epoch: u32,
}

impl IcChains {
    /// The site word (`w1`) for the chain `levels`.
    fn intern(&mut self, levels: &[Level]) -> u64 {
        let i = match self.index.get(levels) {
            Some(&i) => i,
            None => {
                if self.entries.len() >= MAX_CHAINS {
                    self.entries.clear();
                    self.index.clear();
                    self.epoch = self.epoch.wrapping_add(1);
                }
                let i = self.entries.len() as u32;
                self.entries.push(levels.into());
                self.index.insert(levels.into(), i);
                i
            }
        };
        u64::from(i) | (u64::from(self.epoch) << 32)
    }

    /// The chain site word `w` refers to, if the table still has it.
    #[inline]
    fn get(&self, w: u64) -> Option<&[Level]> {
        if (w >> 32) as u32 != self.epoch {
            return None;
        }
        self.entries.get(w as u32 as usize).map(|b| &**b)
    }
}

/// What a store through a site resolved to.
pub(crate) enum StoreHit {
    /// The store was done.
    Done,
    /// Call this setter with the receiver and the value.
    Setter(ObjRef),
    /// The site does not apply.
    Miss,
}

/// Entries of the megamorphic cache (a power of two).
pub(crate) const MEGA_SIZE: usize = 4096;

/// A megamorphic cache entry (see the module docs).
#[derive(Debug, Default)]
pub(crate) struct MegaEntry {
    name: Option<crate::value::JsStr>,
    store: bool,
    ic: InlineCache,
}

/// The megamorphic cache entry for (receiver guard, name identity,
/// load/store); the guard implies the receiver's prototype.
fn mega_index(shape: u32, name: &crate::value::JsStr, store: bool) -> usize {
    ((shape as usize).wrapping_mul(0x9E37_79B1)
        ^ (name.addr() >> 4)
        ^ (usize::from(store) * 0x5bd1))
        & (MEGA_SIZE - 1)
}

/// Entries of the keyed megamorphic cache (a power of two).
pub(crate) const KEYED_MEGA_SIZE: usize = 2048;

/// The keyed megamorphic cache entry for (receiver guard, key identity;
/// the guard implies the receiver's prototype): the top bits of a
/// multiplicative hash (shape ids are small consecutive numbers and key
/// addresses share their low and high bits).
#[inline(always)]
fn keyed_index(shape: u32, key: &crate::value::JsStr) -> usize {
    let h = u64::from(shape).wrapping_mul(KEYED_HASH_SHAPE)
        ^ (key.addr() as u64).wrapping_mul(KEYED_HASH_KEY);
    (h >> KEYED_HASH_SHIFT) as usize
}

/// The multipliers and the shift of `keyed_index`, which compiled code
/// computes too.
pub const KEYED_HASH_SHAPE: u64 = 0x9E37_79B9_7F4A_7C15;
#[allow(missing_docs)]
pub const KEYED_HASH_KEY: u64 = 0xC2B2_AE3D_27D4_EB4F;
#[allow(missing_docs)]
pub const KEYED_HASH_SHIFT: u32 = 64 - KEYED_MEGA_SIZE.trailing_zeros();

/// Offsets within a [`MegaEntry`] for the JIT layout: its size, the key
/// string and the resolution's words.
pub(crate) fn mega_entry_layout() -> (usize, usize, usize) {
    (
        std::mem::size_of::<MegaEntry>(),
        std::mem::offset_of!(MegaEntry, name),
        std::mem::offset_of!(MegaEntry, ic),
    )
}

/// Whether head `h` is an own-property resolution a keyed site keeps.
#[inline(always)]
fn keyed_own_kind(h: u64) -> bool {
    matches!(
        head_kind(h),
        kind::OWN_DATA | kind::OWN_ACCESSOR | kind::X_OWN_DATA | kind::X_OWN_ACCESSOR
    )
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

/// How an object may be the receiver of a site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recv {
    /// Not at all (a proxy, a typed array, an opaque host object, ...).
    No,
    /// Its named properties are ordinary.
    Plain,
    /// A host object with a named getter consulted after the prototype
    /// chain ([`HostNamed::Fallback`]): what is found on the object or its
    /// chain is cached; a missing property and the addition of one are
    /// not.
    Fallback,
    /// A host object with a named getter consulted before the prototype
    /// chain ([`HostNamed::Override`]): own properties are cached for
    /// loads; anything else only after the getter declined the key; of the
    /// stores, only those that reach a setter.
    Override,
}

/// The receiver class of an object of kind `kind`.
#[inline(always)]
pub fn recv_class(kind: &ObjectKind) -> Recv {
    match kind {
        ObjectKind::Host(h) => match h.class.exotic {
            None => Recv::Plain,
            Some(e) => host_recv_class(e.named),
        },
        k if plain_for_ic(k) => Recv::Plain,
        _ => Recv::No,
    }
}

#[inline(never)]
fn host_recv_class(named: HostNamed) -> Recv {
    if !crate::icstats::knobs().host {
        return Recv::No;
    }
    match named {
        HostNamed::Opaque => Recv::No,
        HostNamed::Ordinary => Recv::Plain,
        HostNamed::Fallback => Recv::Fallback,
        HostNamed::Override => Recv::Override,
    }
}

/// Whether an object passing the guard of a load site with head `h` may
/// use it. `declined`: the object's named getter was asked for the key
/// and declined it (see [`Recv::Override`]).
#[inline(always)]
pub fn load_ok(h: u64, ob: &JsObject, declined: bool) -> bool {
    match recv_class(&ob.kind) {
        Recv::Plain => h & FLAG_LENGTH == 0 || !matches!(ob.kind, ObjectKind::Array { .. }),
        Recv::No => false,
        Recv::Fallback => head_kind(h) & !kind::X != kind::MISSING,
        Recv::Override => {
            declined || matches!(head_kind(h) & !kind::X, kind::OWN_DATA | kind::OWN_ACCESSOR)
        }
    }
}

/// [`load_ok`] before any named getter was asked.
#[inline(always)]
pub fn receiver_ok(h: u64, ob: &JsObject) -> bool {
    load_ok(h, ob, false)
}

/// Whether an object passing the guard of a store site with head `h` may
/// use it.
#[inline(always)]
pub fn store_ok(h: u64, ob: &JsObject) -> bool {
    match recv_class(&ob.kind) {
        Recv::Plain => h & FLAG_LENGTH == 0 || !matches!(ob.kind, ObjectKind::Array { .. }),
        Recv::No => false,
        Recv::Fallback => matches!(head_kind(h) & !kind::X, kind::OWN_DATA | kind::SETTER),
        Recv::Override => head_kind(h) & !kind::X == kind::SETTER,
    }
}

#[inline(always)]
pub fn head_slot(h: u64) -> u32 {
    (h >> 48) as u32
}

fn head(shape: u32, kind: u8, depth: usize, slot: u32) -> u64 {
    u64::from(shape) | (u64::from(kind) << 32) | ((depth as u64) << 40) | (u64::from(slot) << 48)
}

/// The head of an `ARRAY_LENGTH` site (no shape: any Array).
pub(crate) fn array_length_head() -> u64 {
    head(0, kind::ARRAY_LENGTH, 0, 0)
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
        // Exotic for integer indices (mapped arguments) and canonical
        // numeric strings (typed arrays) only, which sites never cache
        // (see `uncacheable_key`).
        ObjectKind::Arguments(_) | ObjectKind::TypedArray(_) => crate::icstats::knobs().arguments,
        ObjectKind::Host(h) => match h.class.exotic {
            None => true,
            Some(e) => host_recv_class(e.named) == Recv::Plain,
        },
        _ => false,
    }
}

/// What a property load hit produced.
pub(crate) enum LoadHit {
    /// The value (raw: valid until the next safepoint unless copied into
    /// raw storage).
    Raw(RawValue),
    /// Call this getter with the receiver.
    Getter(Option<ObjRef>),
}

fn is_length(key: &PropertyKey) -> bool {
    matches!(key, PropertyKey::String(s) if s.eq_str("length"))
}

/// Keys no site caches: array indices and the other canonical numeric
/// strings (`"-0"`, `"1.5"`, `"NaN"`, `"Infinity"`), which typed arrays
/// answer themselves. Checked when a site is filled; a site's key is fixed.
fn uncacheable_key(key: &PropertyKey) -> bool {
    key.canonical_numeric_index().is_some()
}

/// A prototype chain walked for a cache being filled (see `Vm::ic_walk`).
struct IcWalk {
    /// The levels walked.
    levels: [Level; MAX_X_DEPTH],
    /// How many.
    depth: usize,
    /// The first level with the key: its depth (from 1), the key's
    /// position there and its attributes.
    found: Option<(usize, u32, u8)>,
    /// Whether a level is in dictionary mode.
    dict: bool,
}

/// The store counter for a reason `Vm::ic_walk` gave.
fn store_why(c: C) -> C {
    match c {
        C::LoadWhyDepth => C::StoreWhyDepth,
        C::LoadWhyProtoKind => C::StoreWhyProtoKind,
        C::LoadWhyProtoDict => C::StoreWhyProtoDict,
        _ => C::StoreWhyOther,
    }
}

impl Vm {
    /// Checks the prototype chain guard of a site with `depth` levels
    /// whose receiver guard passed; returns the last prototype (the
    /// holder) or `None` on a mismatch. A shape implies the prototype
    /// (`docs/design-jsir.md` §15): the receiver's shape says that level 1
    /// is the site's object `w1`, whose shape says that level 2 is `w2`,
    /// and so on, and the last level's shape says whether the chain ends
    /// there. So each level is the site's object, and only its shape is
    /// compared (the object is alive: the dominating guard proved that a
    /// live object refers to it).
    #[inline]
    fn ic_chain(&self, ic: &InlineCache, depth: usize) -> Option<ObjRef> {
        let w = &ic.0;
        let mut holder = None;
        for i in 0..depth {
            let cur = ObjRef::from_bits(w[1 + i].get());
            let shapes = w[5 + i / 2].get();
            let want = if i % 2 == 0 {
                shapes as u32
            } else {
                (shapes >> 32) as u32
            };
            if self.shape_of(cur) != Some(want) {
                return None;
            }
            holder = Some(cur);
        }
        holder
    }

    /// The code of the getter (`setter`: the setter) a plain named site
    /// resolves to on a prototype (`PROTO_ACCESSOR`, `SETTER` at depth 1 to
    /// 4) while its cached chain still holds, if it is a bytecode function:
    /// what optimized code inlines behind a guard on the function's code
    /// (design-jsir.md §14.26). Reads no receiver; checks each level's
    /// object is alive and has its cached shape.
    pub fn jit_site_accessor(
        &self,
        ic: &InlineCache,
        setter: bool,
    ) -> Option<std::rc::Rc<oxide_js_bytecode::code::CodeBlock>> {
        let h = ic.0[0].get();
        let want = if setter {
            kind::SETTER
        } else {
            kind::PROTO_ACCESSOR
        };
        let depth = head_depth(h);
        if head_kind(h) != want || !(1..=4).contains(&depth) {
            return None;
        }
        let w = &ic.0;
        let mut holder = None;
        for i in 0..depth {
            let cur = ObjRef::from_bits(w[1 + i].get());
            self.try_obj(cur)?;
            let shapes = w[5 + i / 2].get();
            let s = if i % 2 == 0 {
                shapes as u32
            } else {
                (shapes >> 32) as u32
            };
            if self.shape_of(cur) != Some(s) {
                return None;
            }
            holder = Some(cur);
        }
        let pair = self.try_obj(holder?)?.props.slot_pair(head_slot(h))?;
        let f = if setter { pair.setter() } else { pair.getter() }?;
        match &self.try_obj(f)?.kind {
            ObjectKind::Function(fd) => Some(fd.code.clone()),
            _ => None,
        }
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

    /// A load through a site for primitive receiver `recv` (a method of
    /// its prototype chain, or a property missing from it), answered with
    /// the word in the holder's slot (nothing is decoded); `None` on a
    /// miss. A string's `length` is [`Vm::ic_prim_length_raw`]'s.
    #[inline]
    pub(crate) fn ic_prim_load_raw(&self, ic: &InlineCache, recv: RawValue) -> Option<RawValue> {
        let h = ic.0[0].get();
        let k = head_kind(h);
        if !matches!(
            k,
            kind::PRIM_DATA | kind::PRIM_MISSING | kind::X_PRIM_DATA | kind::X_PRIM_MISSING
        ) {
            return None;
        }
        let i = self.intrinsics();
        let start = match recv.unpack() {
            Raw::String(_) => i.string_prototype,
            Raw::Number(_) => i.number_prototype,
            Raw::Bool(_) => i.boolean_prototype,
            _ => return None,
        };
        if k & kind::X == 0 {
            self.ic_prim_walk(ic, h, start)
        } else {
            self.ic_prim_walk_x(ic, h, start)
        }
    }

    /// The prototype-chain part of a `PRIM_DATA` or `PRIM_MISSING` hit from
    /// `start`. Level 1 is compared with the realm's prototype `start`;
    /// from there each level's shape implies the next level (see
    /// [`Vm::ic_chain`]).
    fn ic_prim_walk(&self, ic: &InlineCache, h: u64, start: ObjRef) -> Option<RawValue> {
        let w = &ic.0;
        let depth = head_depth(h);
        let missing = head_kind(h) == kind::PRIM_MISSING;
        if depth == 0 || start.to_bits() != w[1].get() {
            return None;
        }
        for i in 0..depth {
            let cur = ObjRef::from_bits(w[1 + i].get());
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
                if missing {
                    // The shape implies the null prototype.
                    return Some(RawValue::Undefined);
                }
                return po.props.slot_raw(head_slot(h));
            }
        }
        None
    }

    /// [`Vm::ic_prim_walk`] for the extended kinds: the chain table's
    /// levels, the first of which must be the realm's prototype `start`;
    /// each level's guard word (a shape, or a dictionary's layout
    /// version) implies the next level and where the key is.
    fn ic_prim_walk_x(&self, ic: &InlineCache, h: u64, start: ObjRef) -> Option<RawValue> {
        let levels = self.ic_chains.get(ic.0[1].get())?;
        if levels.len() != head_depth(h) || levels.first()?.0 != start.to_bits() {
            return None;
        }
        let mut holder = None;
        for &(bits, guard) in levels {
            let po = self.try_obj(ObjRef::from_bits(bits))?;
            if po.props.ic_guard() != guard {
                return None;
            }
            holder = Some(po);
        }
        if head_kind(h) == kind::X_PRIM_MISSING {
            // The last level's guard implies the null prototype.
            return Some(RawValue::Undefined);
        }
        holder?.props.ic_slot_data(head_slot(h))
    }

    /// `OXJS_IC_VERIFY`: panics unless the load of `key` on primitive
    /// `recv` that a site answered with `hit` is what a lookup along the
    /// primitive's prototype chain finds.
    #[cold]
    #[inline(never)]
    pub(crate) fn ic_verify_prim_load(&self, recv: &Value, key: &PropertyKey, hit: RawValue) {
        if matches!(recv, Value::String(_)) && is_length(key) {
            return;
        }
        let found = self
            .prim_proto(recv)
            .and_then(|p| self.ic_pure_lookup(p, key));
        let ok = match &found {
            Some((_, _, _, RawSlot::Data(d))) => hit == *d,
            Some(_) => false,
            None => hit.is_undefined(),
        };
        assert!(
            ok,
            "oxide-js: inline cache load of {key:?} on a primitive disagrees with the lookup: {found:?}"
        );
    }

    /// Records how a load of `key` on primitive `recv` resolves.
    pub(crate) fn ic_fill_prim_load(&mut self, ic: &InlineCache, recv: &Value, key: &PropertyKey) {
        if matches!(recv, Value::String(_)) && is_length(key) {
            ic.0[0].set(head(0, kind::PRIM_LENGTH, 0, 0));
            return;
        }
        if uncacheable_key(key) {
            return;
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
                // A prototype in dictionary mode (a page that redefined
                // or deleted methods of `String.prototype`, or gave it
                // more properties than a shape holds).
                drop(po);
                return self.ic_fill_prim_load_x(ic, start, key);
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
        // Not found anywhere (`"div".defaultProps`, a feature test on a
        // string): every level is guarded, and the chain ends there.
        if depth > 0 && crate::icstats::knobs().prim_missing {
            self.ic_write_chain(ic, &chain, &shapes);
            ic.0[0].set(head(0, kind::PRIM_MISSING, depth, 0));
        }
    }

    /// [`Vm::ic_fill_prim_load`] in the extended form, for chains with a
    /// dictionary-mode prototype (data properties and missing ones only).
    fn ic_fill_prim_load_x(&mut self, ic: &InlineCache, start: ObjRef, key: &PropertyKey) {
        let knobs = crate::icstats::knobs();
        if !knobs.dict {
            return;
        }
        let mut levels = [(0u64, 0u32); MAX_X_DEPTH];
        let mut depth = 0;
        let mut found = None;
        let mut p = Some(start);
        while let Some(cur) = p {
            if depth == MAX_X_DEPTH {
                return;
            }
            let po = self.obj(cur);
            let plain = plain_for_ic(&po.kind) || matches!(po.kind, ObjectKind::String(_));
            if !plain
                || (matches!(po.kind, ObjectKind::Array { .. } | ObjectKind::String(_))
                    && is_length(key))
            {
                return;
            }
            let Some(guard) = po.props.ic_guard_assign(&self.shapes) else {
                return;
            };
            levels[depth] = (cur.to_bits(), guard);
            depth += 1;
            match po.props.ic_find(&self.shapes, key) {
                Some((slot, a)) => {
                    if a & attrs::ACCESSOR != 0 || self.dynamic_function_key(&po.kind, key) {
                        return;
                    }
                    found = Some(slot);
                    break;
                }
                // An entry beyond the positions a cache can hold.
                None if po.props.is_dict() && po.props.contains(&self.shapes, key) => return,
                None => {}
            }
            p = po.proto;
        }
        let k = match found {
            Some(_) => kind::X_PRIM_DATA,
            None if knobs.prim_missing => kind::X_PRIM_MISSING,
            None => return,
        };
        let id = self.ic_chains.intern(&levels[..depth]);
        ic.0[1].set(id);
        ic.0[0].set(head(0, k, depth, found.unwrap_or(0)));
    }

    /// The prototype chain guard of an extended site with `depth` levels
    /// whose receiver guard passed (see the module docs): the last
    /// prototype (the holder), or `None` on a mismatch. A guard word (a
    /// shape, or a dictionary's layout version) implies the prototype, so
    /// as in [`Vm::ic_chain`] each level is the table's object and only its
    /// guard is compared.
    #[inline]
    fn ic_chain_x(&self, ic: &InlineCache, depth: usize) -> Option<crate::compact::ObjView<'_>> {
        let levels = self.ic_chains.get(ic.0[1].get())?;
        if levels.len() != depth {
            return None;
        }
        let mut holder = None;
        for &(bits, guard) in levels {
            let po = self.try_obj(ObjRef::from_bits(bits))?;
            if po.props.ic_guard() != guard {
                return None;
            }
            holder = Some(po);
        }
        holder
    }

    /// A load through a site whose receiver guard (`ob` has guard word
    /// `head_shape(h)` and passes `receiver_ok`) already passed.
    /// `ob` is what [`Vm::recv_view`] gives for receiver `o`.
    pub(crate) fn ic_load_hit(
        &self,
        ic: &InlineCache,
        o: ObjRef,
        ob: &JsObject,
        h: u64,
    ) -> Option<LoadHit> {
        // The kinds say whether the slot is a data property's or an
        // accessor's, and the guards imply it (the shape, or the layout
        // version of a dictionary): an accessor's getter is read from the
        // holder at every hit.
        fn getter(p: crate::shape::AccessorPair) -> LoadHit {
            LoadHit::Getter(p.getter())
        }
        // A compact object's own properties are its words (it has no
        // accessors of its own).
        if let Some((w, hd)) = self.c_unforwarded(o) {
            match head_kind(h) {
                kind::OWN_DATA | kind::X_OWN_DATA => {
                    return self.c_slot(w, hd, head_slot(h)).map(LoadHit::Raw);
                }
                kind::OWN_ACCESSOR | kind::X_OWN_ACCESSOR | kind::ARRAY_LENGTH => return None,
                _ => {}
            }
        }
        match head_kind(h) {
            kind::OWN_DATA => ob.props.slot_raw(head_slot(h)).map(LoadHit::Raw),
            kind::OWN_ACCESSOR => ob.props.slot_pair(head_slot(h)).map(getter),
            kind::PROTO_DATA => {
                let holder = self.ic_chain(ic, head_depth(h))?;
                let v = self.slot_of(holder, head_slot(h))?;
                Some(LoadHit::Raw(v))
            }
            kind::PROTO_ACCESSOR => {
                let holder = self.ic_chain(ic, head_depth(h))?;
                self.try_obj(holder)?
                    .props
                    .slot_pair(head_slot(h))
                    .map(getter)
            }
            kind::ARRAY_LENGTH => match ob.kind {
                ObjectKind::Array { length, .. } => Some(LoadHit::Raw(RawValue::uint(length))),
                _ => None,
            },
            kind::MISSING => {
                // The last level's shape (the receiver's at depth 0)
                // implies the null prototype.
                if head_depth(h) > 0 {
                    self.ic_chain(ic, head_depth(h))?;
                }
                Some(LoadHit::Raw(RawValue::Undefined))
            }
            kind::X_OWN_DATA => ob.props.ic_slot_data(head_slot(h)).map(LoadHit::Raw),
            kind::X_OWN_ACCESSOR => ob.props.ic_slot_pair(head_slot(h)).map(getter),
            kind::X_PROTO_DATA => {
                let holder = self.ic_chain_x(ic, head_depth(h))?;
                holder.props.ic_slot_data(head_slot(h)).map(LoadHit::Raw)
            }
            kind::X_PROTO_ACCESSOR => {
                let holder = self.ic_chain_x(ic, head_depth(h))?;
                holder.props.ic_slot_pair(head_slot(h)).map(getter)
            }
            kind::X_MISSING => {
                if head_depth(h) > 0 {
                    self.ic_chain_x(ic, head_depth(h))?;
                }
                Some(LoadHit::Raw(RawValue::Undefined))
            }
            _ => None,
        }
    }

    /// Debug builds: panics unless the shape of `ob` (in shaped mode)
    /// implies its prototype (`docs/design-jsir.md` §15).
    #[inline]
    pub(crate) fn check_proto_shape(&self, ob: &JsObject) {
        if cfg!(debug_assertions)
            && let Some(s) = ob.props.shape()
        {
            assert_eq!(
                self.shapes.proto_bits_of(s),
                crate::shape::proto_bits(ob.proto),
                "oxide-js: the shape of an object does not imply its prototype"
            );
        }
    }

    /// The first object from `o` along its prototype chain that has own
    /// named property `key`, by plain lookups: its depth (0: `o`), the
    /// key's position there (see `PropertyMap::ic_find`), attributes and
    /// slot. For `OXJS_IC_VERIFY`.
    fn ic_pure_lookup(&self, o: ObjRef, key: &PropertyKey) -> Option<(usize, u32, u8, RawSlot)> {
        let mut cur = Some(o);
        let mut depth = 0;
        while let Some(c) = cur {
            let ob = self.obj(c);
            if let Some(s) = ob.props.shape() {
                assert_eq!(
                    self.shapes.proto_bits_of(s),
                    crate::shape::proto_bits(ob.proto),
                    "oxide-js: the shape of an object does not imply its prototype"
                );
            }
            if let Some((a, s)) = ob.props.get_named_raw(&self.shapes, key) {
                let pos = ob
                    .props
                    .ic_find(&self.shapes, key)
                    .map_or(u32::MAX, |f| f.0);
                return Some((depth, pos, a, s));
            }
            depth += 1;
            cur = ob.proto;
        }
        None
    }

    /// `OXJS_IC_VERIFY`: panics unless the load of `key` on `o` that a
    /// cache entry answered with `hit` is what a lookup finds.
    #[cold]
    #[inline(never)]
    pub(crate) fn ic_verify_load(&self, o: ObjRef, key: &PropertyKey, hit: &LoadHit) {
        let found = self.ic_pure_lookup(o, key);
        let ok = match (hit, &found) {
            (LoadHit::Raw(r), Some((_, _, _, RawSlot::Data(d)))) => r == d,
            (LoadHit::Raw(r), None) => r.is_undefined(),
            (LoadHit::Getter(g), Some((_, _, _, RawSlot::Accessor(p)))) => p.getter() == *g,
            _ => false,
        };
        assert!(
            ok,
            "oxide-js: inline cache load of {key:?} disagrees with the lookup: {:?} (kind {:?})",
            found,
            self.obj_for_kind(o).kind
        );
    }

    /// `OXJS_IC_VERIFY`: panics if the store of `key` on `o` that the site
    /// with head `h` is about to answer is not what `[[Set]]` does.
    #[cold]
    #[inline(never)]
    pub(crate) fn ic_verify_store(&self, ic: &InlineCache, o: ObjRef, key: &PropertyKey, h: u64) {
        let ob = self.obj(o);
        let (k, depth, slot) = (head_kind(h), head_depth(h), head_slot(h));
        let found = self.ic_pure_lookup(o, key);
        let chain = |_to_null: bool| -> bool {
            if depth == 0 {
                return true;
            }
            if k & kind::X == 0 {
                self.ic_chain(ic, depth).is_some()
            } else {
                self.ic_chain_x(ic, depth).is_some()
            }
        };
        let ok = match k & !kind::X {
            // The store writes position `slot` of the receiver: it must be
            // the key's writable data property.
            kind::OWN_DATA => matches!(
                found,
                Some((0, pos, a, RawSlot::Data(_))) if pos == slot && a & attrs::WRITABLE != 0
            ),
            kind::ADD => {
                if !ob.extensible || !chain(true) {
                    return;
                }
                let mut ok = ob.props.get_named_raw(&self.shapes, key).is_none();
                let mut cur = ob.proto;
                while let Some(c) = cur {
                    let po = self.obj(c);
                    if let Some((a, _)) = po.props.get_named_raw(&self.shapes, key) {
                        ok &= a & (attrs::ACCESSOR | attrs::WRITABLE) == attrs::WRITABLE;
                    }
                    cur = po.proto;
                }
                ok
            }
            kind::SETTER => {
                if !chain(false) {
                    return;
                }
                let holder = if depth == 0 {
                    Some(self.obj(o))
                } else if k & kind::X == 0 {
                    self.ic_chain(ic, depth).and_then(|p| self.try_obj(p))
                } else {
                    self.ic_chain_x(ic, depth)
                };
                // The key must be an accessor at that position of the
                // holder; with a setter the store calls it, without one
                // the site misses.
                match (holder, found) {
                    (Some(holder), Some((d, pos, _, RawSlot::Accessor(q)))) => {
                        d == depth
                            && pos == slot
                            && holder
                                .props
                                .ic_slot_pair(slot)
                                .is_some_and(|p| p.setter() == q.setter())
                    }
                    (Some(_), _) => false,
                    (None, _) => true,
                }
            }
            _ => true,
        };
        assert!(
            ok,
            "oxide-js: inline cache store of {key:?} (site kind {k:#x}, depth {depth}, slot {slot}) \
             disagrees with the lookup: {:?} (kind {:?})",
            found, ob.kind
        );
    }

    /// Megamorphic cache load for an object receiver with guard word
    /// `guard` that missed its site; on a hit the entry is also copied to
    /// `site` (so a site that missed only because it was empty or saw
    /// another shape last time hits directly next time).
    #[inline]
    pub(crate) fn mega_load(
        &self,
        site: &InlineCache,
        o: ObjRef,
        ob: &JsObject,
        guard: u32,
        name: &crate::value::JsStr,
        declined: bool,
    ) -> Option<LoadHit> {
        let e = self.mega.get(mega_index(guard, name, false))?;
        if e.store || !e.name.as_ref().is_some_and(|n| n.ptr_eq(name)) {
            return None;
        }
        let h = e.ic.0[0].get();
        if head_shape(h) != guard || !load_ok(h, ob, declined) {
            return None;
        }
        let hit = self.ic_load_hit(&e.ic, o, ob, h)?;
        install(site, &e.ic);
        Some(hit)
    }

    /// Megamorphic cache store for an object receiver with guard word
    /// `guard` (see [`Vm::ic_store_hit`]).
    #[inline]
    pub(crate) fn mega_store(
        &mut self,
        site: &InlineCache,
        o: ObjRef,
        guard: u32,
        name: &crate::value::JsStr,
        v: &Value,
    ) -> StoreHit {
        let Some(e) = self.mega.get(mega_index(guard, name, true)) else {
            return StoreHit::Miss;
        };
        if !e.store || !e.name.as_ref().is_some_and(|n| n.ptr_eq(name)) {
            return StoreHit::Miss;
        }
        let h = e.ic.0[0].get();
        if head_shape(h) != guard || !store_ok(h, &self.recv_view(o).0) {
            return StoreHit::Miss;
        }
        let local = InlineCache::default();
        copy_ic(&local, &e.ic);
        let done = self.ic_store_hit(&local, o, h, v);
        if !matches!(done, StoreHit::Miss) {
            install(site, &local);
        }
        done
    }

    /// Records a resolution (in `src`) in the megamorphic cache.
    pub(crate) fn mega_put(&mut self, name: &crate::value::JsStr, store: bool, src: &InlineCache) {
        let h = src.0[0].get();
        if !matches!(
            head_kind(h) & !kind::X,
            kind::OWN_DATA
                | kind::OWN_ACCESSOR
                | kind::PROTO_DATA
                | kind::PROTO_ACCESSOR
                | kind::MISSING
                | kind::ADD
                | kind::SETTER
        ) {
            return;
        }
        if self.mega.is_empty() {
            self.mega.resize_with(MEGA_SIZE, MegaEntry::default);
        }
        let e = &mut self.mega[mega_index(head_shape(h), name, store)];
        e.name = Some(name.clone());
        e.store = store;
        copy_ic(&e.ic, src);
    }

    /// `o[s]` (a string key that is not an array index) through keyed
    /// site `site`, then the keyed megamorphic cache (see the module
    /// docs). `None`: a miss (nothing done). Only receivers whose named
    /// properties are ordinary are answered.
    #[inline]
    pub(crate) fn keyed_site_load(
        &self,
        site: &KeyedCache,
        o: ObjRef,
        s: &crate::value::JsStr,
    ) -> Option<LoadHit> {
        let (ob, guard) = self.recv_view(o);
        if recv_class(&ob.kind) != Recv::Plain {
            return None;
        }
        let compact = self.c_unforwarded(o);
        let addr = s.addr();
        for i in 0..KEYED_ENTRIES {
            if site.keys[i].get() != addr {
                continue;
            }
            let h = site.heads[i].get();
            if head_shape(h) != guard || !load_ok(h, &ob, false) {
                continue;
            }
            let hit = match (head_kind(h), compact) {
                (kind::OWN_DATA | kind::X_OWN_DATA, Some((w, hd))) => {
                    self.c_slot(w, hd, head_slot(h)).map(LoadHit::Raw)
                }
                (_, Some(_)) => None,
                (kind::OWN_DATA, None) => ob.props.slot_raw(head_slot(h)).map(LoadHit::Raw),
                (kind::OWN_ACCESSOR, None) => ob
                    .props
                    .slot_pair(head_slot(h))
                    .map(|p| LoadHit::Getter(p.getter())),
                (kind::X_OWN_DATA, None) => ob.props.ic_slot_data(head_slot(h)).map(LoadHit::Raw),
                (kind::X_OWN_ACCESSOR, None) => ob
                    .props
                    .ic_slot_pair(head_slot(h))
                    .map(|p| LoadHit::Getter(p.getter())),
                _ => None,
            };
            if hit.is_some() {
                if crate::icstats::on() {
                    crate::icstats::count(C::KeyedGetSite);
                }
                return hit;
            }
        }
        if guard == DICT_GUARD {
            return None;
        }
        let i = keyed_index(guard, s);
        let e = [i, i ^ 1].into_iter().find_map(|i| {
            let e = self.keyed_mega.get(i)?;
            let h = e.ic.0[0].get();
            (e.name.as_ref().is_some_and(|n| n.ptr_eq(s)) && head_shape(h) == guard).then_some(e)
        })?;
        let h = e.ic.0[0].get();
        if !load_ok(h, &ob, false) {
            return None;
        }
        let hit = self.ic_load_hit(&e.ic, o, &ob, h)?;
        // Only into free entries: a site cycling over more keys than it
        // holds would otherwise shift its entries at every load.
        if keyed_own_kind(h) && site.has_room() {
            site.insert(s, h);
        }
        if crate::icstats::on() {
            crate::icstats::count(C::KeyedGetMega);
        }
        Some(hit)
    }

    /// Whether ordinary object `ob` has own property `s`, if the keyed
    /// megamorphic cache knows how `ob[s]` resolves for `ob`'s guard: an
    /// own property (true), or one found on the prototype chain or nowhere
    /// (false). `None`: not cached. (`hasOwnProperty` tests precede keyed
    /// loads of the same keys in for-in copy loops.)
    #[inline]
    pub(crate) fn keyed_has_own(&self, ob: &JsObject, s: &crate::value::JsStr) -> Option<bool> {
        self.keyed_has_own_guard(ob.props.ic_guard(), s)
    }

    /// [`Vm::keyed_has_own`] for a receiver with guard word `guard`.
    #[inline]
    pub(crate) fn keyed_has_own_guard(&self, guard: u32, s: &crate::value::JsStr) -> Option<bool> {
        if guard == DICT_GUARD || self.keyed_mega.is_empty() {
            return None;
        }
        let i = keyed_index(guard, s);
        [i, i ^ 1].into_iter().find_map(|i| {
            let e = &self.keyed_mega[i];
            let h = e.ic.0[0].get();
            if !e.name.as_ref().is_some_and(|n| n.ptr_eq(s)) || head_shape(h) != guard {
                return None;
            }
            match head_kind(h) & !kind::X {
                kind::OWN_DATA | kind::OWN_ACCESSOR => Some(true),
                kind::PROTO_DATA | kind::PROTO_ACCESSOR | kind::MISSING | kind::ABSENT => {
                    Some(false)
                }
                _ => None,
            }
        })
    }

    /// Records in the keyed megamorphic table that `s` (a string that is
    /// not an array index) is not an own property of ordinary objects with
    /// shape `guard` (an [`kind::ABSENT`] entry). Adding the property
    /// changes the shape, so the entry stops matching; the prototype chain
    /// plays no part. Loads that find the entry miss and replace it.
    pub(crate) fn keyed_note_absent(&mut self, guard: u32, s: &crate::value::JsStr) {
        if guard == DICT_GUARD {
            return;
        }
        if self.keyed_mega.is_empty() {
            self.keyed_mega
                .resize_with(KEYED_MEGA_SIZE, MegaEntry::default);
        }
        let i = keyed_index(guard, s);
        if self.keyed_mega[i].name.is_some() {
            self.keyed_mega.swap(i, i ^ 1);
        }
        let tmp = InlineCache::default();
        tmp.0[0].set(head(guard, kind::ABSENT, 0, 0));
        let e = &mut self.keyed_mega[i];
        e.name = Some(s.clone());
        e.store = false;
        copy_ic(&e.ic, &tmp);
    }

    /// A data property `o[s]` (a string key that is not an array index,
    /// whose string the caller keeps alive across calls, e.g. one of
    /// `PropertyKey::from_static`) as the keyed megamorphic cache answers
    /// it, with no site: own or prototype data, or `undefined` when
    /// missing. On a miss the resolution is recorded for the next call and
    /// `None` returned; `None` too for accessors and receivers that are not
    /// plain. Runs no JavaScript.
    pub(crate) fn keyed_table_get(
        &mut self,
        o: ObjRef,
        s: &crate::value::JsStr,
    ) -> Option<RawValue> {
        let probe = {
            let (ob, guard) = self.recv_view(o);
            if recv_class(&ob.kind) != Recv::Plain || guard == DICT_GUARD {
                return None;
            }
            let i = keyed_index(guard, s);
            let found = [i, i ^ 1].into_iter().find_map(|i| {
                let e = self.keyed_mega.get(i)?;
                let h = e.ic.0[0].get();
                (e.name.as_ref().is_some_and(|n| n.ptr_eq(s)) && head_shape(h) == guard)
                    .then_some(e)
            });
            match found {
                Some(e) => {
                    let h = e.ic.0[0].get();
                    if !load_ok(h, &ob, false) {
                        return None;
                    }
                    match self.ic_load_hit(&e.ic, o, &ob, h) {
                        Some(LoadHit::Raw(v)) => Some(v),
                        _ => return None,
                    }
                }
                None => None,
            }
        };
        match probe {
            Some(v) => {
                if crate::icstats::verify() {
                    let key = PropertyKey::String(s.clone());
                    self.ic_verify_load(o, &key, &LoadHit::Raw(v));
                }
                Some(v)
            }
            None => {
                self.keyed_fill_table(o, s);
                None
            }
        }
    }

    /// Records how `o[s]` resolves (a string key that is not an array
    /// index) in keyed site `site` and the keyed megamorphic cache, if it
    /// is cacheable.
    pub(crate) fn keyed_fill(&mut self, site: &KeyedCache, o: ObjRef, s: &crate::value::JsStr) {
        if let Some(h) = self.keyed_fill_table(o, s)
            && keyed_own_kind(h)
        {
            site.insert(s, h);
        }
    }

    /// The keyed megamorphic cache part of [`Vm::keyed_fill`]: the head
    /// word recorded, if the resolution is cacheable.
    fn keyed_fill_table(&mut self, o: ObjRef, s: &crate::value::JsStr) -> Option<u64> {
        let tmp = InlineCache::default();
        let key = PropertyKey::String(s.clone());
        if self.ic_fill_load(&tmp, o, &key).is_err() {
            return None;
        }
        let h = tmp.0[0].get();
        if !matches!(
            head_kind(h) & !kind::X,
            kind::OWN_DATA
                | kind::OWN_ACCESSOR
                | kind::PROTO_DATA
                | kind::PROTO_ACCESSOR
                | kind::MISSING
        ) {
            return None;
        }
        if self.keyed_mega.is_empty() {
            self.keyed_mega
                .resize_with(KEYED_MEGA_SIZE, MegaEntry::default);
        }
        // Two-way: the new entry goes first, the one it displaces second.
        let i = keyed_index(head_shape(h), s);
        if self.keyed_mega[i].name.is_some() {
            self.keyed_mega.swap(i, i ^ 1);
        }
        let e = &mut self.keyed_mega[i];
        e.name = Some(s.clone());
        e.store = false;
        copy_ic(&e.ic, &tmp);
        Some(h)
    }

    /// Walks the prototype chain of `ob` for an inline cache: the levels
    /// up to and including the first one that has own property `key`
    /// (returned as its position and attributes), or the whole chain when
    /// none has. `on_level` sees each level's attributes of `key` first and
    /// returns false to give up. `Err` says why the chain cannot be
    /// guarded.
    fn ic_walk(
        &self,
        ob: &JsObject,
        key: &PropertyKey,
        stop_at_holder: bool,
        mut on_level: impl FnMut(Option<u8>) -> bool,
    ) -> Result<IcWalk, C> {
        let knobs = crate::icstats::knobs();
        let mut w = IcWalk {
            levels: [(0, 0); MAX_X_DEPTH],
            depth: 0,
            found: None,
            dict: false,
        };
        self.check_proto_shape(ob);
        let mut p = ob.proto;
        while let Some(cur) = p {
            if w.depth == MAX_X_DEPTH || (w.depth == MAX_DEPTH && !knobs.deep) {
                return Err(C::LoadWhyDepth);
            }
            let po = self.obj(cur);
            self.check_proto_shape(&po);
            if !plain_for_ic(&po.kind)
                || (matches!(po.kind, ObjectKind::Array { .. }) && is_length(key))
            {
                return Err(C::LoadWhyProtoKind);
            }
            if po.props.is_dict() && !knobs.dict {
                return Err(C::LoadWhyProtoDict);
            }
            let Some(guard) = po.props.ic_guard_assign(&self.shapes) else {
                return Err(C::LoadWhyProtoDict);
            };
            w.dict |= guard & DICT_GUARD != 0;
            w.levels[w.depth] = (cur.to_bits(), guard);
            w.depth += 1;
            let found = po.props.ic_find(&self.shapes, key);
            if found.is_none() && po.props.is_dict() && po.props.contains(&self.shapes, key) {
                // An entry beyond the positions a cache can hold.
                return Err(C::LoadWhyOther);
            }
            if !on_level(found.map(|f| f.1)) {
                return Err(C::LoadWhyOther);
            }
            if let Some(f) = found {
                if self.dynamic_function_key(&po.kind, key) {
                    return Err(C::LoadWhyDynamicKey);
                }
                if w.found.is_none() {
                    w.found = Some((w.depth, f.0, f.1));
                }
                if stop_at_holder {
                    break;
                }
            }
            p = po.proto;
        }
        Ok(w)
    }

    /// Writes the chain guard of a resolution into `ic` and returns the
    /// head for `k` (a plain kind): the plain form when it fits, else the
    /// extended one (see the module docs). `guard` is the receiver's guard
    /// word.
    fn ic_write_guards(
        &mut self,
        ic: &InlineCache,
        guard: u32,
        w: &IcWalk,
        k: u8,
        depth: usize,
        slot: u32,
    ) -> u64 {
        if guard & DICT_GUARD == 0 && !w.dict && depth <= MAX_DEPTH {
            let mut chain = [0u64; MAX_DEPTH];
            let mut shapes = [0u32; MAX_DEPTH];
            for i in 0..depth {
                (chain[i], shapes[i]) = w.levels[i];
            }
            self.ic_write_chain(ic, &chain, &shapes);
            return head(guard, k, depth, slot);
        }
        if depth > 0 {
            let id = self.ic_chains.intern(&w.levels[..depth]);
            ic.0[1].set(id);
        }
        head(guard, k | kind::X, depth, slot)
    }

    /// Records how a load of `key` on `recv` resolves, if it is cacheable
    /// (`Err`: why it is not, for the counters of `icstats`).
    pub(crate) fn ic_fill_load(
        &mut self,
        ic: &InlineCache,
        recv: ObjRef,
        key: &PropertyKey,
    ) -> Result<(), C> {
        let ob = self.obj(recv);
        if matches!(ob.kind, ObjectKind::Array { .. }) && is_length(key) {
            ic.0[0].set(head(0, kind::ARRAY_LENGTH, 0, 0));
            return Ok(());
        }
        let cls = recv_class(&ob.kind);
        if cls == Recv::No {
            return Err(match &ob.kind {
                ObjectKind::Host(_) => C::LoadWhyHostExotic,
                ObjectKind::Proxy(_) => C::LoadWhyProxy,
                _ => C::LoadWhyRecvKind,
            });
        }
        if uncacheable_key(key) {
            return Err(C::LoadWhyOther);
        }
        if ob.props.is_dict() && !crate::icstats::knobs().dict {
            return Err(C::LoadWhyRecvDict);
        }
        let Some(guard) = ob.props.ic_guard_assign(&self.shapes) else {
            return Err(C::LoadWhyRecvDict);
        };
        let x = if guard & DICT_GUARD != 0 { kind::X } else { 0 };
        if let Some((slot, a)) = ob.props.ic_find(&self.shapes, key) {
            if self.dynamic_function_key(&ob.kind, key) {
                return Err(C::LoadWhyDynamicKey);
            }
            let k = if a & attrs::ACCESSOR == 0 {
                kind::OWN_DATA
            } else {
                kind::OWN_ACCESSOR
            };
            ic.0[0].set(head(guard, k | x, 0, slot) | length_flag(key));
            return Ok(());
        }
        if x != 0 && ob.props.contains(&self.shapes, key) {
            // An entry beyond the positions a cache can hold.
            return Err(C::LoadWhyOther);
        }
        let w = self.ic_walk(&ob, key, true, |_| true)?;
        let (k, depth, slot) = match w.found {
            Some((depth, slot, a)) if a & attrs::ACCESSOR == 0 => (kind::PROTO_DATA, depth, slot),
            Some((depth, slot, _)) => (kind::PROTO_ACCESSOR, depth, slot),
            // A missing property of a host object with a named getter is
            // the getter's to answer.
            None if cls == Recv::Fallback => return Err(C::LoadWhyHostExotic),
            None => (kind::MISSING, w.depth, 0),
        };
        let h = self.ic_write_guards(ic, guard, &w, k, depth, slot);
        ic.0[0].set(h | length_flag(key));
        Ok(())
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

    /// A store through a site whose receiver guard (`o` has guard word
    /// `head_shape(h)` and passes `receiver_ok`) already passed.
    pub(crate) fn ic_store_hit(
        &mut self,
        ic: &InlineCache,
        o: ObjRef,
        h: u64,
        v: &Value,
    ) -> StoreHit {
        let done = |b: bool| if b { StoreHit::Done } else { StoreHit::Miss };
        match head_kind(h) {
            kind::OWN_DATA if o.is_compact() => {
                let r = self.shapes.prims.raw_heap(v);
                done(self.obj_set_slot_raw(o, head_slot(h), r))
            }
            kind::OWN_DATA | kind::X_OWN_DATA => {
                let r = self.shapes.prims.raw_heap(v);
                done(
                    self.obj_mut_storing(o, v)
                        .props
                        .ic_set_data(head_slot(h), r),
                )
            }
            kind::ADD | kind::X_ADD => done(self.ic_store_add(ic, o, h, v)),
            kind::SETTER | kind::X_SETTER => {
                let ob = self.obj(o);
                let depth = head_depth(h);
                let holder = if depth == 0 {
                    Some(ob)
                } else if head_kind(h) == kind::SETTER {
                    self.ic_chain(ic, depth).and_then(|p| self.try_obj(p))
                } else {
                    self.ic_chain_x(ic, depth)
                };
                match holder.and_then(|p| p.props.ic_slot_pair(head_slot(h))) {
                    Some(p) => match p.setter() {
                        Some(s) => StoreHit::Setter(s),
                        None => StoreHit::Miss,
                    },
                    None => StoreHit::Miss,
                }
            }
            _ => StoreHit::Miss,
        }
    }

    /// The `ADD` / `X_ADD` store of a site (receiver guard passed).
    /// Returns whether the store was done.
    pub(crate) fn ic_store_add(&mut self, ic: &InlineCache, o: ObjRef, h: u64, v: &Value) -> bool {
        let k = head_kind(h);
        if k != kind::ADD && k != kind::X_ADD {
            return false;
        }
        // Compact objects are extensible.
        if self.c_unforwarded(o).is_none() && !self.obj(o).extensible {
            return false;
        }
        // The receiver's shape implies its prototype; the last level's
        // shape that the chain ends there.
        let depth = head_depth(h);
        if depth > 0
            && if k == kind::ADD {
                self.ic_chain(ic, depth).is_none()
            } else {
                self.ic_chain_x(ic, depth).is_none()
            }
        {
            return false;
        }
        let new_shape = ic.0[7].get() as u32;
        if let Some((w, hd)) = self.c_unforwarded(o) {
            let r = self.shapes.prims.raw_heap(v);
            return self.c_add(w, hd, head_shape(h), new_shape, r);
        }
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
        if let Some((w, hd)) = self.c_unforwarded(o) {
            let new_shape = ic.0[7].get() as u32;
            let r = self.shapes.prims.raw_heap(v);
            return self.c_add(w, hd, head_shape(h), new_shape, r);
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

    /// Records how a store of `key` on `recv` resolved, if it is cacheable
    /// (`Err`: why it is not, for the counters of `icstats`). `before` is
    /// the receiver's shape before the store.
    pub(crate) fn ic_fill_store(
        &mut self,
        ic: &InlineCache,
        recv: ObjRef,
        key: &PropertyKey,
        before: Option<u32>,
    ) -> Result<(), C> {
        let knobs = crate::icstats::knobs();
        let ob = self.obj(recv);
        let cls = recv_class(&ob.kind);
        if cls == Recv::No {
            return Err(match &ob.kind {
                ObjectKind::Host(_) => C::StoreWhyHostExotic,
                _ => C::StoreWhyRecvKind,
            });
        }
        if (matches!(ob.kind, ObjectKind::Array { .. }) && is_length(key)) || uncacheable_key(key) {
            return Err(C::StoreWhyOther);
        }
        if ob.props.is_dict() && !knobs.dict {
            return Err(C::StoreWhyRecvDict);
        }
        let Some(guard) = ob.props.ic_guard_assign(&self.shapes) else {
            return Err(C::StoreWhyRecvDict);
        };
        let dict = guard & DICT_GUARD != 0;
        let x = if dict { kind::X } else { 0 };
        let Some((slot, a)) = ob.props.ic_find(&self.shapes, key) else {
            if dict && ob.props.contains(&self.shapes, key) {
                return Err(C::StoreWhyOther);
            }
            // Nothing was added to the receiver: the store reached a
            // setter of the prototype chain (or failed silently).
            if !knobs.setter {
                return Err(C::StoreWhyAccessor);
            }
            let w = self.ic_walk(&ob, key, true, |_| true).map_err(store_why)?;
            let Some((depth, slot, a)) = w.found else {
                return Err(C::StoreWhyOther);
            };
            if a & attrs::ACCESSOR == 0 {
                return Err(C::StoreWhyReadOnly);
            }
            let holder = self.obj(ObjRef::from_bits(w.levels[depth - 1].0));
            if !matches!(holder.props.ic_slot_pair(slot), Some(p) if p.setter().is_some()) {
                return Err(C::StoreWhyReadOnly);
            }
            let h = self.ic_write_guards(ic, guard, &w, kind::SETTER, depth, slot);
            ic.0[0].set(h);
            return Ok(());
        };
        if a & attrs::ACCESSOR != 0 {
            if !knobs.setter {
                return Err(C::StoreWhyAccessor);
            }
            if !matches!(ob.props.ic_slot_pair(slot), Some(p) if p.setter().is_some()) {
                return Err(C::StoreWhyReadOnly);
            }
            ic.0[0].set(head(guard, kind::SETTER | x, 0, slot));
            return Ok(());
        }
        if a & attrs::WRITABLE == 0 {
            return Err(C::StoreWhyReadOnly);
        }
        if cls == Recv::Override {
            // The class may refuse the definition (see `store_ok`).
            return Err(C::StoreWhyHostExotic);
        }
        if dict {
            // An own writable data property: whatever the store did, the
            // next one with this layout writes the entry.
            ic.0[0].set(head(guard, kind::X_OWN_DATA, 0, slot));
            return Ok(());
        }
        let shape = guard;
        let Some(before) = before else {
            return Err(C::StoreWhyRecvDict);
        };
        if before == shape {
            ic.0[0].set(head(shape, kind::OWN_DATA, 0, slot) | length_flag(key));
            return Ok(());
        }
        // A property was added: cache the transition if it is the plain
        // `[[Set]]` creation path (the key is missing from the chain or a
        // writable data property of it).
        if cls != Recv::Plain {
            // A named getter may answer for the key next time.
            return Err(C::StoreWhyHostExotic);
        }
        if a != attrs::WEC
            || !ob.extensible
            || self.shapes.lookup_transition(before, key, attrs::WEC) != Some(shape)
        {
            return Err(C::StoreWhyOther);
        }
        // A writable data property of the chain does not change what
        // `[[Set]]` does (it still creates an own data property on the
        // receiver), and the prototype's guard keeps it a writable data
        // property: classes whose prototypes hold defaults (`x: 0` in the
        // prototype, `this.x = x` in the constructor) cache the transition
        // too.
        let w = self
            .ic_walk(&ob, key, false, |pa| {
                pa.is_none_or(|pa| pa & (attrs::ACCESSOR | attrs::WRITABLE) == attrs::WRITABLE)
            })
            .map_err(store_why)?;
        let h = self.ic_write_guards(ic, before, &w, kind::ADD, w.depth, slot);
        ic.0[7].set(u64::from(shape));
        ic.0[0].set(h | length_flag(key));
        Ok(())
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
