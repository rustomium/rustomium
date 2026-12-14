//! Proxy exotic object internal methods ([§10.5](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots)).

use crate::conv::same_value;
use crate::object::ObjectKind;
use crate::props::{PropertyDescriptor, is_compatible};
use crate::shape::Slot;
use crate::value::{ObjRef, PropertyKey, Value};
use crate::vm::{JsResult, Vm};

/// Whether proxy traps are looked up in the keyed megamorphic cache and
/// `[[Get]]`'s invariant check is skipped for configurable properties of
/// ordinary targets (`OXJS_PROXY_FAST`, default on).
fn proxy_fast() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !std::env::var("OXJS_PROXY_FAST").is_ok_and(|v| v.trim() == "0"))
}

impl Vm {
    fn proxy_parts(&mut self, p: ObjRef) -> JsResult<(ObjRef, ObjRef)> {
        match &self.obj_for_kind(p).kind {
            ObjectKind::Proxy(d) => match (d.target, d.handler) {
                (Some(t), Some(h)) => Ok((t, h)),
                _ => Err(self.type_error("Cannot perform operation on a revoked proxy")),
            },
            _ => Err(self.type_error("not a proxy")),
        }
    }

    fn trap(&mut self, handler: ObjRef, name: &str) -> JsResult<Value> {
        self.check_stack()?;
        let key = PropertyKey::from_static(name);
        // A data property of a plain handler (the common case: an object
        // literal or class instance with methods), from the keyed
        // megamorphic cache: the key's string is the same on every call.
        if proxy_fast()
            && let PropertyKey::String(s) = &key
            && let Some(r) = self.keyed_table_get(handler, s)
        {
            let v = self.shapes.prims.val(&r);
            if v.is_nullish() {
                return Ok(Value::Undefined);
            }
            if self.is_callable(&v) {
                if crate::icstats::on() {
                    crate::icstats::count(crate::icstats::C::ProxyTrapTable);
                }
                return Ok(v);
            }
        }
        self.get_method(&Value::Object(handler), &key)
    }

    /// The invariant check of `[[Get]]` on a proxy needs the target's own
    /// property `key` only when it is non-configurable: for an ordinary
    /// target, the attributes say whether the full check can be skipped.
    fn proxy_get_check_needed(&mut self, t: ObjRef, key: &PropertyKey) -> bool {
        if !proxy_fast()
            || !matches!(self.obj_for_kind(t).kind, ObjectKind::Ordinary)
            || self.proto_pending_key(t, key)
        {
            return true;
        }
        let a = self.obj(t).props.attrs(&self.shapes, key);
        let needed = a.is_some_and(|a| a & crate::shape::attrs::CONFIGURABLE == 0);
        if !needed && crate::icstats::on() {
            crate::icstats::count(crate::icstats::C::ProxyGetNoCheck);
        }
        needed
    }

    /// FromPropertyDescriptor.
    pub fn from_property_descriptor(&mut self, d: &PropertyDescriptor) -> Value {
        let o = self.new_object();
        let wec = crate::shape::attrs::WEC;
        if let Some(v) = &d.value {
            self.define_value(o, "value", v.clone(), wec);
        }
        if let Some(w) = d.writable {
            self.define_value(o, "writable", Value::Bool(w), wec);
        }
        if let Some(g) = &d.get {
            self.define_value(o, "get", g.clone(), wec);
        }
        if let Some(s) = &d.set {
            self.define_value(o, "set", s.clone(), wec);
        }
        if let Some(e) = d.enumerable {
            self.define_value(o, "enumerable", Value::Bool(e), wec);
        }
        if let Some(c) = d.configurable {
            self.define_value(o, "configurable", Value::Bool(c), wec);
        }
        Value::Object(o)
    }

    /// ToPropertyDescriptor.
    pub fn to_property_descriptor(&mut self, v: &Value) -> JsResult<PropertyDescriptor> {
        let Value::Object(o) = v else {
            return Err(self.type_error("Property description must be an object"));
        };
        let o = *o;
        let mut d = PropertyDescriptor::default();
        let field = |vm: &mut Vm, key: fn(&Vm) -> &PropertyKey| -> JsResult<Option<Value>> {
            let key = &key(vm).clone();
            if let Some(found) = vm.ordinary_chain_get(o, key)? {
                return Ok(found);
            }
            if vm.has_property(o, key)? {
                Ok(Some(vm.get(o, key, &Value::Object(o))?))
            } else {
                Ok(None)
            }
        };
        if let Some(v) = field(self, |vm| &vm.keys.enumerable)? {
            d.enumerable = Some(self.truthy(&v));
        }
        if let Some(v) = field(self, |vm| &vm.keys.configurable)? {
            d.configurable = Some(self.truthy(&v));
        }
        if let Some(v) = field(self, |vm| &vm.keys.value)? {
            d.value = Some(v);
        }
        if let Some(v) = field(self, |vm| &vm.keys.writable)? {
            d.writable = Some(self.truthy(&v));
        }
        if let Some(g) = field(self, |vm| &vm.keys.get)? {
            if !g.is_undefined() && !self.is_callable(&g) {
                return Err(self.type_error("Getter must be a function"));
            }
            d.get = Some(g);
        }
        if let Some(s) = field(self, |vm| &vm.keys.set)? {
            if !s.is_undefined() && !self.is_callable(&s) {
                return Err(self.type_error("Setter must be a function"));
            }
            d.set = Some(s);
        }
        if d.is_accessor() && d.is_data() {
            return Err(self.type_error(
                "Invalid property descriptor. Cannot both specify accessors and a value or writable attribute",
            ));
        }
        Ok(d)
    }

    /// HasProperty followed by Get of `key` on `o` (with `o` as the
    /// receiver) in one walk, when `o` and its prototypes are ordinary
    /// objects: `Some(None)` when no object of the chain has the key,
    /// `Some(Some(v))` with the value (a getter is called) when one has.
    /// `None` when the chain holds another kind of object, whose lookups
    /// take the general path.
    fn ordinary_chain_get(
        &mut self,
        o: ObjRef,
        key: &PropertyKey,
    ) -> JsResult<Option<Option<Value>>> {
        let mut cur = o;
        loop {
            let ob = self.obj(cur);
            if !matches!(ob.kind, ObjectKind::Ordinary) {
                return Ok(None);
            }
            match ob.props.get(&self.shapes, key) {
                Some((_, Slot::Data(v))) => return Ok(Some(Some(v))),
                Some((_, Slot::Accessor(g, _))) => {
                    let Some(g) = g else {
                        return Ok(Some(Some(Value::Undefined)));
                    };
                    let v = self.call(&Value::Object(g), Value::Object(o), &[])?;
                    return Ok(Some(Some(v)));
                }
                None => match ob.proto {
                    Some(p) => cur = p,
                    None => return Ok(Some(None)),
                },
            }
        }
    }

    pub(crate) fn proxy_get_prototype_of(&mut self, p: ObjRef) -> JsResult<Option<ObjRef>> {
        let (t, h) = self.proxy_parts(p)?;
        let trap = self.trap(h, "getPrototypeOf")?;
        if trap.is_undefined() {
            return self.get_prototype_of(t);
        }
        let r = self.call(&trap, Value::Object(h), &[Value::Object(t)])?;
        let proto = match r {
            Value::Object(o) => Some(o),
            Value::Null => None,
            _ => {
                return Err(self.type_error(
                    "'getPrototypeOf' on proxy: trap returned neither object nor null",
                ));
            }
        };
        if self.is_extensible(t)? {
            return Ok(proto);
        }
        let tp = self.get_prototype_of(t)?;
        if tp != proto {
            return Err(self.type_error("'getPrototypeOf' on proxy: proxy target is non-extensible but the trap did not return its actual prototype"));
        }
        Ok(proto)
    }

    pub(crate) fn proxy_set_prototype_of(
        &mut self,
        p: ObjRef,
        v: Option<ObjRef>,
    ) -> JsResult<bool> {
        let (t, h) = self.proxy_parts(p)?;
        let trap = self.trap(h, "setPrototypeOf")?;
        if trap.is_undefined() {
            return self.set_prototype_of(t, v);
        }
        let arg = v.map_or(Value::Null, Value::Object);
        let r = self.call(&trap, Value::Object(h), &[Value::Object(t), arg])?;
        if !self.truthy(&r) {
            return Ok(false);
        }
        if self.is_extensible(t)? {
            return Ok(true);
        }
        let tp = self.get_prototype_of(t)?;
        if tp != v {
            return Err(self.type_error("'setPrototypeOf' on proxy: trap returned truish for setting a new prototype on the non-extensible proxy target"));
        }
        Ok(true)
    }

    pub(crate) fn proxy_is_extensible(&mut self, p: ObjRef) -> JsResult<bool> {
        let (t, h) = self.proxy_parts(p)?;
        let trap = self.trap(h, "isExtensible")?;
        if trap.is_undefined() {
            return self.is_extensible(t);
        }
        let r = self.call(&trap, Value::Object(h), &[Value::Object(t)])?;
        let b = self.truthy(&r);
        if b != self.is_extensible(t)? {
            return Err(self.type_error("'isExtensible' on proxy: trap result does not reflect extensibility of proxy target"));
        }
        Ok(b)
    }

    pub(crate) fn proxy_prevent_extensions(&mut self, p: ObjRef) -> JsResult<bool> {
        let (t, h) = self.proxy_parts(p)?;
        let trap = self.trap(h, "preventExtensions")?;
        if trap.is_undefined() {
            return self.prevent_extensions(t);
        }
        let r = self.call(&trap, Value::Object(h), &[Value::Object(t)])?;
        let b = self.truthy(&r);
        if b && self.is_extensible(t)? {
            return Err(self.type_error("'preventExtensions' on proxy: trap returned truish but the proxy target is extensible"));
        }
        Ok(b)
    }

    pub(crate) fn proxy_get_own_property(
        &mut self,
        p: ObjRef,
        key: &PropertyKey,
    ) -> JsResult<Option<PropertyDescriptor>> {
        let (t, h) = self.proxy_parts(p)?;
        let trap = self.trap(h, "getOwnPropertyDescriptor")?;
        if trap.is_undefined() {
            return self.get_own_property(t, key);
        }
        let r = self.call(&trap, Value::Object(h), &[Value::Object(t), key.to_value()])?;
        if !r.is_object() && !r.is_undefined() {
            return Err(self.type_error(
                "'getOwnPropertyDescriptor' on proxy: trap returned neither object nor undefined",
            ));
        }
        let target_desc = self.get_own_property(t, key)?;
        if r.is_undefined() {
            let Some(td) = target_desc else {
                return Ok(None);
            };
            if td.configurable == Some(false) {
                return Err(self.type_error("'getOwnPropertyDescriptor' on proxy: trap returned undefined for a non-configurable property"));
            }
            if !self.is_extensible(t)? {
                return Err(self.type_error("'getOwnPropertyDescriptor' on proxy: trap returned undefined for a property of a non-extensible target"));
            }
            return Ok(None);
        }
        let ext = self.is_extensible(t)?;
        let mut rd = self.to_property_descriptor(&r)?;
        // CompletePropertyDescriptor.
        if rd.is_generic() || rd.is_data() {
            rd.value.get_or_insert(Value::Undefined);
            rd.writable.get_or_insert(false);
        } else {
            rd.get.get_or_insert(Value::Undefined);
            rd.set.get_or_insert(Value::Undefined);
        }
        rd.enumerable.get_or_insert(false);
        rd.configurable.get_or_insert(false);
        if !is_compatible(ext, &rd, target_desc.as_ref()) {
            return Err(self.type_error("'getOwnPropertyDescriptor' on proxy: trap returned descriptor incompatible with the target"));
        }
        if rd.configurable == Some(false) {
            match &target_desc {
                None => return Err(self.type_error("'getOwnPropertyDescriptor' on proxy: trap reported non-configurability for a non-existent property")),
                Some(td) if td.configurable == Some(true) => return Err(self.type_error("'getOwnPropertyDescriptor' on proxy: trap reported non-configurability for a configurable property")),
                Some(td) => {
                    if rd.writable == Some(false) && td.writable == Some(true) {
                        return Err(self.type_error("'getOwnPropertyDescriptor' on proxy: trap reported non-writable for a writable property"));
                    }
                }
            }
        }
        Ok(Some(rd))
    }

    pub(crate) fn proxy_define_own_property(
        &mut self,
        p: ObjRef,
        key: PropertyKey,
        desc: PropertyDescriptor,
    ) -> JsResult<bool> {
        let (t, h) = self.proxy_parts(p)?;
        let trap = self.trap(h, "defineProperty")?;
        if trap.is_undefined() {
            return self.define_own_property(t, key, desc);
        }
        let dobj = self.from_property_descriptor(&desc);
        let r = self.call(
            &trap,
            Value::Object(h),
            &[Value::Object(t), key.to_value(), dobj],
        )?;
        if !self.truthy(&r) {
            return Ok(false);
        }
        let target_desc = self.get_own_property(t, &key)?;
        let ext = self.is_extensible(t)?;
        let setting_nc = desc.configurable == Some(false);
        match target_desc {
            None => {
                if !ext {
                    return Err(self.type_error("'defineProperty' on proxy: trap returned truish for adding a property to a non-extensible target"));
                }
                if setting_nc {
                    return Err(self.type_error("'defineProperty' on proxy: trap returned truish for defining a non-configurable property which does not exist on the target"));
                }
            }
            Some(td) => {
                if !is_compatible(ext, &desc, Some(&td)) {
                    return Err(self.type_error("'defineProperty' on proxy: trap returned truish for an incompatible descriptor"));
                }
                if setting_nc && td.configurable == Some(true) {
                    return Err(self.type_error("'defineProperty' on proxy: trap returned truish for a non-configurable descriptor of a configurable property"));
                }
                if td.is_data()
                    && td.configurable == Some(false)
                    && td.writable == Some(true)
                    && desc.writable == Some(false)
                {
                    return Err(self.type_error("'defineProperty' on proxy: trap returned truish for making a writable non-configurable property non-writable"));
                }
            }
        }
        Ok(true)
    }

    pub(crate) fn proxy_has(&mut self, p: ObjRef, key: &PropertyKey) -> JsResult<bool> {
        let (t, h) = self.proxy_parts(p)?;
        let trap = self.trap(h, "has")?;
        if trap.is_undefined() {
            return self.has_property(t, key);
        }
        let r = self.call(&trap, Value::Object(h), &[Value::Object(t), key.to_value()])?;
        let b = self.truthy(&r);
        if !b && let Some(td) = self.get_own_property(t, key)? {
            if td.configurable == Some(false) {
                return Err(self.type_error(
                    "'has' on proxy: trap returned falsish for a non-configurable property",
                ));
            }
            if !self.is_extensible(t)? {
                return Err(self.type_error("'has' on proxy: trap returned falsish for a property of a non-extensible target"));
            }
        }
        Ok(b)
    }

    pub(crate) fn proxy_get(
        &mut self,
        p: ObjRef,
        key: &PropertyKey,
        receiver: &Value,
    ) -> JsResult<Value> {
        let (t, h) = self.proxy_parts(p)?;
        let trap = self.trap(h, "get")?;
        if trap.is_undefined() {
            return self.get(t, key, receiver);
        }
        let v = self.call(
            &trap,
            Value::Object(h),
            &[Value::Object(t), key.to_value(), receiver.clone()],
        )?;
        if !self.proxy_get_check_needed(t, key) {
            return Ok(v);
        }
        if let Some(td) = self.get_own_property(t, key)?
            && td.configurable == Some(false)
        {
            if td.is_data()
                && td.writable == Some(false)
                && !same_value(&v, td.value.as_ref().unwrap_or(&Value::Undefined))
            {
                return Err(self.type_error("'get' on proxy: property is a read-only and non-configurable data property but the trap did not return its actual value"));
            }
            if td.is_accessor()
                && td.get.as_ref().is_none_or(Value::is_undefined)
                && !v.is_undefined()
            {
                return Err(self.type_error("'get' on proxy: property is a non-configurable accessor without a getter but the trap did not return undefined"));
            }
        }
        Ok(v)
    }

    pub(crate) fn proxy_set(
        &mut self,
        p: ObjRef,
        key: PropertyKey,
        v: Value,
        receiver: &Value,
    ) -> JsResult<bool> {
        let (t, h) = self.proxy_parts(p)?;
        let trap = self.trap(h, "set")?;
        if trap.is_undefined() {
            return self.set(t, key, v, receiver);
        }
        let r = self.call(
            &trap,
            Value::Object(h),
            &[
                Value::Object(t),
                key.to_value(),
                v.clone(),
                receiver.clone(),
            ],
        )?;
        if !self.truthy(&r) {
            return Ok(false);
        }
        if let Some(td) = self.get_own_property(t, &key)?
            && td.configurable == Some(false)
        {
            if td.is_data()
                && td.writable == Some(false)
                && !same_value(&v, td.value.as_ref().unwrap_or(&Value::Undefined))
            {
                return Err(self.type_error("'set' on proxy: trap returned truish for a read-only non-configurable property with a different value"));
            }
            if td.is_accessor() && td.set.as_ref().is_none_or(Value::is_undefined) {
                return Err(self.type_error("'set' on proxy: trap returned truish for a non-configurable accessor without a setter"));
            }
        }
        Ok(true)
    }

    pub(crate) fn proxy_delete(&mut self, p: ObjRef, key: &PropertyKey) -> JsResult<bool> {
        let (t, h) = self.proxy_parts(p)?;
        let trap = self.trap(h, "deleteProperty")?;
        if trap.is_undefined() {
            return self.delete(t, key);
        }
        let r = self.call(&trap, Value::Object(h), &[Value::Object(t), key.to_value()])?;
        if !self.truthy(&r) {
            return Ok(false);
        }
        if let Some(td) = self.get_own_property(t, key)? {
            if td.configurable == Some(false) {
                return Err(self.type_error("'deleteProperty' on proxy: trap returned truish for a non-configurable property"));
            }
            if !self.is_extensible(t)? {
                return Err(self.type_error("'deleteProperty' on proxy: trap returned truish for a property of a non-extensible target"));
            }
        }
        Ok(true)
    }

    pub(crate) fn proxy_own_keys(&mut self, p: ObjRef) -> JsResult<Vec<PropertyKey>> {
        let (t, h) = self.proxy_parts(p)?;
        let trap = self.trap(h, "ownKeys")?;
        if trap.is_undefined() {
            return self.own_property_keys(t);
        }
        let r = self.call(&trap, Value::Object(h), &[Value::Object(t)])?;
        let Value::Object(ro) = r else {
            return Err(self.type_error("CreateListFromArrayLike called on non-object"));
        };
        let len = self.length_of_array_like(ro)?;
        let mut keys: Vec<PropertyKey> = Vec::new();
        for i in 0..len {
            let v = self.get(ro, &PropertyKey::from_u64(i as u64), &r)?;
            let k = match v {
                Value::String(s) => PropertyKey::from_str_value(s),
                Value::Symbol(s) => PropertyKey::Symbol(s),
                _ => {
                    return Err(self.type_error(
                        "'ownKeys' on proxy: trap result elements must be strings or symbols",
                    ));
                }
            };
            if keys.contains(&k) {
                return Err(self.type_error("'ownKeys' on proxy: trap returned duplicate entries"));
            }
            keys.push(k);
        }
        let ext = self.is_extensible(t)?;
        let tkeys = self.own_property_keys(t)?;
        let mut configurable = Vec::new();
        let mut nonconfigurable = Vec::new();
        for k in tkeys {
            match self.get_own_property(t, &k)? {
                Some(d) if d.configurable == Some(false) => nonconfigurable.push(k),
                _ => configurable.push(k),
            }
        }
        if ext && nonconfigurable.is_empty() {
            return Ok(keys);
        }
        let mut unchecked = keys.clone();
        for k in &nonconfigurable {
            match unchecked.iter().position(|x| x == k) {
                Some(i) => {
                    unchecked.remove(i);
                }
                None => {
                    return Err(self.type_error(
                        "'ownKeys' on proxy: trap result did not include a non-configurable key",
                    ));
                }
            }
        }
        if ext {
            return Ok(keys);
        }
        for k in &configurable {
            match unchecked.iter().position(|x| x == k) {
                Some(i) => {
                    unchecked.remove(i);
                }
                None => return Err(self.type_error("'ownKeys' on proxy: trap result did not include all keys of a non-extensible target")),
            }
        }
        if !unchecked.is_empty() {
            return Err(self.type_error(
                "'ownKeys' on proxy: trap returned extra keys for a non-extensible target",
            ));
        }
        Ok(keys)
    }

    pub(crate) fn proxy_call(&mut self, p: ObjRef, this: Value, args: &[Value]) -> JsResult<Value> {
        let (t, h) = self.proxy_parts(p)?;
        let trap = self.trap(h, "apply")?;
        if trap.is_undefined() {
            return self.call(&Value::Object(t), this, args);
        }
        let arr = self.new_array(args.to_vec());
        self.call(
            &trap,
            Value::Object(h),
            &[Value::Object(t), this, Value::Object(arr)],
        )
    }

    pub(crate) fn proxy_construct(
        &mut self,
        p: ObjRef,
        args: &[Value],
        nt: ObjRef,
    ) -> JsResult<Value> {
        let (t, h) = self.proxy_parts(p)?;
        let trap = self.trap(h, "construct")?;
        if trap.is_undefined() {
            return self.construct(&Value::Object(t), args, Some(nt));
        }
        let arr = self.new_array(args.to_vec());
        let r = self.call(
            &trap,
            Value::Object(h),
            &[Value::Object(t), Value::Object(arr), Value::Object(nt)],
        )?;
        if !r.is_object() {
            return Err(self.type_error("'construct' on proxy: trap returned non-object"));
        }
        Ok(r)
    }

    /// LengthOfArrayLike.
    pub fn length_of_array_like(&mut self, o: ObjRef) -> JsResult<usize> {
        if let ObjectKind::Array { length, .. } = self.obj_for_kind(o).kind {
            return Ok(length as usize);
        }
        let key = self.keys.length.clone();
        let v = self.get(o, &key, &Value::Object(o))?;
        Ok(self.to_length(&v)? as usize)
    }
}
