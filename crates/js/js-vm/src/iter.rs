//! Iterator abstract operations ([§7.4](https://tc39.es/ecma262/#sec-operations-on-iterator-objects))
//! and for-in enumeration ([§14.7.5.10](https://tc39.es/ecma262/#sec-for-in-iterator-objects)).

use std::collections::VecDeque;
use std::rc::Rc;

use crate::object::{ForInData, JsObject, MapKey, ObjectKind, tags};

/// Bits of a fast for-in position (see `Vm::for_in_fast_start`) that hold
/// the index of the next key; the shape id is above them.
pub(crate) const FOR_IN_POS: u32 = 24;
use crate::shape::{ShapeId, attrs};
use crate::value::{ObjRef, PropertyKey, Value};
use crate::vm::{Halt, JsResult, Throw, Vm};

impl Vm {
    /// GetIterator(obj, sync): returns (iterator, next method).
    pub fn get_iterator(&mut self, v: &Value) -> JsResult<(Value, Value)> {
        let key = PropertyKey::Symbol(self.symbols.iterator.clone());
        if let Value::Object(o) = v
            && let Some(r) = self.array_values_iterator(*o, &key)
        {
            return Ok(r);
        }
        let m = self.get_method(v, &key)?;
        if m.is_undefined() {
            return Err(self.type_error(&format!("{} is not iterable", self.describe_value(v))));
        }
        self.get_iterator_from_method(v, &m)
    }

    /// GetIterator of a plain Array of this realm whose iteration is the
    /// built-in one (no own `@@iterator`, `Array.prototype[@@iterator]` the
    /// built-in `values` as a data property, `%ArrayIteratorPrototype%.next`
    /// the built-in `next`): the array iterator `values` would make, without
    /// the lookups and the call, which nothing can observe then (spread,
    /// `for-of`, destructuring; Air spends 15% in GetIterator).
    fn array_values_iterator(&mut self, o: ObjRef, key: &PropertyKey) -> Option<(Value, Value)> {
        let ins = self.intrinsics();
        let (ap, values, aip, next) = (
            ins.array_prototype,
            ins.array_proto_values,
            ins.array_iterator_prototype,
            ins.array_iterator_next,
        );
        let obj = self.obj(o);
        if !matches!(obj.kind, ObjectKind::Array { .. })
            || obj.proto != Some(ap)
            || obj.props.get(&self.shapes, key).is_some()
        {
            return None;
        }
        if !matches!(self.obj(ap).props.get_data(&self.shapes, key), Some(Value::Object(f)) if f == values)
        {
            return None;
        }
        let next_key = &self.keys.next;
        if !matches!(self.obj(aip).props.get_data(&self.shapes, next_key), Some(Value::Object(f)) if f == next)
        {
            return None;
        }
        let slots = self.slot_values([Value::Object(o), Value::Number(0.0), Value::Number(1.0)]);
        let it = self.alloc(JsObject::new(
            Some(aip),
            ObjectKind::Slots(tags::ARRAY_ITERATOR, slots),
        ));
        Some((Value::Object(it), Value::Object(next)))
    }

    /// GetIteratorFromMethod.
    pub fn get_iterator_from_method(&mut self, v: &Value, m: &Value) -> JsResult<(Value, Value)> {
        let it = self.call(m, v.clone(), &[])?;
        if !it.is_object() {
            return Err(self.type_error("Result of the Symbol.iterator method is not an object"));
        }
        let k = self.keys.next.clone();
        let next = self.get_v(&it, &k)?;
        Ok((it, next))
    }

    /// GetIterator(obj, async).
    pub fn get_async_iterator(&mut self, v: &Value) -> JsResult<(Value, Value)> {
        let key = PropertyKey::Symbol(self.symbols.async_iterator.clone());
        let m = self.get_method(v, &key)?;
        if m.is_undefined() {
            let skey = PropertyKey::Symbol(self.symbols.iterator.clone());
            let sm = self.get_method(v, &skey)?;
            if sm.is_undefined() {
                return Err(
                    self.type_error(&format!("{} is not async iterable", self.describe_value(v)))
                );
            }
            let (it, next) = self.get_iterator_from_method(v, &sm)?;
            return Ok(self.create_async_from_sync_iterator(it, next));
        }
        let it = self.call(&m, v.clone(), &[])?;
        if !it.is_object() {
            return Err(
                self.type_error("Result of the Symbol.asyncIterator method is not an object")
            );
        }
        let next = self.get_v(&it, &PropertyKey::from_static("next"))?;
        Ok((it, next))
    }

    /// CreateAsyncFromSyncIterator.
    pub fn create_async_from_sync_iterator(&mut self, it: Value, next: Value) -> (Value, Value) {
        let proto = self.intrinsics().async_from_sync_iterator_prototype;
        let slots = self.slot_values([it, next]);
        let o = self.alloc(JsObject::new(
            Some(proto),
            ObjectKind::Slots(tags::ASYNC_FROM_SYNC, slots),
        ));
        let next = self
            .obj(proto)
            .props
            .get_data(&self.shapes, &PropertyKey::from_static("next"))
            .unwrap_or_default();
        (Value::Object(o), next)
    }

    /// A short description of a value for error messages.
    pub fn describe_value(&self, v: &Value) -> String {
        match v {
            Value::String(s) => format!("\"{s}\""),
            Value::Object(o) => {
                if self.obj(*o).is_callable() {
                    "function".into()
                } else {
                    "object".into()
                }
            }
            Value::Symbol(s) => s.descriptive_string().to_rust_string(),
            Value::Number(n) => crate::conv::number_to_jsstr(*n).to_rust_string(),
            Value::BigInt(b) => format!("{}n", b.to_string_radix(10)),
            other => other.type_name().to_owned(),
        }
    }

    /// IteratorStep + IteratorValue: `None` when done.
    pub fn iterator_step_value(&mut self, it: &Value, next: &Value) -> JsResult<Option<Value>> {
        // Built-in array iterators over dense arrays (spread, `Array.from`,
        // destructuring in native code): the step without the result
        // object, which nothing could observe (as `IterStep` does).
        if let (Value::Object(ito), Value::Object(nf)) = (it, next)
            && *nf == self.intrinsics().array_iterator_next
            && let Some(step) = self.array_iter_step(*ito)
        {
            return Ok(step);
        }
        let r = self.call(next, it.clone(), &[])?;
        let Value::Object(ro) = r else {
            return Err(self.type_error("Iterator result is not an object"));
        };
        let k = self.keys.done.clone();
        let done = self.get(ro, &k, &r)?;
        if self.truthy(&done) {
            return Ok(None);
        }
        let k = self.keys.value.clone();
        Ok(Some(self.get(ro, &k, &r)?))
    }

    /// IteratorClose with a normal completion.
    pub fn iterator_close(&mut self, it: &Value) -> JsResult<()> {
        let m = self.get_method(it, &PropertyKey::from_static("return"))?;
        if m.is_undefined() {
            return Ok(());
        }
        let r = self.call(&m, it.clone(), &[])?;
        if !r.is_object() {
            return Err(self.type_error("Iterator return() result is not an object"));
        }
        Ok(())
    }

    /// IteratorClose with a throw completion: errors from `return` are
    /// ignored (halts still propagate).
    pub fn iterator_close_quiet(&mut self, it: &Value) -> Result<(), Halt> {
        let r = (|| -> JsResult<()> {
            let m = self.get_method(it, &PropertyKey::from_static("return"))?;
            if !m.is_undefined() {
                self.call(&m, it.clone(), &[])?;
            }
            Ok(())
        })();
        match r {
            Err(Throw::Halt(h)) => Err(h),
            _ => Ok(()),
        }
    }

    /// CreateIterResultObject.
    pub fn create_iter_result(&mut self, value: Value, done: bool) -> Value {
        let shape = match self.iter_result_shape {
            Some(s) => s,
            None => {
                let k = self.keys.clone();
                let s = self.shapes.transition_to(0, &k.value, attrs::WEC);
                let s = self.shapes.transition_to(s, &k.done, attrs::WEC);
                self.iter_result_shape = Some(s);
                s
            }
        };
        let p = self.intrinsics().object_prototype;
        let mut obj = crate::object::JsObject::new(Some(p), crate::object::ObjectKind::Ordinary);
        let value = self.shapes.prims.raw_heap(&value);
        let slots = [value, crate::value::RawValue::Bool(done)];
        obj.props = crate::shape::PropertyMap::from_shape(&mut self.shapes, shape, &slots);
        Value::Object(self.alloc(obj))
    }

    /// Collects all values of an iterable.
    pub fn iterate_to_list(&mut self, v: &Value) -> JsResult<Vec<Value>> {
        let (it, next) = self.get_iterator(v)?;
        self.root(&it);
        let mut out = Vec::new();
        while let Some(x) = self.iterator_step_value(&it, &next)? {
            self.root(&x);
            out.push(x);
            self.tick(1)?;
        }
        Ok(out)
    }

    // --------------------------------------------------------------- for-in

    /// Whether the chain starting at `p` consists of ordinary objects
    /// without enumerable properties (so for-in over an object with this
    /// prototype only visits the object's own keys).
    fn no_enumerable_in_chain(&self, mut p: Option<ObjRef>) -> bool {
        let mut depth = 0;
        while let Some(o) = p {
            depth += 1;
            if let Some(s) = self.compact_shape(o) {
                // A compact prototype: its shape's keys.
                if depth > 64 || !self.shapes.enum_cache(s).0.is_empty() {
                    return false;
                }
                p = self.proto_raw(o);
                continue;
            }
            let ob = self.obj(o);
            if depth > 64
                || !matches!(
                    ob.kind,
                    ObjectKind::Ordinary | ObjectKind::Function(_) | ObjectKind::Native(_)
                )
            {
                return false;
            }
            // Shaped prototypes answer from their shape's enum cache (an
            // enumerable symbol is never visited, so it does not count).
            let enumerable = match ob.props.shape() {
                Some(s) if ob.props.dense().is_some_and(Vec::is_empty) => {
                    !self.shapes.enum_cache(s).0.is_empty()
                }
                _ => ob.props.has_enumerable(&self.shapes),
            };
            if enumerable {
                return false;
            }
            p = ob.proto;
        }
        true
    }

    /// For-in over `v` without an iterator object (see
    /// [`Vm::for_in_fast_next`]): when `v` is an ordinary object in shaped
    /// mode without elements and nothing in its prototype chain is
    /// enumerable, its keys are its shape's enum cache. Returns the
    /// starting position (a Number that encodes the shape and the index of
    /// the next key, see [`FOR_IN_POS`]); the loop keeps the object and the
    /// position in two registers.
    pub(crate) fn for_in_fast_start(&self, v: &Value) -> Option<f64> {
        let Value::Object(o) = v else {
            return None;
        };
        let ob = self.obj(*o);
        if !matches!(ob.kind, ObjectKind::Ordinary) || !ob.props.dense().is_some_and(Vec::is_empty)
        {
            return None;
        }
        let shape = ob.props.shape()?;
        if u64::from(shape) >= 1 << (52 - FOR_IN_POS)
            || self.shapes.enum_cache(shape).0.len() as u64 >= 1 << FOR_IN_POS
            || !self.no_enumerable_in_chain(ob.proto)
        {
            return None;
        }
        Some((u64::from(shape) << FOR_IN_POS) as f64)
    }

    /// The next key of a for-in loop started by [`Vm::for_in_fast_start`]
    /// over `o` at position `pos`, and the position after it. The keys are
    /// those of the shape the loop started with: while `o` keeps that
    /// shape each one is still an enumerable own property; otherwise each
    /// is checked (deleted or hidden keys are skipped, added ones are not
    /// visited, as for-in allows).
    pub(crate) fn for_in_fast_next(
        &mut self,
        o: ObjRef,
        pos: f64,
    ) -> JsResult<(Option<Value>, f64)> {
        let bits = pos as u64;
        let shape = (bits >> FOR_IN_POS) as crate::shape::ShapeId;
        let mut i = (bits & ((1 << FOR_IN_POS) - 1)) as usize;
        loop {
            let keys = &self.shapes.enum_cache(shape).0;
            let Some(k) = keys.get(i).cloned() else {
                return Ok((None, pos));
            };
            i += 1;
            let next = ((u64::from(shape) << FOR_IN_POS) | i as u64) as f64;
            if self.obj(o).props.shape() == Some(shape) {
                return Ok((Some(k), next));
            }
            let pk = self.to_property_key(&k)?;
            let visible = match self.ordinary_own_enumerable(o, &pk) {
                Some(e) => e,
                None => self
                    .get_own_property(o, &pk)?
                    .is_some_and(|d| d.enumerable == Some(true)),
            };
            if visible {
                return Ok((Some(k), next));
            }
        }
    }

    pub(crate) fn for_in_iterator(&mut self, v: &Value) -> JsResult<Value> {
        let object = if v.is_nullish() {
            None
        } else {
            Some(self.to_object(v)?)
        };
        let proto = self.intrinsics().for_in_iterator_prototype;
        let state = self.shapes.bufs.for_in(object);
        let o = self.alloc(JsObject::new(Some(proto), ObjectKind::ForIn(state)));
        Ok(Value::Object(o))
    }

    fn for_in_state(&mut self, it: ObjRef) -> Option<&mut ForInData> {
        match &mut self.obj_mut(it).kind {
            ObjectKind::ForIn(f) => Some(f),
            _ => None,
        }
    }

    /// The keys for-in visits of `o` when nothing in its prototype chain
    /// is enumerable and `o` is an ordinary object in shaped mode: its
    /// index keys and its shape's enum cache.
    fn for_in_fast_keys(&self, o: ObjRef) -> Option<(VecDeque<Value>, Rc<[Value]>, ShapeId)> {
        if let Some(shape) = self.compact_shape(o) {
            // A compact object: no elements, its shape's keys.
            return Some((VecDeque::new(), self.shapes.enum_keys(shape), shape));
        }
        let ob = self.obj(o);
        if !matches!(ob.kind, ObjectKind::Ordinary) {
            return None;
        }
        let shape = ob.props.shape()?;
        let index: VecDeque<Value> = match ob.props.dense() {
            Some(v) if v.is_empty() => VecDeque::new(),
            _ => ob
                .props
                .index_keys()
                .into_iter()
                .map(|k| k.to_value())
                .collect(),
        };
        Some((index, self.shapes.enum_keys(shape), shape))
    }

    pub(crate) fn for_in_next(&mut self, it: &Value) -> JsResult<Option<Value>> {
        let Value::Object(it) = it else {
            return Ok(None);
        };
        let it = *it;
        loop {
            let Some(state) = self.for_in_state(it) else {
                return Ok(None);
            };
            let Some(o) = state.object else {
                return Ok(None);
            };
            if !state.fetched {
                // (Keys visited on an earlier object could be shadowed.)
                let last =
                    state.visited.is_empty() && self.no_enumerable_in_chain(self.proto_raw(o));
                let fast = if last { self.for_in_fast_keys(o) } else { None };
                if let Some((index, named, shape)) = fast {
                    let state = self.for_in_state(it).expect("for-in state");
                    state.fetched = true;
                    state.last = true;
                    state.keys = index;
                    state.named = Some(named);
                    state.pos = 0;
                    state.shape = shape;
                } else {
                    let keys = self.own_property_keys(o)?;
                    let state = self.for_in_state(it).expect("for-in state");
                    state.fetched = true;
                    state.last = last;
                    state.named = None;
                    state.keys = keys
                        .into_iter()
                        .filter(|k| !k.is_symbol())
                        .map(|k| k.to_value())
                        .collect();
                }
            }
            loop {
                let Some(state) = self.for_in_state(it) else {
                    return Ok(None);
                };
                let k = match state.keys.pop_front() {
                    Some(k) => k,
                    None => {
                        // The enum cache's keys, after the index keys.
                        let Some(named) = &state.named else {
                            break;
                        };
                        let Some(k) = named.get(state.pos).cloned() else {
                            break;
                        };
                        state.pos += 1;
                        let shape = state.shape;
                        if self.shape_of(o) == Some(shape) {
                            // Same shape: the key still exists and is
                            // enumerable.
                            return Ok(Some(k));
                        }
                        k
                    }
                };
                let Some(state) = self.for_in_state(it) else {
                    return Ok(None);
                };
                if state.last {
                    // No prototype can contribute or shadow keys: only check
                    // that the property still exists and is enumerable.
                    let pk = self.to_property_key(&k)?;
                    if let Some(e) = self.ordinary_own_enumerable(o, &pk) {
                        if e {
                            return Ok(Some(k));
                        }
                    } else if let Some(d) = self.get_own_property(o, &pk)?
                        && d.enumerable == Some(true)
                    {
                        return Ok(Some(k));
                    }
                    continue;
                }
                let mk = MapKey::from_value(&k);
                if state.visited.contains(&mk) {
                    continue;
                }
                let pk = self.to_property_key(&k)?;
                if let Some(d) = self.get_own_property(o, &pk)? {
                    let state = self.for_in_state(it).expect("for-in state");
                    state.visited.insert(mk);
                    if d.enumerable == Some(true) {
                        return Ok(Some(k));
                    }
                }
            }
            if self.for_in_state(it).is_some_and(|s| s.last) {
                if let Some(state) = self.for_in_state(it) {
                    state.object = None;
                    state.named = None;
                }
                return Ok(None);
            }
            let proto = self.get_prototype_of(o)?;
            let state = self.for_in_state(it).expect("for-in state");
            state.object = proto;
            state.fetched = false;
            if proto.is_none() {
                return Ok(None);
            }
        }
    }
}
