//! Hidden classes ("shapes") with transition trees, and object property
//! storage.
//!
//! An object's named properties live either in a *shaped* layout — the
//! shape maps keys to slot indices and attributes and is shared by all
//! objects that added the same keys in the same order — or, after deletes,
//! attribute changes or many properties, in a per-object *dictionary*.
//! Inline caches remember `(shape, slot)` pairs (see `interp.rs`).

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use crate::value::{ObjRef, PropertyKey, Value};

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

/// A property value: data or accessor pair.
#[derive(Clone, Debug)]
pub enum Slot {
    /// `[[Value]]`.
    Data(Value),
    /// `[[Get]]` / `[[Set]]`.
    Accessor(Option<ObjRef>, Option<ObjRef>),
}

/// Identifies a shape.
pub type ShapeId = u32;

/// Maximum named properties in shaped mode.
const MAX_SHAPED: usize = 64;

#[derive(Debug)]
struct Shape {
    props: Rc<Vec<(PropertyKey, u8)>>,
    index: Rc<HashMap<PropertyKey, u32>>,
    transitions: HashMap<(PropertyKey, u8), ShapeId>,
}

/// The shape table (owned by the VM; shapes are never freed).
#[derive(Debug)]
pub struct Shapes {
    shapes: Vec<Shape>,
}

impl Default for Shapes {
    fn default() -> Self {
        Shapes {
            shapes: vec![Shape {
                props: Rc::new(Vec::new()),
                index: Rc::new(HashMap::new()),
                transitions: HashMap::new(),
            }],
        }
    }
}

impl Shapes {
    fn transition(&mut self, from: ShapeId, key: &PropertyKey, a: u8) -> ShapeId {
        if let Some(&s) = self.shapes[from as usize]
            .transitions
            .get(&(key.clone(), a))
        {
            return s;
        }
        let base = &self.shapes[from as usize];
        let mut props = (*base.props).clone();
        let mut index = (*base.index).clone();
        index.insert(key.clone(), props.len() as u32);
        props.push((key.clone(), a));
        let id = self.shapes.len() as ShapeId;
        self.shapes.push(Shape {
            props: Rc::new(props),
            index: Rc::new(index),
            transitions: HashMap::new(),
        });
        self.shapes[from as usize]
            .transitions
            .insert((key.clone(), a), id);
        id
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
    entries: Vec<Option<(PropertyKey, u8, Slot)>>,
    index: HashMap<PropertyKey, usize>,
}

impl Dict {
    fn compact(&mut self) {
        if self.entries.len() > 16 && self.index.len() * 2 < self.entries.len() {
            self.entries.retain(Option::is_some);
            self.index.clear();
            for (i, e) in self.entries.iter().enumerate() {
                if let Some((k, _, _)) = e {
                    self.index.insert(k.clone(), i);
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
enum Named {
    Shaped { shape: ShapeId, slots: Vec<Slot> },
    Dict(Box<Dict>),
}

/// Integer-indexed storage.
#[derive(Debug, Clone)]
pub enum Elements {
    /// Plain data properties with default attributes; holes are `Value::Empty`.
    Dense(Vec<Value>),
    /// Arbitrary attributes.
    Sparse(BTreeMap<u32, (u8, Slot)>),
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

/// Maximum gap allowed when growing dense elements.
const MAX_DENSE_GAP: usize = 1024;

impl PropertyMap {
    /// Looks up an own property.
    pub fn get(&self, shapes: &Shapes, key: &PropertyKey) -> Option<(u8, Slot)> {
        if let PropertyKey::Index(i) = key {
            return match &self.elements {
                Elements::Dense(v) => match v.get(*i as usize) {
                    Some(Value::Empty) | None => None,
                    Some(val) => Some((attrs::WEC, Slot::Data(val.clone()))),
                },
                Elements::Sparse(m) => m.get(i).cloned(),
            };
        }
        match &self.named {
            Named::Shaped { shape, slots } => {
                let s = &shapes.shapes[*shape as usize];
                let i = *s.index.get(key)? as usize;
                Some((s.props[i].1, slots[i].clone()))
            }
            Named::Dict(d) => {
                let i = *d.index.get(key)?;
                d.entries[i].as_ref().map(|(_, a, s)| (*a, s.clone()))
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
                Elements::Dense(v) => !matches!(v.get(*i as usize), Some(Value::Empty) | None),
                Elements::Sparse(m) => m.contains_key(i),
            };
        }
        match &self.named {
            Named::Shaped { shape, .. } => shapes.shapes[*shape as usize].index.contains_key(key),
            Named::Dict(d) => d.index.contains_key(key),
        }
    }

    fn make_sparse_inner(&mut self) {
        if let Elements::Dense(v) = &mut self.elements {
            let mut m = BTreeMap::new();
            for (i, val) in std::mem::take(v).into_iter().enumerate() {
                if !matches!(val, Value::Empty) {
                    m.insert(i as u32, (attrs::WEC, Slot::Data(val)));
                }
            }
            self.elements = Elements::Sparse(m);
        }
    }

    fn make_dict(&mut self, shapes: &Shapes) {
        if let Named::Shaped { shape, slots } = &mut self.named {
            let s = &shapes.shapes[*shape as usize];
            let mut d = Dict::default();
            for (i, (k, a)) in s.props.iter().enumerate() {
                d.index.insert(k.clone(), i);
                d.entries.push(Some((k.clone(), *a, slots[i].clone())));
            }
            self.named = Named::Dict(Box::new(d));
        }
    }

    /// Inserts or replaces an own property.
    pub fn set(&mut self, shapes: &mut Shapes, key: PropertyKey, a: u8, slot: Slot) {
        if let PropertyKey::Index(i) = key {
            let dense_ok = a == attrs::WEC && matches!(slot, Slot::Data(_));
            if let Elements::Dense(v) = &mut self.elements {
                let i = i as usize;
                if dense_ok && i <= v.len() + MAX_DENSE_GAP {
                    let Slot::Data(val) = slot else {
                        unreachable!()
                    };
                    if i >= v.len() {
                        v.resize(i + 1, Value::Empty);
                    }
                    v[i] = val;
                    return;
                }
                self.make_sparse_inner();
            }
            if let Elements::Sparse(m) = &mut self.elements {
                m.insert(i, (a, slot));
            }
            return;
        }
        match &mut self.named {
            Named::Shaped { shape, slots } => {
                let s = &shapes.shapes[*shape as usize];
                if let Some(&i) = s.index.get(&key) {
                    if s.props[i as usize].1 == a {
                        slots[i as usize] = slot;
                        return;
                    }
                } else if s.props.len() < MAX_SHAPED {
                    let ns = shapes.transition(*shape, &key, a);
                    *shape = ns;
                    slots.push(slot);
                    return;
                }
                self.make_dict(shapes);
                self.set(shapes, key, a, slot);
            }
            Named::Dict(d) => match d.index.get(&key) {
                Some(&i) => d.entries[i] = Some((key, a, slot)),
                None => {
                    d.index.insert(key.clone(), d.entries.len());
                    d.entries.push(Some((key, a, slot)));
                }
            },
        }
    }

    /// Replaces the value of an existing own data property (attributes
    /// unchanged). Returns false if the property does not exist.
    pub fn set_value(&mut self, shapes: &Shapes, key: &PropertyKey, value: Value) -> bool {
        if let PropertyKey::Index(i) = key {
            return match &mut self.elements {
                Elements::Dense(v) => match v.get_mut(*i as usize) {
                    Some(slot) if !matches!(slot, Value::Empty) => {
                        *slot = value;
                        true
                    }
                    _ => false,
                },
                Elements::Sparse(m) => match m.get_mut(i) {
                    Some((_, s)) => {
                        *s = Slot::Data(value);
                        true
                    }
                    None => false,
                },
            };
        }
        match &mut self.named {
            Named::Shaped { shape, slots } => match shapes.shapes[*shape as usize].index.get(key) {
                Some(&i) => {
                    slots[i as usize] = Slot::Data(value);
                    true
                }
                None => false,
            },
            Named::Dict(d) => match d.index.get(key) {
                Some(&i) => {
                    if let Some((_, _, s)) = &mut d.entries[i] {
                        *s = Slot::Data(value);
                    }
                    true
                }
                None => false,
            },
        }
    }

    /// Removes an own property.
    pub fn remove(&mut self, shapes: &Shapes, key: &PropertyKey) {
        if let PropertyKey::Index(i) = key {
            match &mut self.elements {
                Elements::Dense(v) => {
                    let i = *i as usize;
                    if i + 1 == v.len() {
                        v.pop();
                        while matches!(v.last(), Some(Value::Empty)) {
                            v.pop();
                        }
                    } else if i < v.len() {
                        v[i] = Value::Empty;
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
                for (k, _) in shapes.shapes[*shape as usize].props.iter() {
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
                .filter(|(_, x)| !matches!(x, Value::Empty))
                .map(|(i, _)| PropertyKey::Index(i as u32))
                .collect(),
            Elements::Sparse(m) => m.keys().map(|&i| PropertyKey::Index(i)).collect(),
        }
    }

    /// Visits every value (for tracing).
    pub fn for_each_value(&self, mut f: impl FnMut(&Value)) {
        let mut slot = |s: &Slot| match s {
            Slot::Data(v) => f(v),
            Slot::Accessor(g, s) => {
                if let Some(g) = g {
                    f(&Value::Object(*g));
                }
                if let Some(s) = s {
                    f(&Value::Object(*s));
                }
            }
        };
        match &self.named {
            Named::Shaped { slots, .. } => slots.iter().for_each(&mut slot),
            Named::Dict(d) => d.entries.iter().flatten().for_each(|(_, _, s)| slot(s)),
        }
        match &self.elements {
            Elements::Dense(v) => {
                for x in v {
                    if let Value::Object(_) = x {
                        slot(&Slot::Data(x.clone()));
                    }
                }
            }
            Elements::Sparse(m) => m.values().for_each(|(_, s)| slot(s)),
        }
    }

    /// The shape id when in shaped mode (for inline caches).
    pub fn shape(&self) -> Option<ShapeId> {
        match &self.named {
            Named::Shaped { shape, .. } => Some(*shape),
            Named::Dict(_) => None,
        }
    }

    /// Slot index of `key` in shaped mode with its attributes.
    pub fn shaped_slot(&self, shapes: &Shapes, key: &PropertyKey) -> Option<(u32, u8)> {
        match &self.named {
            Named::Shaped { shape, .. } => {
                let s = &shapes.shapes[*shape as usize];
                let i = *s.index.get(key)?;
                Some((i, s.props[i as usize].1))
            }
            Named::Dict(_) => None,
        }
    }

    /// Reads slot `i` in shaped mode.
    pub fn slot_value(&self, i: u32) -> Option<&Value> {
        match &self.named {
            Named::Shaped { slots, .. } => match slots.get(i as usize) {
                Some(Slot::Data(v)) => Some(v),
                _ => None,
            },
            Named::Dict(_) => None,
        }
    }

    /// Writes slot `i` in shaped mode.
    pub fn set_slot_value(&mut self, i: u32, v: Value) -> bool {
        match &mut self.named {
            Named::Shaped { slots, .. } => match slots.get_mut(i as usize) {
                Some(s @ Slot::Data(_)) => {
                    *s = Slot::Data(v);
                    true
                }
                _ => false,
            },
            Named::Dict(_) => false,
        }
    }

    /// Dense element vector, if dense.
    pub fn dense(&self) -> Option<&Vec<Value>> {
        match &self.elements {
            Elements::Dense(v) => Some(v),
            Elements::Sparse(_) => None,
        }
    }

    /// Mutable dense element vector, if dense.
    pub fn dense_mut(&mut self) -> Option<&mut Vec<Value>> {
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
