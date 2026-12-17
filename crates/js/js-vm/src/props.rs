//! Object internal methods: ordinary ([§10.1](https://tc39.es/ecma262/#sec-ordinary-object-internal-methods-and-internal-slots))
//! and exotic (arrays, strings, arguments, typed arrays, module namespaces,
//! proxies — [§10.4](https://tc39.es/ecma262/#sec-built-in-exotic-object-internal-methods-and-slots),
//! [§10.5](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots)).

use crate::conv::same_value;
use crate::heap::EnvKind;
use crate::object::ObjectKind;
use crate::shape::{Slot, attrs};
use crate::value::{JsStr, ObjRef, PropertyKey, RawValue, Value};
use crate::vm::{JsResult, Vm};

/// A property descriptor ([§6.2.6](https://tc39.es/ecma262/#sec-property-descriptor-specification-type)).
#[derive(Clone, Debug, Default)]
pub struct PropertyDescriptor {
    /// `[[Value]]`.
    pub value: Option<Value>,
    /// `[[Writable]]`.
    pub writable: Option<bool>,
    /// `[[Get]]` (undefined or a function object).
    pub get: Option<Value>,
    /// `[[Set]]`.
    pub set: Option<Value>,
    /// `[[Enumerable]]`.
    pub enumerable: Option<bool>,
    /// `[[Configurable]]`.
    pub configurable: Option<bool>,
}

impl PropertyDescriptor {
    /// A complete data descriptor.
    pub fn data(value: Value, a: u8) -> Self {
        PropertyDescriptor {
            value: Some(value),
            writable: Some(a & attrs::WRITABLE != 0),
            get: None,
            set: None,
            enumerable: Some(a & attrs::ENUMERABLE != 0),
            configurable: Some(a & attrs::CONFIGURABLE != 0),
        }
    }

    /// IsAccessorDescriptor.
    pub fn is_accessor(&self) -> bool {
        self.get.is_some() || self.set.is_some()
    }

    /// IsDataDescriptor.
    pub fn is_data(&self) -> bool {
        self.value.is_some() || self.writable.is_some()
    }

    /// IsGenericDescriptor.
    pub fn is_generic(&self) -> bool {
        !self.is_accessor() && !self.is_data()
    }

    pub(crate) fn from_slot(a: u8, slot: Slot) -> Self {
        match slot {
            Slot::Data(v) => PropertyDescriptor::data(v, a),
            Slot::Accessor(g, s) => PropertyDescriptor {
                value: None,
                writable: None,
                get: Some(g.map_or(Value::Undefined, Value::Object)),
                set: Some(s.map_or(Value::Undefined, Value::Object)),
                enumerable: Some(a & attrs::ENUMERABLE != 0),
                configurable: Some(a & attrs::CONFIGURABLE != 0),
            },
        }
    }

    fn attr_bits(&self) -> u8 {
        let mut a = 0;
        if self.enumerable == Some(true) {
            a |= attrs::ENUMERABLE;
        }
        if self.configurable == Some(true) {
            a |= attrs::CONFIGURABLE;
        }
        if self.is_accessor() {
            a |= attrs::ACCESSOR;
        } else if self.writable == Some(true) {
            a |= attrs::WRITABLE;
        }
        a
    }

    fn to_slot(&self) -> Slot {
        if self.is_accessor() {
            let f = |v: &Option<Value>| match v {
                Some(Value::Object(o)) => Some(*o),
                _ => None,
            };
            Slot::Accessor(f(&self.get), f(&self.set))
        } else {
            Slot::Data(self.value.clone().unwrap_or(Value::Undefined))
        }
    }
}

fn opt_obj(v: &Option<Value>) -> Option<ObjRef> {
    match v {
        Some(Value::Object(o)) => Some(*o),
        _ => None,
    }
}

impl Vm {
    // ------------------------------------------------------------ basics

    /// IsCallable.
    pub fn is_callable(&self, v: &Value) -> bool {
        matches!(v, Value::Object(o) if self.obj(*o).is_callable())
    }

    /// IsConstructor.
    pub fn is_constructor(&self, v: &Value) -> bool {
        let Value::Object(o) = v else { return false };
        match &self.obj_for_kind(*o).kind {
            ObjectKind::Function(f) => f.code.is_constructor,
            ObjectKind::Native(n) => n.is_constructor,
            ObjectKind::Bound(b) => self.is_constructor(&Value::Object(b.target)),
            ObjectKind::Proxy(p) => p.constructor,
            _ => false,
        }
    }

    fn is_proxy(&self, o: ObjRef) -> bool {
        matches!(self.obj_for_kind(o).kind, ObjectKind::Proxy(_))
    }

    // ------------------------------------------------- [[GetPrototypeOf]]

    /// `[[GetPrototypeOf]]`.
    pub fn get_prototype_of(&mut self, o: ObjRef) -> JsResult<Option<ObjRef>> {
        if let Some((w, _)) = self.c_unforwarded(o) {
            return Ok(self.c_proto(w));
        }
        if self.is_proxy(o) {
            return self.proxy_get_prototype_of(o);
        }
        Ok(self.obj(o).proto)
    }

    /// `[[SetPrototypeOf]]`.
    pub fn set_prototype_of(&mut self, o: ObjRef, proto: Option<ObjRef>) -> JsResult<bool> {
        if self.is_proxy(o) {
            return self.proxy_set_prototype_of(o, proto);
        }
        Ok(self.ordinary_set_prototype_of(o, proto))
    }

    /// OrdinarySetPrototypeOf (also used by immutable-prototype objects).
    pub fn ordinary_set_prototype_of(&mut self, o: ObjRef, proto: Option<ObjRef>) -> bool {
        let obj = self.obj(o);
        if obj.proto == proto {
            return true;
        }
        if !obj.extensible {
            return false;
        }
        // Immutable prototype exotic: %Object.prototype%.
        if self
            .realms
            .iter()
            .any(|r| r.intrinsics.object_prototype == o)
        {
            return false;
        }
        let mut p = proto;
        while let Some(pp) = p {
            if pp == o {
                return false;
            }
            if self.is_proxy(pp) {
                break;
            }
            p = self.obj(pp).proto;
        }
        self.set_proto_of(o, proto, true);
        true
    }

    /// `[[IsExtensible]]`.
    pub fn is_extensible(&mut self, o: ObjRef) -> JsResult<bool> {
        if self.is_proxy(o) {
            return self.proxy_is_extensible(o);
        }
        Ok(self.obj(o).extensible)
    }

    /// `[[PreventExtensions]]`.
    pub fn prevent_extensions(&mut self, o: ObjRef) -> JsResult<bool> {
        match &self.obj_for_kind(o).kind {
            ObjectKind::Proxy(_) => return self.proxy_prevent_extensions(o),
            ObjectKind::TypedArray(_) if !self.typed_array_is_fixed_length(o) => return Ok(false),
            ObjectKind::Host(h) if h.class.exotic.is_some_and(|e| e.prevent_extensions_fails) => {
                return Ok(false);
            }
            _ => {}
        }
        self.obj_mut(o).extensible = false;
        Ok(true)
    }

    // --------------------------------------------- [[GetOwnProperty]]

    /// `[[GetOwnProperty]]`.
    /// Whether own property `key` of an ordinary object or Array exists
    /// and is enumerable, without reading its value (`None` for other
    /// kinds of objects, whose properties may be exotic).
    pub fn ordinary_own_enumerable(&self, o: ObjRef, key: &PropertyKey) -> Option<bool> {
        let ob = self.obj(o);
        if !matches!(ob.kind, ObjectKind::Ordinary | ObjectKind::Array { .. }) {
            return None;
        }
        Some(
            ob.props
                .attrs(&self.shapes, key)
                .is_some_and(|a| a & attrs::ENUMERABLE != 0),
        )
    }

    /// Whether an ordinary object or Array has own property `key`, without
    /// reading its value (`None` for other kinds of objects).
    pub fn ordinary_has_own(&self, o: ObjRef, key: &PropertyKey) -> Option<bool> {
        let ob = self.obj(o);
        match (&ob.kind, key) {
            (ObjectKind::Ordinary, _) => {}
            (ObjectKind::Array { .. }, PropertyKey::String(s)) if s.eq_str("length") => {
                return Some(true);
            }
            (ObjectKind::Array { .. }, _) => {}
            _ => return None,
        }
        if let (ObjectKind::Ordinary, PropertyKey::String(s)) = (&ob.kind, key)
            && let Some(b) = self.keyed_has_own(&ob, s)
        {
            return Some(b);
        }
        Some(ob.props.attrs(&self.shapes, key).is_some())
    }

    pub fn get_own_property(
        &mut self,
        o: ObjRef,
        key: &PropertyKey,
    ) -> JsResult<Option<PropertyDescriptor>> {
        if self.proto_pending_key(o, key) {
            self.materialize_proto(o);
        }
        match &self.obj_for_kind(o).kind {
            ObjectKind::Proxy(_) => return self.proxy_get_own_property(o, key),
            ObjectKind::TypedArray(_) => {
                if let Some(idx) = key.canonical_numeric_index() {
                    return Ok(self
                        .typed_array_get(o, idx)
                        .map(|v| PropertyDescriptor::data(v, attrs::WEC)));
                }
            }
            ObjectKind::Namespace(_) => return self.namespace_get_own_property(o, key),
            ObjectKind::Host(h) if h.class.exotic.is_some() => {
                if let Some(e) = h.class.exotic
                    && let Some(d) = (e.get_own)(self, o, key, false)?
                {
                    return Ok(Some(d));
                }
            }
            ObjectKind::Arguments(Some(_)) => {
                let Some(mut desc) = self.ordinary_get_own(o, key) else {
                    return Ok(None);
                };
                if let Some(v) = self.arguments_mapped_value(o, key) {
                    desc.value = Some(v);
                }
                return Ok(Some(desc));
            }
            _ => {}
        }
        let d = self.ordinary_get_own(o, key);
        if let Some(g) = self.lazy_property_getter(d.as_ref()) {
            self.define_lazy_property(g);
            return Ok(self.ordinary_get_own(o, key));
        }
        Ok(d)
    }

    /// The getter of `d` if `d` is a property defined on first use (see
    /// [`NativeSpecial::LazyProperty`](crate::object::NativeSpecial)).
    #[inline]
    pub(crate) fn lazy_property_getter(&self, d: Option<&PropertyDescriptor>) -> Option<ObjRef> {
        match d {
            Some(PropertyDescriptor {
                get: Some(Value::Object(g)),
                ..
            }) => match &self.obj_for_kind(*g).kind {
                ObjectKind::Native(n)
                    if n.special == crate::object::NativeSpecial::LazyProperty =>
                {
                    Some(*g)
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// Calls the getter `g` of a property defined on first use, which
    /// defines it (`this` undefined; the result and any exception are
    /// dropped: the property is whatever the getter left). The mark is
    /// cleared first: the getter runs this way once, and its own
    /// definition of the property does not find a lazy getter again.
    pub(crate) fn define_lazy_property(&mut self, g: ObjRef) {
        if let ObjectKind::Native(n) = &mut self.obj_mut(g).kind {
            n.special = crate::object::NativeSpecial::None;
        }
        let _ = self.call(&Value::Object(g), Value::Undefined, &[]);
    }

    /// OrdinaryGetOwnProperty (with Array `length` and String exotic indices).
    pub fn ordinary_get_own(&self, o: ObjRef, key: &PropertyKey) -> Option<PropertyDescriptor> {
        if let Some((w, h)) = self.c_unforwarded(o) {
            if matches!(key, PropertyKey::Index(_)) {
                return None;
            }
            let (i, a) = self.shapes.own_slot(oxide_js_gc::header::shape(h), key)?;
            let r = self.c_slot(w, h, i).unwrap_or(RawValue::Undefined);
            return Some(PropertyDescriptor::data(self.shapes.prims.val(&r), a));
        }
        let obj = self.obj(o);
        match (&obj.kind, key) {
            (
                ObjectKind::Array {
                    length,
                    length_writable,
                },
                PropertyKey::String(s),
            ) if s.eq_str("length") => {
                let a = if *length_writable { attrs::WRITABLE } else { 0 };
                return Some(PropertyDescriptor::data(
                    Value::Number(f64::from(*length)),
                    a,
                ));
            }
            (ObjectKind::String(s), PropertyKey::Index(i)) if (*i as usize) < s.len() => {
                let c = s.slice(*i as usize, *i as usize + 1);
                return Some(PropertyDescriptor::data(
                    Value::String(c),
                    attrs::ENUMERABLE,
                ));
            }
            _ => {}
        }
        obj.props
            .get(&self.shapes, key)
            .map(|(a, s)| PropertyDescriptor::from_slot(a, s))
    }

    // ------------------------------------------ [[DefineOwnProperty]]

    /// `[[DefineOwnProperty]]`.
    pub fn define_own_property(
        &mut self,
        o: ObjRef,
        key: PropertyKey,
        desc: PropertyDescriptor,
    ) -> JsResult<bool> {
        match &self.obj_for_kind(o).kind {
            ObjectKind::Proxy(_) => return self.proxy_define_own_property(o, key, desc),
            ObjectKind::Array { .. } => return self.array_define_own_property(o, key, desc),
            ObjectKind::TypedArray(_) => {
                if let Some(idx) = key.canonical_numeric_index() {
                    return self.typed_array_define(o, idx, desc);
                }
            }
            ObjectKind::Namespace(_) => return self.namespace_define_own_property(o, key, desc),
            ObjectKind::Host(h) if h.class.exotic.is_some() => {
                if let Some(e) = h.class.exotic
                    && let Some(r) = (e.define_own)(self, o, &key, &desc)?
                {
                    return Ok(r);
                }
            }
            ObjectKind::Arguments(Some(_)) => {
                return self.arguments_define_own_property(o, key, desc);
            }
            ObjectKind::String(s) => {
                if let PropertyKey::Index(i) = key
                    && (i as usize) < s.len()
                {
                    let current = self.ordinary_get_own(o, &key);
                    return Ok(is_compatible(false, &desc, current.as_ref()));
                }
            }
            _ => {}
        }
        Ok(self.ordinary_define_own_property(o, key, desc))
    }

    /// OrdinaryDefineOwnProperty + ValidateAndApplyPropertyDescriptor
    /// ([§10.1.6.3](https://tc39.es/ecma262/#sec-validateandapplypropertydescriptor)).
    pub fn ordinary_define_own_property(
        &mut self,
        o: ObjRef,
        key: PropertyKey,
        desc: PropertyDescriptor,
    ) -> bool {
        if self.proto_pending(o) {
            self.materialize_proto(o);
        }
        let mut current = self.ordinary_get_own(o, &key);
        if let Some(g) = self.lazy_property_getter(current.as_ref()) {
            self.define_lazy_property(g);
            current = self.ordinary_get_own(o, &key);
        }
        let extensible = self.obj(o).extensible;
        match current {
            None => {
                if !extensible {
                    return false;
                }
                let a = desc.attr_bits();
                let slot = desc.to_slot();
                let kind = match slot {
                    Slot::Data(_) => a & !attrs::ACCESSOR,
                    Slot::Accessor(..) => a | attrs::ACCESSOR,
                };
                self.building_define(o, &key, kind);
                let fh = self.fat_mut(o);
                let Vm { heap, shapes, .. } = self;
                if let crate::heap::Cell::Object(obj) = heap.get_mut(fh) {
                    obj.props.set(shapes, key, a, slot);
                }
                true
            }
            Some(cur) => {
                if !is_compatible(extensible, &desc, Some(&cur)) {
                    return false;
                }
                // Apply.
                let mut new = cur.clone();
                if desc.is_accessor() && cur.is_data() {
                    new.value = None;
                    new.writable = None;
                    new.get = Some(Value::Undefined);
                    new.set = Some(Value::Undefined);
                } else if desc.is_data() && cur.is_accessor() {
                    new.get = None;
                    new.set = None;
                    new.value = Some(Value::Undefined);
                    new.writable = Some(false);
                }
                if let Some(v) = desc.value {
                    new.value = Some(v);
                }
                if let Some(w) = desc.writable {
                    new.writable = Some(w);
                }
                if let Some(g) = desc.get {
                    new.get = Some(g);
                }
                if let Some(s) = desc.set {
                    new.set = Some(s);
                }
                if let Some(e) = desc.enumerable {
                    new.enumerable = Some(e);
                }
                if let Some(c) = desc.configurable {
                    new.configurable = Some(c);
                }
                let a = new.attr_bits();
                let slot = new.to_slot();
                let fh = self.fat_mut(o);
                let Vm { heap, shapes, .. } = self;
                if let crate::heap::Cell::Object(obj) = heap.get_mut(fh) {
                    obj.props.set(shapes, key, a, slot);
                }
                true
            }
        }
    }

    /// ArraySetLength and array index definition ([§10.4.2.1](https://tc39.es/ecma262/#sec-array-exotic-objects-defineownproperty-p-desc)).
    fn array_define_own_property(
        &mut self,
        o: ObjRef,
        key: PropertyKey,
        desc: PropertyDescriptor,
    ) -> JsResult<bool> {
        if key.is_str("length") {
            let Some(v) = desc.value.clone() else {
                // Generic/attribute-only change of length.
                return Ok(self.array_set_length_attrs(o, &desc, None));
            };
            let new_len = self.to_uint32(&v)?;
            let number_len = self.to_number(&v)?;
            if f64::from(new_len) != number_len {
                return Err(self.range_error("Invalid array length"));
            }
            return Ok(self.array_set_length_attrs(o, &desc, Some(new_len)));
        }
        if let PropertyKey::Index(i) = key {
            let (len, len_writable) = match &self.obj_for_kind(o).kind {
                ObjectKind::Array {
                    length,
                    length_writable,
                } => (*length, *length_writable),
                _ => unreachable!(),
            };
            if i >= len && !len_writable {
                return Ok(false);
            }
            if !self.ordinary_define_own_property(o, key, desc) {
                return Ok(false);
            }
            if i >= len
                && let ObjectKind::Array { length, .. } = &mut self.obj_mut(o).kind
            {
                *length = i + 1;
            }
            return Ok(true);
        }
        Ok(self.ordinary_define_own_property(o, key, desc))
    }

    fn array_set_length_attrs(
        &mut self,
        o: ObjRef,
        desc: &PropertyDescriptor,
        new_len: Option<u32>,
    ) -> bool {
        let (old_len, writable) = match &self.obj_for_kind(o).kind {
            ObjectKind::Array {
                length,
                length_writable,
            } => (*length, *length_writable),
            _ => return false,
        };
        if desc.configurable == Some(true) || desc.enumerable == Some(true) || desc.is_accessor() {
            return false;
        }
        let new_len = new_len.unwrap_or(old_len);
        if !writable && (desc.writable == Some(true) || new_len != old_len) {
            return false;
        }
        let mut ok = true;
        let mut final_len = new_len;
        if new_len < old_len {
            final_len = self.obj_mut(o).props.truncate_elements(new_len);
            if final_len != new_len {
                ok = false;
            }
        }
        if let ObjectKind::Array {
            length,
            length_writable,
        } = &mut self.obj_mut(o).kind
        {
            *length = final_len;
            if desc.writable == Some(false) {
                *length_writable = false;
            }
        }
        ok
    }

    // ---------------------------------------------- [[HasProperty]]

    /// `[[HasProperty]]`.
    pub fn has_property(&mut self, o: ObjRef, key: &PropertyKey) -> JsResult<bool> {
        let mut cur = o;
        loop {
            match &self.obj_for_kind(cur).kind {
                ObjectKind::Proxy(_) => return self.proxy_has(cur, key),
                ObjectKind::TypedArray(_) => {
                    if let Some(idx) = key.canonical_numeric_index() {
                        return Ok(self.typed_array_get(cur, idx).is_some());
                    }
                }
                ObjectKind::Namespace(_) => return self.namespace_has(cur, key),
                ObjectKind::Host(h) if h.class.exotic.is_some() => {
                    if let Some(e) = h.class.exotic
                        && (e.get_own)(self, cur, key, false)?.is_some()
                    {
                        return Ok(true);
                    }
                }
                _ => {}
            }
            if self.proto_pending_key(cur, key) {
                self.materialize_proto(cur);
            }
            if self.ordinary_get_own(cur, key).is_some() {
                return Ok(true);
            }
            match self.obj(cur).proto {
                Some(p) => cur = p,
                None => return Ok(false),
            }
        }
    }

    // ------------------------------------------------------- [[Get]]

    /// `[[Get]]`.
    pub fn get(&mut self, o: ObjRef, key: &PropertyKey, receiver: &Value) -> JsResult<Value> {
        let mut cur = o;
        let mut steps = 0u32;
        loop {
            steps += 1;
            if steps > 100_000 {
                return Err(self.range_error("prototype chain too long"));
            }
            // A compact object: its own data properties in its words (no
            // elements, accessors or lazy properties of its own).
            if let Some((w, h)) = self.c_unforwarded(cur) {
                if !matches!(key, PropertyKey::Index(_))
                    && let Some((i, _)) = self.shapes.own_slot(oxide_js_gc::header::shape(h), key)
                {
                    let r = self.c_slot(w, h, i).unwrap_or(RawValue::Undefined);
                    return Ok(self.shapes.prims.val(&r));
                }
                match self.c_proto(w) {
                    Some(p) => {
                        cur = p;
                        continue;
                    }
                    None => return Ok(Value::Undefined),
                }
            }
            match &self.obj_for_kind(cur).kind {
                ObjectKind::Proxy(_) => return self.proxy_get(cur, key, receiver),
                ObjectKind::TypedArray(_) => {
                    if let Some(idx) = key.canonical_numeric_index() {
                        return Ok(self.typed_array_get(cur, idx).unwrap_or(Value::Undefined));
                    }
                }
                ObjectKind::Namespace(ns)
                    if !key.is_symbol() && !(ns.deferred && key.is_str("then")) =>
                {
                    return self.namespace_get(cur, key);
                }
                ObjectKind::Host(h) if h.class.exotic.is_some() => {
                    if let Some(e) = h.class.exotic
                        && let Some(desc) = (e.get_own)(self, cur, key, false)?
                    {
                        if let Some(v) = desc.value {
                            return Ok(v);
                        }
                        return match desc.get {
                            Some(g @ Value::Object(_)) => self.call(&g, receiver.clone(), &[]),
                            _ => Ok(Value::Undefined),
                        };
                    }
                }
                ObjectKind::Arguments(Some(_)) => {
                    if let Some(v) = self.arguments_mapped_value(cur, key) {
                        return Ok(v);
                    }
                }
                _ => {}
            }
            if self.proto_pending_key(cur, key) {
                let p = self.materialize_proto(cur);
                if *key == self.keys.prototype {
                    return Ok(Value::Object(p));
                }
            }
            if let Some(desc) = self.ordinary_get_own(cur, key) {
                if let Some(v) = desc.value {
                    return Ok(self.sloppy_function_property(cur, key).unwrap_or(v));
                }
                return match desc.get {
                    Some(Value::Object(g)) => {
                        let r = self.call(&Value::Object(g), receiver.clone(), &[])?;
                        Ok(r)
                    }
                    _ => Ok(Value::Undefined),
                };
            }
            match self.obj(cur).proto {
                Some(p) => cur = p,
                None => return Ok(Value::Undefined),
            }
        }
    }

    /// GetV: `[[Get]]` on ToObject(v) with `v` as the receiver.
    pub fn get_v(&mut self, v: &Value, key: &PropertyKey) -> JsResult<Value> {
        match v {
            Value::Object(o) => self.get(*o, key, v),
            Value::String(s) => {
                match key {
                    PropertyKey::Index(i) if (*i as usize) < s.len() => {
                        return Ok(Value::String(s.slice(*i as usize, *i as usize + 1)));
                    }
                    PropertyKey::String(k) if k.eq_str("length") => {
                        return Ok(Value::Number(s.len() as f64));
                    }
                    _ => {}
                }
                let p = self.intrinsics().string_prototype;
                self.get(p, key, v)
            }
            Value::Undefined | Value::Null | Value::Empty => {
                let k = key.to_js_string();
                Err(self.type_error(&format!(
                    "Cannot read properties of {} (reading '{}')",
                    if v.is_undefined() {
                        "undefined"
                    } else {
                        "null"
                    },
                    k
                )))
            }
            _ => {
                let i = self.intrinsics();
                let p = match v {
                    Value::Bool(_) => i.boolean_prototype,
                    Value::Number(_) => i.number_prototype,
                    Value::Symbol(_) => i.symbol_prototype,
                    _ => i.bigint_prototype,
                };
                self.get(p, key, v)
            }
        }
    }

    /// Get(O, P) with O as receiver.
    pub fn get_prop(&mut self, o: ObjRef, key: impl Into<PropertyKey>) -> JsResult<Value> {
        let k = key.into();
        self.get(o, &k, &Value::Object(o))
    }

    /// GetMethod ([§7.3.11](https://tc39.es/ecma262/#sec-getmethod)).
    pub fn get_method(&mut self, v: &Value, key: &PropertyKey) -> JsResult<Value> {
        let f = self.get_v(v, key)?;
        if f.is_nullish() {
            return Ok(Value::Undefined);
        }
        if !self.is_callable(&f) {
            return Err(self.type_error(&format!("{} is not a function", key.to_js_string())));
        }
        Ok(f)
    }

    // ------------------------------------------------------- [[Set]]

    /// `[[Set]]`.
    pub fn set(
        &mut self,
        o: ObjRef,
        key: PropertyKey,
        v: Value,
        receiver: &Value,
    ) -> JsResult<bool> {
        // Fast path: own writable data property on an ordinary-ish receiver.
        if let Value::Object(r) = receiver
            && *r == o
            && let Some((w, h)) = self.c_unforwarded(o)
            && let Some(done) = self.c_set(w, h, &key, &v)
        {
            return Ok(done);
        }
        // A compact object the fast path above declined (a setter or a
        // read-only property up the chain, an element, no room) takes the
        // generic path: it is forwarded only if a property is added.
        if let Value::Object(r) = receiver
            && *r == o
            && self.c_unforwarded(o).is_none()
        {
            let obj = self.obj(o);
            let plain = matches!(
                obj.kind,
                ObjectKind::Ordinary
                    | ObjectKind::Function(_)
                    | ObjectKind::Native(_)
                    | ObjectKind::Error(_)
                    | ObjectKind::Array { .. }
            );
            if plain && !(matches!(obj.kind, ObjectKind::Array { .. }) && key.is_str("length")) {
                // One lookup: an own writable data property is written in
                // place.
                let addable = matches!(obj.kind, ObjectKind::Ordinary) && obj.extensible;
                let proto = obj.proto;
                let fh = self.fat_mut(o);
                let Vm { heap, shapes, .. } = self;
                let written = match heap.get_mut(fh) {
                    crate::heap::Cell::Object(obj) => obj.props.write_own_data(shapes, &key, &v),
                    _ => Some(false),
                };
                match written {
                    Some(true) => return Ok(true),
                    // Fast path: a new data property of an extensible
                    // ordinary object whose prototype chain has no such
                    // property or a writable data property (OrdinarySet
                    // then defines it on the receiver with default
                    // attributes, as below, without the descriptors).
                    None if addable && self.chain_allows_add(proto, &key) => {
                        let fh = self.fat_mut(o);
                        let Vm { heap, shapes, .. } = self;
                        if let crate::heap::Cell::Object(obj) = heap.get_mut(fh) {
                            obj.props.add_absent(shapes, key, attrs::WEC, Slot::Data(v));
                        }
                        return Ok(true);
                    }
                    _ => {}
                }
            }
        }
        let mut cur = o;
        loop {
            match &self.obj_for_kind(cur).kind {
                ObjectKind::Proxy(_) => return self.proxy_set(cur, key, v, receiver),
                ObjectKind::TypedArray(_) => {
                    if let Some(idx) = key.canonical_numeric_index() {
                        if let Value::Object(r) = receiver
                            && *r == cur
                        {
                            self.typed_array_set(cur, idx, &v)?;
                            return Ok(true);
                        }
                        if self.typed_array_get(cur, idx).is_none() {
                            return Ok(true);
                        }
                    }
                }
                ObjectKind::Namespace(_) => return Ok(false),
                ObjectKind::Host(h) if h.class.exotic.is_some() => {
                    if let Some(e) = h.class.exotic {
                        if let Value::Object(r) = receiver
                            && *r == cur
                            && let Some(ok) = (e.set)(self, cur, &key, &v)?
                        {
                            return Ok(ok);
                        }
                        if let Some(desc) = (e.get_own)(self, cur, &key, true)? {
                            return self.set_with_own_desc(key, v, receiver, desc);
                        }
                    }
                }
                ObjectKind::Arguments(Some(_)) => {
                    if let Value::Object(r) = receiver
                        && *r == cur
                        && self.arguments_mapped_value(cur, &key).is_some()
                    {
                        // Writes go through [[DefineOwnProperty]] semantics below,
                        // and the mapped binding is updated by arguments_set.
                        return self.arguments_set(cur, key, v);
                    }
                }
                _ => {}
            }
            if self.proto_pending_key(cur, &key) {
                if let Value::Object(r) = receiver
                    && *r == cur
                    && key == self.keys.prototype
                {
                    // The pending property is a writable data property:
                    // create it with the new value directly.
                    self.materialize_proto_with(cur, Some(v));
                    return Ok(true);
                }
                self.materialize_proto(cur);
            }
            if let Some(desc) = self.ordinary_get_own(cur, &key) {
                return self.set_with_own_desc(key, v, receiver, desc);
            }
            match self.obj(cur).proto {
                Some(p) => cur = p,
                None => {
                    let desc = PropertyDescriptor::data(Value::Undefined, attrs::WEC);
                    return self.set_with_own_desc(key, v, receiver, desc);
                }
            }
        }
    }

    /// Whether `[[Set]]` of `key` on a receiver that lacks it, with
    /// prototype chain `p`, adds a data property with default attributes
    /// and does nothing else (given an extensible ordinary receiver): the
    /// first object of the chain that has the key, if any, has it as a
    /// writable data property. Every object on the chain must be one whose
    /// own properties are its property map (no exotic lookups, no pending
    /// `prototype`); anything else answers `false` (the caller takes the
    /// general path).
    pub(crate) fn chain_allows_add(&self, mut p: Option<ObjRef>, key: &PropertyKey) -> bool {
        let mut depth = 0;
        while let Some(c) = p {
            depth += 1;
            let ob = self.obj(c);
            let plain = match ob.kind {
                ObjectKind::Ordinary
                | ObjectKind::Function(_)
                | ObjectKind::Native(_)
                | ObjectKind::Error(_) => true,
                ObjectKind::Array { .. } => !key.is_str("length"),
                _ => false,
            };
            if depth > 64 || !plain || self.proto_pending_key(c, key) {
                return false;
            }
            if let PropertyKey::Index(_) = key {
                // (Sparse elements' attributes need not carry the accessor
                // bit: ask the slot.)
                if let Some((a, s)) = ob.props.get(&self.shapes, key) {
                    return matches!(s, Slot::Data(_)) && a & attrs::WRITABLE != 0;
                }
            } else if let Some(a) = ob.props.attrs(&self.shapes, key) {
                return a & attrs::ACCESSOR == 0 && a & attrs::WRITABLE != 0;
            }
            p = ob.proto;
        }
        true
    }

    /// Whether neither `o` nor any object of its prototype chain has
    /// property `key`, when finding that out runs no code and needs no
    /// exotic lookup; `false` when the key is there, or for any other
    /// object on the way (a proxy, a host object, ...).
    pub fn plain_chain_lacks(&self, o: ObjRef, key: &PropertyKey) -> bool {
        let mut p = Some(o);
        let mut depth = 0;
        while let Some(c) = p {
            depth += 1;
            let ob = self.obj(c);
            let plain = match ob.kind {
                ObjectKind::Ordinary | ObjectKind::Function(_) | ObjectKind::Native(_) => true,
                ObjectKind::Array { .. } => !key.is_str("length"),
                _ => false,
            };
            if depth > 64
                || !plain
                || self.proto_pending_key(c, key)
                || ob.props.contains(&self.shapes, key)
            {
                return false;
            }
            p = ob.proto;
        }
        true
    }

    /// OrdinarySetWithOwnDescriptor ([§10.1.9.2](https://tc39.es/ecma262/#sec-ordinarysetwithowndescriptor)).
    pub(crate) fn set_with_own_desc(
        &mut self,
        key: PropertyKey,
        v: Value,
        receiver: &Value,
        own: PropertyDescriptor,
    ) -> JsResult<bool> {
        if own.is_data() {
            if own.writable == Some(false) {
                return Ok(false);
            }
            let Value::Object(r) = receiver else {
                return Ok(false);
            };
            let r = *r;
            match self.get_own_property(r, &key)? {
                Some(existing) => {
                    if existing.is_accessor() || existing.writable == Some(false) {
                        return Ok(false);
                    }
                    self.define_own_property(
                        r,
                        key,
                        PropertyDescriptor {
                            value: Some(v),
                            ..Default::default()
                        },
                    )
                }
                None => self.define_own_property(r, key, PropertyDescriptor::data(v, attrs::WEC)),
            }
        } else {
            match own.set {
                Some(Value::Object(s)) => {
                    self.call(&Value::Object(s), receiver.clone(), &[v])?;
                    Ok(true)
                }
                _ => Ok(false),
            }
        }
    }

    /// PutValue-style Set on any value (primitives use their prototype).
    pub fn set_v(
        &mut self,
        target: &Value,
        key: PropertyKey,
        v: Value,
        strict: bool,
    ) -> JsResult<()> {
        let ok = match target {
            Value::Object(o) => self.set(*o, key.clone(), v, target)?,
            Value::Undefined | Value::Null | Value::Empty => {
                let k = key.to_js_string();
                return Err(self.type_error(&format!(
                    "Cannot set properties of {} (setting '{}')",
                    if target.is_undefined() {
                        "undefined"
                    } else {
                        "null"
                    },
                    k
                )));
            }
            _ => {
                let o = self.to_object(target)?;
                self.set(o, key.clone(), v, target)?
            }
        };
        if !ok && strict {
            return Err(self.type_error(&format!(
                "Cannot assign to read only property '{}'",
                key.to_js_string()
            )));
        }
        Ok(())
    }

    /// Set(O, P, V, Throw).
    pub fn set_prop(
        &mut self,
        o: ObjRef,
        key: impl Into<PropertyKey>,
        v: Value,
        throw: bool,
    ) -> JsResult<()> {
        let key = key.into();
        let ok = self.set(o, key.clone(), v, &Value::Object(o))?;
        if !ok && throw {
            return Err(self.type_error(&format!(
                "Cannot assign to read only property '{}'",
                key.to_js_string()
            )));
        }
        Ok(())
    }

    // ----------------------------------------------------- [[Delete]]

    /// `[[Delete]]`.
    pub fn delete(&mut self, o: ObjRef, key: &PropertyKey) -> JsResult<bool> {
        match &self.obj_for_kind(o).kind {
            ObjectKind::Proxy(_) => return self.proxy_delete(o, key),
            ObjectKind::TypedArray(_) => {
                if let Some(idx) = key.canonical_numeric_index() {
                    return Ok(self.typed_array_get(o, idx).is_none());
                }
            }
            ObjectKind::Namespace(_) => {
                if self.namespace_symbol_like(o, key) {
                    return Ok(self.ordinary_delete(o, key));
                }
                return Ok(!self.namespace_exports(o)?.contains(&key.to_js_string()));
            }
            ObjectKind::Host(h) if h.class.exotic.is_some() => {
                if let Some(e) = h.class.exotic
                    && let Some(r) = (e.delete)(self, o, key)?
                {
                    return Ok(r);
                }
            }
            ObjectKind::Arguments(Some(_)) => {
                let mapped = self.arguments_mapped_value(o, key).is_some();
                let r = self.ordinary_delete(o, key);
                if r && mapped {
                    self.arguments_unmap(o, key);
                }
                return Ok(r);
            }
            _ => {}
        }
        Ok(self.ordinary_delete(o, key))
    }

    /// OrdinaryDelete.
    pub fn ordinary_delete(&mut self, o: ObjRef, key: &PropertyKey) -> bool {
        if self.proto_pending(o) {
            self.materialize_proto(o);
        }
        match self.ordinary_get_own(o, key) {
            None => true,
            Some(d) if d.configurable == Some(true) => {
                if let ObjectKind::String(s) = &self.obj_for_kind(o).kind
                    && let PropertyKey::Index(i) = key
                    && (*i as usize) < s.len()
                {
                    return false;
                }
                let fh = self.fat_mut(o);
                let Vm { heap, shapes, .. } = self;
                if let crate::heap::Cell::Object(obj) = heap.get_mut(fh) {
                    obj.props.remove(shapes, key);
                }
                true
            }
            Some(_) => false,
        }
    }

    // ---------------------------------------------- [[OwnPropertyKeys]]

    /// `[[OwnPropertyKeys]]`.
    pub fn own_property_keys(&mut self, o: ObjRef) -> JsResult<Vec<PropertyKey>> {
        if self.proto_pending(o) {
            self.materialize_proto(o);
        }
        match &self.obj_for_kind(o).kind {
            ObjectKind::Proxy(_) => return self.proxy_own_keys(o),
            ObjectKind::TypedArray(_) => {
                let len = self.typed_array_length(o).unwrap_or(0);
                let mut keys: Vec<PropertyKey> =
                    (0..len).map(|i| PropertyKey::from_u64(i as u64)).collect();
                keys.extend(self.obj(o).props.keys(&self.shapes));
                return Ok(keys);
            }
            ObjectKind::Namespace(_) => {
                let mut keys: Vec<PropertyKey> = self
                    .namespace_exports(o)?
                    .into_iter()
                    .map(PropertyKey::from_str_value)
                    .collect();
                keys.extend(
                    self.obj(o)
                        .props
                        .keys(&self.shapes)
                        .into_iter()
                        .filter(|k| k.is_symbol()),
                );
                return Ok(keys);
            }
            ObjectKind::Host(h) if h.class.exotic.is_some() => {
                if let Some(e) = h.class.exotic {
                    let keys = (e.own_keys)(self, o)?;
                    let ordinary = self.ordinary_own_keys(o);
                    if keys.is_empty() {
                        return Ok(ordinary);
                    }
                    return Ok(merge_exotic_keys(keys, ordinary));
                }
            }
            _ => {}
        }
        Ok(self.ordinary_own_keys(o))
    }

    /// The number of own string-keyed named properties of `o` (its own
    /// property map only, as [`Vm::ordinary_own_keys`] without indices and
    /// symbols), without collecting the keys.
    pub fn ordinary_string_key_count(&self, o: ObjRef) -> usize {
        self.obj(o).props.string_key_count(&self.shapes)
    }

    /// Makes the own named properties of `o` that `pick` selects (by key
    /// and attributes; only configurable, non-enumerable ones are offered)
    /// enumerable, in place and in order. Unlike redefining them one at a
    /// time, a shaped object stays shaped (it is rebuilt along shared
    /// transitions),
    /// so embedders can adjust whole prototypes cheaply (WebIDL members of
    /// interfaces written as classes are enumerable). Returns whether a
    /// property changed.
    pub fn make_enumerable(&mut self, o: ObjRef, pick: impl Fn(&PropertyKey, u8) -> bool) -> bool {
        if self.proto_pending(o) {
            self.materialize_proto(o);
        }
        let fh = self.fat_mut(o);
        match self.heap.get_mut(fh) {
            crate::heap::Cell::Object(ob) => ob.props.make_enumerable(&mut self.shapes, pick),
            crate::heap::Cell::Env(_) => false,
        }
    }

    /// OrdinaryOwnPropertyKeys (with String exotic indices and Array length).
    pub fn ordinary_own_keys(&self, o: ObjRef) -> Vec<PropertyKey> {
        let obj = self.obj(o);
        let mut keys = obj.props.keys(&self.shapes);
        match &obj.kind {
            ObjectKind::String(s) => {
                let mut v: Vec<PropertyKey> = (0..s.len() as u32).map(PropertyKey::Index).collect();
                v.extend(
                    keys.into_iter()
                        .filter(|k| !matches!(k, PropertyKey::Index(i) if (*i as usize) < s.len())),
                );
                // Keep integer keys sorted: string indices come first anyway.
                let (mut idx, rest): (Vec<_>, Vec<_>) = v
                    .into_iter()
                    .partition(|k| matches!(k, PropertyKey::Index(_)));
                idx.sort_by_key(|k| match k {
                    PropertyKey::Index(i) => *i,
                    _ => 0,
                });
                idx.extend(rest);
                idx
            }
            ObjectKind::Array { .. } => {
                // "length" comes right after the indices.
                let pos = keys
                    .iter()
                    .position(|k| !matches!(k, PropertyKey::Index(_)))
                    .unwrap_or(keys.len());
                keys.insert(pos, PropertyKey::String(JsStr::from("length")));
                keys
            }
            _ => keys,
        }
    }

    // ------------------------------------------------- arguments exotic

    /// An empty vector with room for `n` values, from the recycled buffers
    /// (give it back with [`Vm::recycle_values`] when done, e.g. after
    /// a call with it as the argument list).
    pub fn take_values(&mut self, n: usize) -> Vec<Value> {
        self.shapes.bufs.values.take(n)
    }

    /// An internal slot list ([`ObjectKind::Slots`])
    /// holding `values`, in a recycled box and buffer when there are some.
    pub fn slot_values<const N: usize>(&mut self, values: [Value; N]) -> crate::object::SlotValues {
        self.shapes.bufs.slot_list(values, N)
    }

    /// An internal slot list holding `values` (e.g. a vector from
    /// [`Vm::take_values`]), in a recycled box when there is one.
    pub fn slot_values_from(&mut self, values: Vec<Value>) -> crate::object::SlotValues {
        self.shapes.bufs.slot_list_from(values)
    }

    /// Returns a vector from [`Vm::take_values`] (or any other) to the
    /// recycled buffers.
    pub fn recycle_values(&mut self, v: Vec<Value>) {
        self.shapes.bufs.values.give(v);
    }

    /// Appends the values of the indices `0..len` of `o` to `out` if that
    /// cannot run any code (no getters, no proxies): Arrays and arguments
    /// objects whose first `len` elements are dense data properties
    /// (mapped arguments read their parameters). Returns whether it did;
    /// `out` is unchanged otherwise.
    pub fn dense_values_into(&self, o: ObjRef, len: usize, out: &mut Vec<Value>) -> bool {
        let ob = self.obj(o);
        let Some(d) = ob.props.dense() else {
            return false;
        };
        if d.len() < len || d[..len].iter().any(|x| x.is_empty()) {
            return false;
        }
        match &ob.kind {
            ObjectKind::Array { .. } | ObjectKind::Arguments(None) => {
                out.extend(d[..len].iter().map(|r| self.shapes.prims.val(r)));
                true
            }
            ObjectKind::Arguments(Some(a)) => {
                let EnvKind::Decl(env) = &self.env(a.env).kind else {
                    return false;
                };
                let start = out.len();
                for (i, v) in d[..len].iter().enumerate() {
                    match a.slot(i as u32) {
                        Some(s) => match env.slots.get(s as usize) {
                            Some(p) => out.push(self.shapes.prims.val(p)),
                            None => {
                                out.truncate(start);
                                return false;
                            }
                        },
                        None => out.push(self.shapes.prims.val(v)),
                    }
                }
                true
            }
            _ => false,
        }
    }

    fn arguments_slot(&self, o: ObjRef, key: &PropertyKey) -> Option<(crate::value::EnvRef, u32)> {
        let PropertyKey::Index(i) = key else {
            return None;
        };
        match &self.obj_for_kind(o).kind {
            ObjectKind::Arguments(Some(a)) => a.slot(*i).map(|slot| (a.env, slot)),
            _ => None,
        }
    }

    fn arguments_mapped_value(&self, o: ObjRef, key: &PropertyKey) -> Option<Value> {
        let (env, slot) = self.arguments_slot(o, key)?;
        match &self.env(env).kind {
            EnvKind::Decl(d) => d.slots.get(slot as usize).map(|r| self.shapes.prims.val(r)),
            _ => None,
        }
    }

    fn arguments_write(&mut self, o: ObjRef, key: &PropertyKey, v: Value) {
        if let Some((env, slot)) = self.arguments_slot(o, key) {
            self.env_slot_set(env, slot, v);
        }
    }

    fn arguments_unmap(&mut self, o: ObjRef, key: &PropertyKey) {
        if let PropertyKey::Index(i) = key
            && let ObjectKind::Arguments(Some(a)) = &mut self.obj_mut(o).kind
        {
            a.unmap(*i);
        }
    }

    fn arguments_define_own_property(
        &mut self,
        o: ObjRef,
        key: PropertyKey,
        desc: PropertyDescriptor,
    ) -> JsResult<bool> {
        let mapped = self.arguments_mapped_value(o, &key);
        let mut new_desc = desc.clone();
        if let Some(v) = &mapped
            && desc.is_data()
            && desc.value.is_none()
            && desc.writable == Some(false)
        {
            new_desc.value = Some(v.clone());
        }
        if !self.ordinary_define_own_property(o, key.clone(), new_desc) {
            return Ok(false);
        }
        if mapped.is_some() {
            if desc.is_accessor() {
                self.arguments_unmap(o, &key);
            } else {
                if let Some(v) = desc.value {
                    self.arguments_write(o, &key, v);
                }
                if desc.writable == Some(false) {
                    self.arguments_unmap(o, &key);
                }
            }
        }
        Ok(true)
    }

    fn arguments_set(&mut self, o: ObjRef, key: PropertyKey, v: Value) -> JsResult<bool> {
        // OrdinarySet on the object itself (own data property exists).
        let desc = self.ordinary_get_own(o, &key);
        match desc {
            Some(d) if d.is_data() && d.writable == Some(true) => {
                self.arguments_write(o, &key, v.clone());
                let fh = self.fat_mut(o);
                let Vm { heap, shapes, .. } = self;
                if let crate::heap::Cell::Object(obj) = heap.get_mut(fh) {
                    obj.props.set_value(shapes, &key, v);
                }
                Ok(true)
            }
            Some(d) => self.set_with_own_desc(key, v, &Value::Object(o), d),
            None => Ok(false),
        }
    }
}

/// Orders exotic keys (supported indices, then supported names) before the
/// ordinary own keys: integer keys ascending, then strings, then symbols.
fn merge_exotic_keys(mut exotic: Vec<PropertyKey>, ordinary: Vec<PropertyKey>) -> Vec<PropertyKey> {
    let (mut idx, rest): (Vec<_>, Vec<_>) = ordinary
        .into_iter()
        .filter(|k| !exotic.contains(k))
        .partition(|k| matches!(k, PropertyKey::Index(_)));
    let n = exotic
        .iter()
        .position(|k| !matches!(k, PropertyKey::Index(_)))
        .unwrap_or(exotic.len());
    let named = exotic.split_off(n);
    idx.extend(exotic);
    idx.sort_by_key(|k| match k {
        PropertyKey::Index(i) => *i,
        _ => 0,
    });
    idx.dedup();
    let (strs, syms): (Vec<_>, Vec<_>) = rest.into_iter().partition(|k| !k.is_symbol());
    idx.extend(named);
    idx.extend(strs);
    idx.extend(syms);
    idx
}

/// IsCompatiblePropertyDescriptor / the validation half of
/// ValidateAndApplyPropertyDescriptor.
pub fn is_compatible(
    extensible: bool,
    desc: &PropertyDescriptor,
    current: Option<&PropertyDescriptor>,
) -> bool {
    let Some(cur) = current else {
        return extensible;
    };
    if cur.configurable == Some(false) {
        if desc.configurable == Some(true) {
            return false;
        }
        if desc.enumerable.is_some() && desc.enumerable != cur.enumerable {
            return false;
        }
        if !desc.is_generic() && desc.is_accessor() != cur.is_accessor() {
            return false;
        }
        if cur.is_accessor() {
            if let Some(g) = &desc.get
                && !same_value(g, cur.get.as_ref().unwrap_or(&Value::Undefined))
            {
                return false;
            }
            if let Some(s) = &desc.set
                && !same_value(s, cur.set.as_ref().unwrap_or(&Value::Undefined))
            {
                return false;
            }
        } else if cur.writable == Some(false) {
            if desc.writable == Some(true) {
                return false;
            }
            if let Some(v) = &desc.value
                && !same_value(v, cur.value.as_ref().unwrap_or(&Value::Undefined))
            {
                return false;
            }
        }
    }
    let _ = opt_obj(&None);
    true
}
