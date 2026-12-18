//! Array objects ([§23.1](https://tc39.es/ecma262/#sec-array-objects)).
//!
//! All prototype methods are generic: they operate on any object through
//! its internal methods (so they work on array-likes and proxies) and use
//! `f64` indices so lengths up to 2^53 - 1 are handled.

use oxide_js_vm::conv::{same_value_zero, strict_equals};
use oxide_js_vm::shape::attrs;
use oxide_js_vm::{CallCtx, JsResult, JsStr, ObjRef, ObjectKind, PropertyKey, Throw, Value, Vm};

use crate::iterator::create_array_iterator;
use crate::util::{make_ctor, relative_index, species_getter};

/// 2^53 - 1.
pub(crate) const MAX_SAFE: f64 = 9007199254740991.0;
/// 2^32 - 1.
const MAX_ARRAY_LEN: f64 = 4294967295.0;

type R = JsResult<Value>;

pub(crate) fn init(vm: &mut Vm) {
    let op = vm.intrinsics().object_prototype;
    let proto = vm.new_object_with(
        Some(op),
        ObjectKind::Array {
            length: 0,
            length_writable: true,
        },
    );
    vm.intrinsics_mut().array_prototype = proto;
    let ctor = make_ctor(vm, "Array", 1, array_ctor, proto);
    vm.intrinsics_mut().array = ctor;
    vm.intrinsics_mut().extra.insert("Array", ctor);
    vm.define_method(ctor, "from", 1, array_from);
    let is_array = vm.define_method(ctor, "isArray", 1, |vm, c| {
        Ok(Value::Bool(crate::object::is_array(vm, &c.arg(0))?))
    });
    vm.set_native_special(
        is_array,
        oxide_js_vm::object::NativeSpecial::Pure(oxide_js_vm::object::PureNative::ArrayIsArray),
    );
    vm.define_method(ctor, "of", 0, array_of);
    species_getter(vm, ctor);
    // Guards of the fast paths (see `species_is_array`).
    vm.guard_install(
        oxide_js_vm::guard::ARRAY_PROTO,
        proto,
        vec![PropertyKey::from_static("constructor")],
        Vec::new(),
    );
    let species = vec![PropertyKey::Symbol(vm.symbols.species.clone())];
    vm.guard_install(oxide_js_vm::guard::ARRAY_CTOR, ctor, species, Vec::new());

    let methods: &[(&str, u32, oxide_js_vm::NativeFn)] = &[
        ("at", 1, at),
        ("concat", 1, concat),
        ("copyWithin", 2, copy_within),
        ("entries", 0, entries),
        ("every", 1, every),
        ("fill", 1, fill),
        ("filter", 1, filter),
        ("find", 1, find),
        ("findIndex", 1, find_index),
        ("findLast", 1, find_last),
        ("findLastIndex", 1, find_last_index),
        ("flat", 0, flat),
        ("flatMap", 1, flat_map),
        ("forEach", 1, for_each),
        ("includes", 1, includes),
        ("indexOf", 1, index_of),
        ("join", 1, join),
        ("keys", 0, keys),
        ("lastIndexOf", 1, last_index_of),
        ("map", 1, map),
        ("pop", 0, pop),
        ("push", 1, push),
        ("reduce", 1, reduce),
        ("reduceRight", 1, reduce_right),
        ("reverse", 0, reverse),
        ("shift", 0, shift),
        ("slice", 2, slice),
        ("some", 1, some),
        ("sort", 1, sort),
        ("splice", 2, splice),
        ("toLocaleString", 0, to_locale_string),
        ("toReversed", 0, to_reversed),
        ("toSorted", 1, to_sorted),
        ("toSpliced", 2, to_spliced),
        ("unshift", 1, unshift),
        ("with", 2, with),
    ];
    for &(name, len, f) in methods {
        vm.define_method(proto, name, len, f);
    }
    let ts = vm.define_method(proto, "toString", 0, to_string);
    vm.intrinsics_mut()
        .extra
        .insert("Array.prototype.toString", ts);
    let values = vm.define_method(proto, "values", 0, values);
    vm.intrinsics_mut().array_proto_values = values;
    let it = PropertyKey::Symbol(vm.symbols.iterator.clone());
    vm.define_value(proto, it, Value::Object(values), attrs::WC);

    // §23.1.3.41 Array.prototype [ @@unscopables ]
    let un = vm.new_object_with(None, ObjectKind::Ordinary);
    for name in [
        "at",
        "copyWithin",
        "entries",
        "fill",
        "find",
        "findIndex",
        "findLast",
        "findLastIndex",
        "flat",
        "flatMap",
        "includes",
        "keys",
        "toReversed",
        "toSorted",
        "toSpliced",
        "values",
    ] {
        vm.define_value(un, name, Value::Bool(true), attrs::WEC);
    }
    let uk = PropertyKey::Symbol(vm.symbols.unscopables.clone());
    vm.define_value(proto, uk, Value::Object(un), attrs::CONFIGURABLE);
}

// ------------------------------------------------------------------ helpers

#[inline]
pub(crate) fn key(i: f64) -> PropertyKey {
    PropertyKey::from_u64(i as u64)
}

#[inline]
fn num(n: f64) -> Value {
    Value::Number(n)
}

/// LengthOfArrayLike as an f64.
pub(crate) fn len_of(vm: &mut Vm, o: ObjRef) -> JsResult<f64> {
    if let ObjectKind::Array { length, .. } = vm.obj_for_kind(o).kind {
        return Ok(f64::from(length));
    }
    let v = vm.get(o, &PropertyKey::from_static("length"), &Value::Object(o))?;
    vm.to_length(&v)
}

/// Element `i` of an ordinary object or array with dense storage, when it
/// is present (so `[[Get]]` / `[[HasProperty]]` cannot reach a getter or
/// the prototype chain).
fn dense_elem(vm: &Vm, o: ObjRef, i: f64) -> Option<Value> {
    let ob = vm.obj(o);
    if !matches!(ob.kind, ObjectKind::Array { .. } | ObjectKind::Ordinary) {
        return None;
    }
    let d = ob.props.dense()?;
    let idx = i as usize;
    if idx as f64 != i {
        return None;
    }
    match d.get(idx)? {
        &oxide_js_vm::value::RawValue::Empty => None,
        v => Some(vm.val(v)),
    }
}

/// Get(O, ToString(i)), rooting the result.
pub(crate) fn get_i(vm: &mut Vm, o: ObjRef, i: f64) -> R {
    let v = match dense_elem(vm, o, i) {
        Some(v) => v,
        None => vm.get(o, &key(i), &Value::Object(o))?,
    };
    vm.root(&v);
    Ok(v)
}

fn has_i(vm: &mut Vm, o: ObjRef, i: f64) -> JsResult<bool> {
    if dense_elem(vm, o, i).is_some() {
        return Ok(true);
    }
    vm.has_property(o, &key(i))
}

fn set_i(vm: &mut Vm, o: ObjRef, i: f64, v: Value) -> JsResult<()> {
    vm.set_prop(o, key(i), v, true)
}

/// CreateDataPropertyOrThrow(O, ToString(i), v), in place on an Array with
/// dense elements where that is equivalent (`Vm::create_dense_element`).
fn create_i(vm: &mut Vm, o: ObjRef, i: f64, v: Value) -> JsResult<()> {
    if (0.0..4294967295.0).contains(&i)
        && i.fract() == 0.0
        && vm.create_dense_element(o, i as u32, &v)
    {
        return Ok(());
    }
    vm.create_data_property_or_throw(o, key(i), v)
}

/// The first present element at or after `k` (below `len`) and its value
/// (rooted): [`next_present`] then [`get_i`], with a dense element answered
/// by one lookup.
fn next_elem(vm: &mut Vm, o: ObjRef, k: f64, len: f64) -> JsResult<Option<(f64, Value)>> {
    if k < len
        && let Some(v) = dense_elem(vm, o, k)
    {
        vm.root(&v);
        return Ok(Some((k, v)));
    }
    let Some(k) = next_present(vm, o, k, len)? else {
        return Ok(None);
    };
    Ok(Some((k, get_i(vm, o, k)?)))
}

/// DeletePropertyOrThrow.
fn del_i(vm: &mut Vm, o: ObjRef, i: f64) -> JsResult<()> {
    let k = key(i);
    if !vm.delete(o, &k)? {
        return Err(vm.type_error(&format!("Cannot delete property '{}'", k.to_js_string())));
    }
    Ok(())
}

fn set_len(vm: &mut Vm, o: ObjRef, len: f64) -> JsResult<()> {
    vm.set_prop(o, "length", num(len), true)
}

fn callback(vm: &mut Vm, c: &CallCtx<'_>, method: &str) -> JsResult<Value> {
    let f = c.arg(0);
    if !vm.is_callable(&f) {
        return Err(vm.type_error(&format!(
            "Array.prototype.{method}: callback is not a function"
        )));
    }
    Ok(f)
}

/// ArrayCreate(length, proto = %Array.prototype%) ([§10.4.2.2](https://tc39.es/ecma262/#sec-arraycreate)).
pub(crate) fn array_create(vm: &mut Vm, len: f64, proto: Option<ObjRef>) -> JsResult<ObjRef> {
    if len > MAX_ARRAY_LEN {
        return Err(vm.range_error("Invalid array length"));
    }
    let a = vm.new_array(Vec::new());
    if let Some(p) = proto {
        vm.set_proto_raw(a, Some(p));
    }
    if let ObjectKind::Array { length, .. } = &mut vm.obj_mut(a).kind {
        *length = len as u32;
    }
    Ok(a)
}

/// ArraySpeciesCreate ([§10.4.2.3](https://tc39.es/ecma262/#sec-arrayspeciescreate)).
fn array_species_create(vm: &mut Vm, original: ObjRef, len: f64) -> JsResult<ObjRef> {
    // The constructor and @@species lookups would find %Array% of the
    // current realm without running JavaScript: Construct(%Array%, [len])
    // is ArrayCreate(len) with the same RangeError.
    if species_is_array(vm, original) {
        return array_create(vm, len, None);
    }
    if !crate::object::is_array(vm, &Value::Object(original))? {
        return array_create(vm, len, None);
    }
    let mut c = vm.get(
        original,
        &PropertyKey::from_static("constructor"),
        &Value::Object(original),
    )?;
    vm.root(&c);
    if vm.is_constructor(&c)
        && let Value::Object(co) = c
    {
        let realm_c = vm.get_function_realm(co)?;
        if realm_c != vm.realm && vm.realms[realm_c as usize].intrinsics.array == co {
            c = Value::Undefined;
        }
    }
    if let Value::Object(co) = c {
        let sk = PropertyKey::Symbol(vm.symbols.species.clone());
        c = vm.get(co, &sk, &c)?;
        vm.root(&c);
        if matches!(c, Value::Null) {
            c = Value::Undefined;
        }
    }
    if c.is_undefined() {
        return array_create(vm, len, None);
    }
    if !vm.is_constructor(&c) {
        return Err(vm.type_error("Array species is not a constructor"));
    }
    let r = vm.construct(&c, &[num(len)], None)?;
    match r {
        Value::Object(o) => Ok(o),
        _ => Err(vm.type_error("Array species constructor returned a non-object")),
    }
}

/// Construct(C, args) if C is a constructor, else ArrayCreate(len).
fn construct_or_array(vm: &mut Vm, c: &Value, args: &[Value], len: f64) -> JsResult<ObjRef> {
    if vm.is_constructor(c) {
        match vm.construct(c, args, None)? {
            Value::Object(o) => Ok(o),
            _ => Err(vm.type_error("constructor returned a non-object")),
        }
    } else {
        array_create(vm, len, None)
    }
}

/// Runs `f`; on a throw completion closes the iterator quietly and
/// rethrows (IfAbruptCloseIterator).
fn close_on_err<T>(vm: &mut Vm, it: &Value, r: JsResult<T>) -> JsResult<T> {
    match r {
        Ok(v) => Ok(v),
        Err(Throw::Value(e)) => {
            // Keep the exception alive while `return` runs.
            vm.root(&e);
            vm.iterator_close_quiet(it).map_err(Throw::Halt)?;
            Err(Throw::Value(e))
        }
        Err(h) => Err(h),
    }
}

// --------------------------------------------------------------- constructor

/// Array ( ...values ) ([§23.1.1.1](https://tc39.es/ecma262/#sec-array)).
fn array_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let nt = c.new_target.unwrap_or(c.callee);
    // NewTarget is %Array% of the current realm: its `prototype` is a
    // non-writable, non-configurable data property, so
    // GetPrototypeFromConstructor is %Array.prototype% without a lookup,
    // and the new Array's `length` and elements can be made directly (an
    // ArrayCreate'd Array is extensible with a writable `length`, so the
    // spec's Set and CreateDataProperty calls cannot fail or run code).
    if nt == vm.intrinsics().array {
        return match c.args {
            [Value::Number(n)] => {
                let n = *n;
                let l = oxide_js_vm::conv::f64_to_uint32(n);
                if f64::from(l) != n {
                    return Err(vm.range_error("Invalid array length"));
                }
                Ok(Value::Object(array_create(vm, f64::from(l), None)?))
            }
            args => Ok(Value::Object(vm.new_array_from_slice(args))),
        };
    }
    let proto = vm.get_prototype_from_constructor(nt, |i| i.array_prototype)?;
    if c.args.len() == 1 {
        let a = array_create(vm, 0.0, Some(proto))?;
        if let Value::Number(n) = c.arg(0) {
            let l = oxide_js_vm::conv::f64_to_uint32(n);
            if f64::from(l) != n {
                return Err(vm.range_error("Invalid array length"));
            }
            vm.set_prop(a, "length", Value::Number(f64::from(l)), true)?;
        } else {
            vm.create_data_property_or_throw(a, PropertyKey::Index(0), c.arg(0))?;
        }
        return Ok(Value::Object(a));
    }
    let a = array_create(vm, 0.0, Some(proto))?;
    for (i, v) in c.args.iter().enumerate() {
        vm.create_data_property_or_throw(a, PropertyKey::Index(i as u32), v.clone())?;
    }
    Ok(Value::Object(a))
}

/// Array.from ( items [ , mapfn [ , thisArg ] ] ) ([§23.1.2.1](https://tc39.es/ecma262/#sec-array.from)).
fn array_from(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let ctor = c.this.clone();
    let items = c.arg(0);
    let mapfn = c.arg(1);
    let this_arg = c.arg(2);
    let mapping = !mapfn.is_undefined();
    if mapping && !vm.is_callable(&mapfn) {
        return Err(vm.type_error("Array.from: mapper is not a function"));
    }
    let ik = PropertyKey::Symbol(vm.symbols.iterator.clone());
    let using = vm.get_method(&items, &ik)?;
    if !using.is_undefined() {
        let a = construct_or_array(vm, &ctor, &[], 0.0)?;
        let (it, next) = vm.get_iterator_from_method(&items, &using)?;
        vm.root(&it);
        vm.root(&next);
        let mut k = 0.0;
        loop {
            if k >= MAX_SAFE {
                let e = Err(vm.type_error("Array.from: too many elements"));
                return close_on_err(vm, &it, e);
            }
            let Some(v) = vm.iterator_step_value(&it, &next)? else {
                set_len(vm, a, k)?;
                return Ok(Value::Object(a));
            };
            vm.root(&v);
            let v = if mapping {
                let r = vm.call(&mapfn, this_arg.clone(), &[v, num(k)]);
                close_on_err(vm, &it, r)?
            } else {
                v
            };
            let r = create_i(vm, a, k, v);
            close_on_err(vm, &it, r)?;
            k += 1.0;
        }
    }
    let al = vm.to_object(&items)?;
    let len = len_of(vm, al)?;
    let a = construct_or_array(vm, &ctor, &[num(len)], len)?;
    let mut k = 0.0;
    while k < len {
        vm.tick(1)?;
        let v = get_i(vm, al, k)?;
        let v = if mapping {
            vm.call(&mapfn, this_arg.clone(), &[v, num(k)])?
        } else {
            v
        };
        create_i(vm, a, k, v)?;
        k += 1.0;
    }
    set_len(vm, a, len)?;
    Ok(Value::Object(a))
}

/// Array.of ( ...items ) ([§23.1.2.4](https://tc39.es/ecma262/#sec-array.of)).
fn array_of(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let len = c.args.len() as f64;
    let a = construct_or_array(vm, &c.this, &[num(len)], len)?;
    for (i, v) in c.args.iter().enumerate() {
        create_i(vm, a, i as f64, v.clone())?;
    }
    set_len(vm, a, len)?;
    Ok(Value::Object(a))
}

// ------------------------------------------------------------ prototype

/// §23.1.3.1 Array.prototype.at
fn at(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let rel = vm.to_integer_or_infinity(&c.arg(0))?;
    let k = if rel >= 0.0 { rel } else { len + rel };
    if k < 0.0 || k >= len {
        return Ok(Value::Undefined);
    }
    get_i(vm, o, k)
}

/// IsConcatSpreadable ([§23.1.3.2.1](https://tc39.es/ecma262/#sec-isconcatspreadable)).
fn is_concat_spreadable(vm: &mut Vm, v: &Value) -> JsResult<bool> {
    let Value::Object(o) = v else {
        return Ok(false);
    };
    let sk = PropertyKey::Symbol(vm.symbols.is_concat_spreadable.clone());
    let s = vm.get(*o, &sk, v)?;
    if !s.is_undefined() {
        return Ok(s.to_boolean());
    }
    crate::object::is_array(vm, v)
}

/// Whether ArraySpeciesCreate(`o`, n) would make an ordinary Array of
/// the current realm without running JavaScript: `o` is an Array whose
/// prototype is the current realm's %Array.prototype%, it has no own
/// `constructor`, and %Array.prototype%.constructor and %Array%[@@species]
/// are the original ones (the realm's property guards). Looking these up
/// then has no observable effect.
fn species_is_array(vm: &mut Vm, o: ObjRef) -> bool {
    let ob = vm.obj_for_kind(o);
    if !matches!(ob.kind, ObjectKind::Array { .. }) {
        return false;
    }
    let ob = vm.obj(o);
    if ob.proto() != Some(vm.intrinsics().array_prototype) {
        return false;
    }
    // An Array without named properties (layout 0, the empty one) has no
    // own `constructor`; others are looked up.
    let no_named = ob.props.shape().is_some_and(|s| vm.shapes.layout(s) == 0);
    if !no_named
        && vm
            .ordinary_get_own(o, &PropertyKey::from_static("constructor"))
            .is_some()
    {
        return false;
    }
    vm.guard_intact(oxide_js_vm::guard::ARRAY_PROTO)
        && vm.guard_intact(oxide_js_vm::guard::ARRAY_CTOR)
}

/// Whether no object on the prototype chain of `o`, `o` included, has an
/// own @@isConcatSpreadable property, and all of them are ordinary objects
/// or Arrays (so that looking the property up is unobservable and finds
/// nothing). `false` when unsure. `checked` holds objects already found
/// so (with their chains): the walk stops at one of them, and the objects
/// walked are added.
fn no_spreadable_key(vm: &Vm, o: ObjRef, checked: &mut Vec<ObjRef>) -> bool {
    let sk = PropertyKey::Symbol(vm.symbols.is_concat_spreadable.clone());
    let mark = checked.len();
    let mut cur = Some(o);
    let mut depth = 0;
    while let Some(c) = cur {
        if checked[..mark].contains(&c) {
            break;
        }
        depth += 1;
        if depth > 100
            || !matches!(
                vm.obj_for_kind(c).kind,
                ObjectKind::Ordinary | ObjectKind::Array { .. }
            )
            || vm.ordinary_get_own(c, &sk).is_some()
        {
            checked.truncate(mark);
            return false;
        }
        checked.push(c);
        cur = vm.obj(c).proto();
    }
    true
}

/// Most holes [`concat_fast`] writes between two parts.
const CONCAT_MAX_GAP: usize = 1 << 16;

/// Array.prototype.concat when none of its steps can be observed: the
/// result is an ordinary Array of the current realm ([`species_is_array`]),
/// every argument (and `this`) is a primitive, an ordinary object or an
/// Array with no @@isConcatSpreadable anywhere on its chain, and every
/// Array has dense elements whose holes (and the positions up to its
/// `length` past them) are absent on its whole chain
/// ([`no_proto_elements`]), so the spec's HasProperty skips them. The
/// spec's Get and CreateDataProperty steps are then copies of the dense
/// elements, holes included. `None` (nothing done) otherwise.
fn concat_fast(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Option<Value>> {
    use oxide_js_vm::ArrayPart;
    let Value::Object(o) = c.this else {
        return Ok(None);
    };
    if !species_is_array(vm, o) {
        return Ok(None);
    }
    let mut parts: Vec<ArrayPart<'_>> = Vec::with_capacity(c.args.len() + 1);
    let mut checked: Vec<ObjRef> = Vec::new();
    // Total length so far, and holes past the last part's dense elements.
    let mut n: u64 = 0;
    let mut gap: usize = 0;
    for e in std::iter::once(&c.this).chain(c.args.iter()) {
        let spread = match e {
            Value::Object(eo) => {
                if !no_spreadable_key(vm, *eo, &mut checked) {
                    return Ok(None);
                }
                matches!(vm.obj_for_kind(*eo).kind, ObjectKind::Array { .. }).then_some(*eo)
            }
            _ => None,
        };
        let Some(eo) = spread else {
            if gap > CONCAT_MAX_GAP {
                return Ok(None);
            }
            if gap > 0 {
                parts.push(ArrayPart::Holes(gap));
                gap = 0;
            }
            parts.push(ArrayPart::Value(e));
            n += 1;
            continue;
        };
        let (length, dl, holes) = {
            let ob = vm.obj(eo);
            let ObjectKind::Array { length, .. } = ob.kind else {
                return Ok(None);
            };
            let Some(d) = ob.props.dense() else {
                return Ok(None);
            };
            let dl = d.len().min(length as usize);
            let holes = dl < length as usize
                || d[..dl]
                    .iter()
                    .any(|r| matches!(r, &oxide_js_vm::RawValue::Empty));
            (length, dl, holes)
        };
        if holes && !no_proto_elements(vm, eo) {
            return Ok(None);
        }
        if length == 0 {
            continue;
        }
        if gap > CONCAT_MAX_GAP {
            return Ok(None);
        }
        if gap > 0 {
            parts.push(ArrayPart::Holes(gap));
        }
        parts.push(ArrayPart::Dense(eo, 0..dl));
        gap = length as usize - dl;
        n += u64::from(length);
        if n as f64 >= MAX_ARRAY_LEN {
            return Ok(None);
        }
    }
    if n as f64 >= MAX_ARRAY_LEN {
        return Ok(None);
    }
    let Some(a) = vm.new_array_from_parts(&parts, n as u32) else {
        return Ok(None);
    };
    vm.tick(n)?;
    Ok(Some(Value::Object(a)))
}

/// §23.1.3.2 Array.prototype.concat
fn concat(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    if let Some(v) = concat_fast(vm, c)? {
        return Ok(v);
    }
    let o = vm.to_object(&c.this)?;
    let a = array_species_create(vm, o, 0.0)?;
    let mut n = 0.0;
    let mut items = Vec::with_capacity(c.args.len() + 1);
    items.push(Value::Object(o));
    items.extend(c.args.iter().cloned());
    for e in items {
        if is_concat_spreadable(vm, &e)? {
            let Value::Object(eo) = e else { unreachable!() };
            let len = len_of(vm, eo)?;
            if n + len > MAX_SAFE {
                return Err(vm.type_error("Array.prototype.concat: result too long"));
            }
            let base = n;
            let mut k = 0.0;
            while k < len {
                vm.tick(1)?;
                let Some(nk) = next_present(vm, eo, k, len)? else {
                    break;
                };
                k = nk;
                let v = get_i(vm, eo, k)?;
                create_i(vm, a, base + k, v)?;
                k += 1.0;
            }
            n = base + len;
        } else {
            if n >= MAX_SAFE {
                return Err(vm.type_error("Array.prototype.concat: result too long"));
            }
            create_i(vm, a, n, e)?;
            n += 1.0;
        }
    }
    set_len(vm, a, n)?;
    Ok(Value::Object(a))
}

/// Whether `o` and its prototype chain consist only of ordinary objects
/// and arrays (no proxies or exotic index handling), so that scanning for
/// present indices by inspecting own keys is unobservable.
/// Runs `f` on the elements of `o` if it is a plain dense array: extensible,
/// with a writable `length` equal to the length of its dense storage, and
/// no indexed properties on its prototype chain. Holes (`Value::Empty`)
/// are then truly absent, so moving, removing or appending elements in the
/// vector is equivalent to the generic `[[Get]]` / `[[Set]]` /
/// `[[Delete]]` sequence. The array's `length` is updated to the vector's
/// length afterwards.
fn with_packed<T>(
    vm: &mut Vm,
    o: ObjRef,
    f: impl FnOnce(&mut oxide_js_vm::DenseElems<'_>) -> T,
) -> Option<T> {
    if !no_proto_elements(vm, o) {
        return None;
    }
    vm.with_packed_array(o, f)
}

/// Whether no object on `o`'s prototype chain can have indexed properties
/// (ordinary objects and arrays without elements).
fn no_proto_elements(vm: &Vm, o: ObjRef) -> bool {
    let mut cur = vm.obj(o).proto();
    let mut depth = 0;
    while let Some(c) = cur {
        depth += 1;
        let ob = vm.obj(c);
        if depth > 100
            || !matches!(ob.kind, ObjectKind::Ordinary | ObjectKind::Array { .. })
            || !ob.props.dense().is_some_and(Vec::is_empty)
        {
            return false;
        }
        cur = ob.proto();
    }
    true
}

fn plain_chain(vm: &Vm, o: ObjRef) -> bool {
    let mut cur = Some(o);
    let mut depth = 0;
    while let Some(c) = cur {
        depth += 1;
        if depth > 1000 {
            return false;
        }
        match &vm.obj_for_kind(c).kind {
            ObjectKind::Ordinary
            | ObjectKind::Array { .. }
            | ObjectKind::Error(_)
            | ObjectKind::Native(_) => {}
            ObjectKind::Function(_) => {}
            _ => return false,
        }
        cur = vm.obj(c).proto();
    }
    true
}

/// For sparse scans: the first index `>= k` and `< len` for which
/// HasProperty is true, or `None`. Equivalent to calling HasProperty for
/// each index in order; on plain objects (where that is unobservable) runs
/// of holes are skipped by inspecting the own keys of the chain.
fn next_present(vm: &mut Vm, o: ObjRef, k: f64, len: f64) -> JsResult<Option<f64>> {
    skip_absent(vm, o, k, len)
}

fn skip_absent(vm: &mut Vm, o: ObjRef, k: f64, len: f64) -> JsResult<Option<f64>> {
    if k >= len {
        return Ok(None);
    }
    if dense_elem(vm, o, k).is_some() {
        return Ok(Some(k));
    }
    // Small ranges / observable chains: linear scan using HasProperty.
    if len - k < 10_000.0 || !plain_chain(vm, o) || vm.has_property(o, &key(k))? {
        let mut i = k;
        while i < len {
            if has_i(vm, o, i)? {
                return Ok(Some(i));
            }
            i += 1.0;
            vm.tick(1)?;
        }
        return Ok(None);
    }
    let mut best: Option<f64> = None;
    let mut cur = Some(o);
    while let Some(c) = cur {
        for pk in vm.ordinary_own_keys(c) {
            let idx = match &pk {
                PropertyKey::Index(i) => f64::from(*i),
                PropertyKey::String(s) => {
                    let st = s.to_rust_string();
                    match st.parse::<u64>() {
                        Ok(v) if v.to_string() == st => v as f64,
                        _ => continue,
                    }
                }
                PropertyKey::Symbol(_) => continue,
            };
            if idx >= k && idx < len && best.is_none_or(|b| idx < b) {
                best = Some(idx);
            }
        }
        cur = vm.obj(c).proto();
    }
    Ok(best)
}

/// Like [`skip_absent`] but scanning downwards: the largest present index
/// `<= k`, or `None`.
fn prev_present(vm: &mut Vm, o: ObjRef, k: f64) -> JsResult<Option<f64>> {
    if k < 0.0 {
        return Ok(None);
    }
    if k < 10_000.0 || !plain_chain(vm, o) || vm.has_property(o, &key(k))? {
        let mut i = k;
        while i >= 0.0 {
            if vm.has_property(o, &key(i))? {
                return Ok(Some(i));
            }
            i -= 1.0;
            vm.tick(1)?;
        }
        return Ok(None);
    }
    let mut best: Option<f64> = None;
    let mut cur = Some(o);
    while let Some(c) = cur {
        for pk in vm.ordinary_own_keys(c) {
            let idx = match &pk {
                PropertyKey::Index(i) => f64::from(*i),
                PropertyKey::String(s) => {
                    let st = s.to_rust_string();
                    match st.parse::<u64>() {
                        Ok(v) if v.to_string() == st => v as f64,
                        _ => continue,
                    }
                }
                PropertyKey::Symbol(_) => continue,
            };
            if idx <= k && best.is_none_or(|b| idx > b) {
                best = Some(idx);
            }
        }
        cur = vm.obj(c).proto();
    }
    Ok(best)
}

/// §23.1.3.4 Array.prototype.copyWithin
fn copy_within(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let mut to = relative_index(vm, &c.arg(0), len, 0.0)?;
    let mut from = relative_index(vm, &c.arg(1), len, 0.0)?;
    let fin = relative_index(vm, &c.arg(2), len, len)?;
    let mut count = (fin - from).min(len - to);
    let dir = if from < to && to < from + count {
        from += count - 1.0;
        to += count - 1.0;
        -1.0
    } else {
        1.0
    };
    while count > 0.0 {
        vm.tick(1)?;
        if has_i(vm, o, from)? {
            let v = get_i(vm, o, from)?;
            set_i(vm, o, to, v)?;
        } else {
            del_i(vm, o, to)?;
        }
        from += dir;
        to += dir;
        count -= 1.0;
    }
    Ok(Value::Object(o))
}

/// §23.1.3.5 Array.prototype.entries
fn entries(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    Ok(create_array_iterator(vm, Value::Object(o), 2))
}

/// §23.1.3.17 Array.prototype.keys
fn keys(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    Ok(create_array_iterator(vm, Value::Object(o), 0))
}

/// §23.1.3.38 Array.prototype.values
fn values(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    Ok(create_array_iterator(vm, Value::Object(o), 1))
}

/// Shared loop of every/some/forEach: calls the callback for each present
/// element; `stop(result)` ends the iteration early. Returns whether it
/// stopped early.
fn iterate_present(
    vm: &mut Vm,
    c: &CallCtx<'_>,
    method: &str,
    stop: fn(&Value) -> bool,
) -> JsResult<bool> {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let f = callback(vm, c, method)?;
    let mut f = vm.callback(&f);
    let this_arg = c.arg(1);
    let mut k = 0.0;
    while k < len {
        vm.tick(1)?;
        let Some((nk, v)) = next_elem(vm, o, k, len)? else {
            break;
        };
        k = nk;
        let r = vm.call_callback(&mut f, &this_arg, &[v, num(k), Value::Object(o)])?;
        if stop(&r) {
            return Ok(true);
        }
        k += 1.0;
    }
    Ok(false)
}

/// §23.1.3.6 Array.prototype.every
fn every(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    Ok(Value::Bool(!iterate_present(vm, c, "every", |r| {
        !r.to_boolean()
    })?))
}

/// §23.1.3.28 Array.prototype.some
fn some(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    Ok(Value::Bool(iterate_present(
        vm,
        c,
        "some",
        Value::to_boolean,
    )?))
}

/// §23.1.3.15 Array.prototype.forEach
fn for_each(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    iterate_present(vm, c, "forEach", |_| false)?;
    Ok(Value::Undefined)
}

/// §23.1.3.7 Array.prototype.fill
fn fill(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let mut k = relative_index(vm, &c.arg(1), len, 0.0)?;
    let fin = relative_index(vm, &c.arg(2), len, len)?;
    let v = c.arg(0);
    while k < fin {
        vm.tick(1)?;
        set_i(vm, o, k, v.clone())?;
        k += 1.0;
    }
    Ok(Value::Object(o))
}

/// §23.1.3.8 Array.prototype.filter
fn filter(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let f = callback(vm, c, "filter")?;
    let mut f = vm.callback(&f);
    let this_arg = c.arg(1);
    let a = array_species_create(vm, o, 0.0)?;
    let mut k = 0.0;
    let mut to = 0.0;
    while k < len {
        vm.tick(1)?;
        let Some((nk, v)) = next_elem(vm, o, k, len)? else {
            break;
        };
        k = nk;
        let r = vm.call_callback(&mut f, &this_arg, &[v.clone(), num(k), Value::Object(o)])?;
        if r.to_boolean() {
            create_i(vm, a, to, v)?;
            to += 1.0;
        }
        k += 1.0;
    }
    Ok(Value::Object(a))
}

/// FindViaPredicate ([§23.1.3.12.1](https://tc39.es/ecma262/#sec-findviapredicate)):
/// returns (index, value).
fn find_via_predicate(
    vm: &mut Vm,
    c: &CallCtx<'_>,
    ascending: bool,
    method: &str,
) -> JsResult<(f64, Value)> {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let f = callback(vm, c, method)?;
    let mut f = vm.callback(&f);
    let this_arg = c.arg(1);
    let mut i = 0.0;
    while i < len {
        vm.tick(1)?;
        let k = if ascending { i } else { len - 1.0 - i };
        let v = get_i(vm, o, k)?;
        let r = vm.call_callback(&mut f, &this_arg, &[v.clone(), num(k), Value::Object(o)])?;
        if r.to_boolean() {
            return Ok((k, v));
        }
        i += 1.0;
    }
    Ok((-1.0, Value::Undefined))
}

fn find(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    Ok(find_via_predicate(vm, c, true, "find")?.1)
}

fn find_index(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    Ok(num(find_via_predicate(vm, c, true, "findIndex")?.0))
}

fn find_last(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    Ok(find_via_predicate(vm, c, false, "findLast")?.1)
}

fn find_last_index(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    Ok(num(find_via_predicate(vm, c, false, "findLastIndex")?.0))
}

/// FlattenIntoArray ([§23.1.3.13.1](https://tc39.es/ecma262/#sec-flattenintoarray)).
#[allow(clippy::too_many_arguments)]
fn flatten_into_array(
    vm: &mut Vm,
    target: ObjRef,
    source: ObjRef,
    source_len: f64,
    start: f64,
    depth: f64,
    mapper: Option<(&Value, &Value)>,
) -> JsResult<f64> {
    vm.check_stack()?;
    let mut target_index = start;
    let mut si = 0.0;
    while si < source_len {
        vm.tick(1)?;
        let Some(nk) = next_present(vm, source, si, source_len)? else {
            break;
        };
        si = nk;
        let mut el = get_i(vm, source, si)?;
        if let Some((f, t)) = mapper {
            el = vm.call(f, t.clone(), &[el, num(si), Value::Object(source)])?;
        }
        let should_flatten = depth > 0.0 && crate::object::is_array(vm, &el)?;
        if should_flatten {
            let Value::Object(eo) = el else {
                unreachable!()
            };
            let new_depth = if depth == f64::INFINITY {
                depth
            } else {
                depth - 1.0
            };
            let elen = len_of(vm, eo)?;
            target_index = flatten_into_array(vm, target, eo, elen, target_index, new_depth, None)?;
        } else {
            if target_index >= MAX_SAFE {
                return Err(vm.type_error("Array.prototype.flat: result too long"));
            }
            create_i(vm, target, target_index, el)?;
            target_index += 1.0;
        }
        si += 1.0;
    }
    Ok(target_index)
}

/// §23.1.3.13 Array.prototype.flat
fn flat(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let mut depth = 1.0;
    if !c.arg(0).is_undefined() {
        depth = vm.to_integer_or_infinity(&c.arg(0))?;
        if depth < 0.0 {
            depth = 0.0;
        }
    }
    let a = array_species_create(vm, o, 0.0)?;
    flatten_into_array(vm, a, o, len, 0.0, depth, None)?;
    Ok(Value::Object(a))
}

/// §23.1.3.14 Array.prototype.flatMap
fn flat_map(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let f = callback(vm, c, "flatMap")?;
    let a = array_species_create(vm, o, 0.0)?;
    let t = c.arg(1);
    flatten_into_array(vm, a, o, len, 0.0, 1.0, Some((&f, &t)))?;
    Ok(Value::Object(a))
}

/// §23.1.3.16 Array.prototype.includes
/// Result of a scan of dense elements ([`find_dense`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scan {
    /// The first matching index in scan order.
    Found(usize),
    /// No index of the range matches.
    NotFound,
    /// The scan cannot answer without running the general path (nothing
    /// observable was done).
    Unsure,
}

/// Scans the positions `lo..hi` of `d` (the dense elements of `o`; the
/// positions past them are absent), upwards or (`rev`) downwards, for the
/// first element for which `hit` holds. A hole or absent position counts
/// as a match when `hole_hit`; meeting one needs [`no_proto_elements`]
/// (the position is then absent on the whole chain), else the answer is
/// [`Scan::Unsure`].
fn scan_dense(
    vm: &Vm,
    o: ObjRef,
    d: &[oxide_js_vm::RawValue],
    (lo, hi): (usize, usize),
    rev: bool,
    hole_hit: bool,
    hit: impl Fn(&oxide_js_vm::RawValue) -> bool,
) -> Scan {
    let end = hi.min(d.len());
    let start = lo.min(end);
    // Positions `tail..hi` are past the dense elements.
    let tail = lo.max(end);
    let mut clean: Option<bool> = None;
    let hole = |clean: &mut Option<bool>| *clean.get_or_insert_with(|| no_proto_elements(vm, o));
    if rev && tail < hi {
        if !hole(&mut clean) {
            return Scan::Unsure;
        }
        if hole_hit {
            return Scan::Found(hi - 1);
        }
    }
    let mut check = |i: usize, r: &oxide_js_vm::RawValue| -> Option<Scan> {
        if r.is_empty() {
            if !hole(&mut clean) {
                return Some(Scan::Unsure);
            }
            return hole_hit.then_some(Scan::Found(i));
        }
        hit(r).then_some(Scan::Found(i))
    };
    if rev {
        for i in (start..end).rev() {
            if let Some(r) = check(i, &d[i]) {
                return r;
            }
        }
    } else {
        for (j, r) in d[start..end].iter().enumerate() {
            if let Some(r) = check(start + j, r) {
                return r;
            }
        }
        if tail < hi {
            if !hole(&mut clean) {
                return Scan::Unsure;
            }
            if hole_hit {
                return Scan::Found(tail);
            }
        }
    }
    Scan::NotFound
}

/// The loop of `indexOf` / `lastIndexOf` (`zero` false: HasProperty, Get,
/// IsStrictlyEqual) or `includes` (`zero` true: Get, SameValueZero) over
/// the indices `lo..hi` of `o`, upwards or (`rev`) downwards, answered
/// from the dense elements when that is unobservable: `o` is an Array
/// with dense elements (plain data properties, so Get runs no getter),
/// and holes only matter when no prototype has elements (then HasProperty
/// is false and Get is undefined there). Numbers, objects (by identity),
/// strings (by contents), `undefined`, `null` and Booleans are compared on
/// the raw words; other targets (Symbols, BigInts) take the general path.
fn find_dense(
    vm: &Vm,
    o: ObjRef,
    target: &Value,
    range: (f64, f64),
    rev: bool,
    zero: bool,
) -> Scan {
    use oxide_js_vm::RawValue;
    if !matches!(vm.obj_for_kind(o).kind, ObjectKind::Array { .. }) {
        return Scan::Unsure;
    }
    let ob = vm.obj(o);
    let Some(d) = ob.props.dense() else {
        return Scan::Unsure;
    };
    // Array indices are below 2^32, so these are exact.
    let range = (range.0 as usize, range.1 as usize);
    let hole_hit = zero && target.is_undefined();
    // A macro rather than a closure so that each predicate is inlined.
    macro_rules! scan {
        ($hit:expr) => {
            scan_dense(vm, o, d, range, rev, hole_hit, $hit)
        };
    }
    match target {
        Value::Number(t) if t.is_nan() => {
            if zero {
                scan!(|r: &RawValue| r.as_number().is_some_and(f64::is_nan))
            } else {
                scan!(|_: &RawValue| false)
            }
        }
        // +0 and -0 are equal under both comparisons.
        Value::Number(t) => scan!(|r: &RawValue| r.as_number() == Some(*t)),
        Value::Object(x) => scan!(|r: &RawValue| r.as_object() == Some(*x)),
        Value::String(s) => scan!(|r: &RawValue| vm.raw_str(r).is_some_and(|e| e == s)),
        Value::Undefined => scan!(|r: &RawValue| r.is_undefined()),
        Value::Null => scan!(|r: &RawValue| *r == RawValue::Null),
        Value::Bool(b) => scan!(|r: &RawValue| *r == RawValue::Bool(*b)),
        _ => Scan::Unsure,
    }
}

/// [`find_dense`] with the budget charged for the positions visited:
/// `Some(index or -1)`, or `None` for the general path.
fn find_dense_ticked(
    vm: &mut Vm,
    o: ObjRef,
    target: &Value,
    (lo, hi): (f64, f64),
    rev: bool,
    zero: bool,
) -> JsResult<Option<f64>> {
    if lo >= hi {
        return Ok(None);
    }
    let (visited, r) = match find_dense(vm, o, target, (lo, hi), rev, zero) {
        Scan::Unsure => return Ok(None),
        Scan::NotFound => (hi - lo, -1.0),
        Scan::Found(i) => {
            let i = i as f64;
            (if rev { hi - i } else { i - lo + 1.0 }, i)
        }
    };
    vm.tick(visited as u64)?;
    Ok(Some(r))
}

fn includes(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    if len == 0.0 {
        return Ok(Value::Bool(false));
    }
    let n = vm.to_integer_or_infinity(&c.arg(1))?;
    if n == f64::INFINITY {
        return Ok(Value::Bool(false));
    }
    let n = if n == f64::NEG_INFINITY { 0.0 } else { n };
    let mut k = if n >= 0.0 { n } else { (len + n).max(0.0) };
    let target = c.arg(0);
    if let Some(r) = find_dense_ticked(vm, o, &target, (k, len), false, true)? {
        return Ok(Value::Bool(r >= 0.0));
    }
    while k < len {
        vm.tick(1)?;
        let v = get_i(vm, o, k)?;
        if same_value_zero(&v, &target) {
            return Ok(Value::Bool(true));
        }
        k += 1.0;
    }
    Ok(Value::Bool(false))
}

/// §23.1.3.17 Array.prototype.indexOf
fn index_of(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    if len == 0.0 {
        return Ok(num(-1.0));
    }
    let n = vm.to_integer_or_infinity(&c.arg(1))?;
    if n == f64::INFINITY {
        return Ok(num(-1.0));
    }
    let n = if n == f64::NEG_INFINITY { 0.0 } else { n };
    let mut k = if n >= 0.0 { n } else { (len + n).max(0.0) };
    let target = c.arg(0);
    if let Some(r) = find_dense_ticked(vm, o, &target, (k, len), false, false)? {
        return Ok(num(r));
    }
    while k < len {
        vm.tick(1)?;
        let Some(nk) = next_present(vm, o, k, len)? else {
            break;
        };
        k = nk;
        let v = get_i(vm, o, k)?;
        if strict_equals(&v, &target) {
            return Ok(num(k));
        }
        k += 1.0;
    }
    Ok(num(-1.0))
}

/// §23.1.3.20 Array.prototype.lastIndexOf
fn last_index_of(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    if len == 0.0 {
        return Ok(num(-1.0));
    }
    let n = if c.args.len() > 1 {
        vm.to_integer_or_infinity(&c.arg(1))?
    } else {
        len - 1.0
    };
    if n == f64::NEG_INFINITY {
        return Ok(num(-1.0));
    }
    let mut k = if n >= 0.0 { n.min(len - 1.0) } else { len + n };
    let target = c.arg(0);
    if k >= 0.0
        && let Some(r) = find_dense_ticked(vm, o, &target, (0.0, k + 1.0), true, false)?
    {
        return Ok(num(r));
    }
    while k >= 0.0 {
        vm.tick(1)?;
        let Some(pk) = prev_present(vm, o, k)? else {
            break;
        };
        k = pk;
        let v = get_i(vm, o, k)?;
        if strict_equals(&v, &target) {
            return Ok(num(k));
        }
        k -= 1.0;
    }
    Ok(num(-1.0))
}

/// §23.1.3.18 Array.prototype.join
fn join(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let sep = if c.arg(0).is_undefined() {
        JsStr::from(",")
    } else {
        vm.to_string(&c.arg(0))?
    };
    join_with(vm, o, len, &sep, None)
}

fn join_with(vm: &mut Vm, o: ObjRef, len: f64, sep: &JsStr, locale: Option<&[Value]>) -> R {
    let mut out: Vec<u16> = Vec::new();
    let mut k = 0.0;
    if locale.is_none() {
        k = join_dense(vm, o, len, sep, &mut out)?;
    }
    while k < len {
        vm.tick(1)?;
        if k > 0.0 {
            out.extend_from_slice(sep.units());
            if out.len() > (1 << 30) {
                return Err(vm.range_error("Invalid string length"));
            }
        }
        let e = get_i(vm, o, k)?;
        if !e.is_nullish() {
            let s = if let Some(args) = locale {
                let r = crate::util::invoke(vm, &e, "toLocaleString", args)?;
                vm.to_string(&r)?
            } else {
                vm.to_string(&e)?
            };
            out.extend_from_slice(s.units());
            if out.len() > (1 << 30) {
                return Err(vm.range_error("Invalid string length"));
            }
        }
        k += 1.0;
    }
    Ok(Value::String(JsStr::from_vec(out)))
}

/// Elements [`join_dense`] converts between two checks of the budget.
const JOIN_CHUNK: usize = 4096;

/// The first steps of [`join_with`] (without a locale) done on the dense
/// elements of Array `o`: while the element is a String, Number, Boolean,
/// `undefined` or `null` (ToString runs no code), or a hole or a position
/// past the dense elements that is absent on the whole chain
/// ([`no_proto_elements`]; Get is then undefined), its string is appended
/// to `out` with the separator before it. Returns the index where the
/// general loop continues (`len` when done, 0 when `o` does not qualify).
fn join_dense(vm: &mut Vm, o: ObjRef, len: f64, sep: &JsStr, out: &mut Vec<u16>) -> JsResult<f64> {
    use oxide_js_vm::value::Raw;
    if !matches!(vm.obj_for_kind(o).kind, ObjectKind::Array { .. }) {
        return Ok(0.0);
    }
    // `o` is an Array: `len` is below 2^32.
    let len = len as usize;
    let mut k = 0usize;
    let mut clean: Option<bool> = None;
    while k < len {
        let stop = (k + JOIN_CHUNK).min(len);
        let start = k;
        let mut too_long = false;
        {
            let ob = vm.obj(o);
            let Some(d) = ob.props.dense() else {
                return Ok(k as f64);
            };
            while k < stop {
                let r = d.get(k).copied().unwrap_or(oxide_js_vm::RawValue::Empty);
                let piece: Option<JsStr> = match r.unpack() {
                    Raw::Undefined | Raw::Null => None,
                    Raw::Empty => {
                        if !*clean.get_or_insert_with(|| no_proto_elements(vm, o)) {
                            break;
                        }
                        None
                    }
                    Raw::Bool(b) => Some(JsStr::from(if b { "true" } else { "false" })),
                    Raw::Number(n) => Some(oxide_js_vm::conv::number_to_jsstr(n)),
                    Raw::String(_) => vm.raw_str(&r).cloned(),
                    _ => break,
                };
                if k > 0 {
                    out.extend_from_slice(sep.units());
                }
                if let Some(p) = piece {
                    out.extend_from_slice(p.units());
                }
                k += 1;
                if out.len() > (1 << 30) {
                    too_long = true;
                    break;
                }
            }
        }
        vm.tick((k - start) as u64)?;
        if too_long {
            return Err(vm.range_error("Invalid string length"));
        }
        if k < stop {
            break;
        }
    }
    Ok(k as f64)
}

/// §23.1.3.32 Array.prototype.toLocaleString
fn to_locale_string(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    // ECMA-402 §19.5.1: pass `locales` and `options` to each element.
    let args = [c.arg(0), c.arg(1)];
    join_with(vm, o, len, &JsStr::from(","), Some(&args))
}

/// §23.1.3.36 Array.prototype.toString
fn to_string(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let mut f = vm.get(o, &PropertyKey::from_static("join"), &Value::Object(o))?;
    if !vm.is_callable(&f) {
        f = match vm.intrinsic("Object.prototype.toString") {
            Some(t) => Value::Object(t),
            None => return Ok(Value::str("[object Array]")),
        };
    }
    vm.call(&f, Value::Object(o), &[])
}

/// §23.1.3.21 Array.prototype.map
fn map(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let f = callback(vm, c, "map")?;
    let this_arg = c.arg(1);
    let a = array_species_create(vm, o, len)?;
    let mut f = vm.callback(&f);
    let mut k = 0.0;
    while k < len {
        vm.tick(1)?;
        let Some((nk, v)) = next_elem(vm, o, k, len)? else {
            break;
        };
        k = nk;
        let r = vm.call_callback(&mut f, &this_arg, &[v, num(k), Value::Object(o)])?;
        create_i(vm, a, k, r)?;
        k += 1.0;
    }
    Ok(Value::Object(a))
}

/// §23.1.3.22 Array.prototype.pop
fn pop(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    if len == 0.0 {
        set_len(vm, o, 0.0)?;
        return Ok(Value::Undefined);
    }
    if let Some(Some(e)) = with_packed(vm, o, |d| d.pop()) {
        return Ok(match e {
            Value::Empty => Value::Undefined,
            v => v,
        });
    }
    let nl = len - 1.0;
    let e = get_i(vm, o, nl)?;
    del_i(vm, o, nl)?;
    set_len(vm, o, nl)?;
    Ok(e)
}

/// §23.1.3.23 Array.prototype.push
fn push(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let mut len = len_of(vm, o)?;
    if len + c.args.len() as f64 > MAX_SAFE {
        return Err(vm.type_error("Array.prototype.push: length exceeds 2^53 - 1"));
    }
    if len + (c.args.len() as f64) < 4294967295.0
        && let Some(n) = with_packed(vm, o, |d| {
            d.extend_from_slice(c.args);
            d.len()
        })
    {
        return Ok(num(n as f64));
    }
    for a in c.args {
        set_i(vm, o, len, a.clone())?;
        len += 1.0;
    }
    set_len(vm, o, len)?;
    Ok(num(len))
}

/// §23.1.3.24/25 Array.prototype.reduce / reduceRight
fn reduce_impl(vm: &mut Vm, c: &CallCtx<'_>, right: bool) -> R {
    let name = if right { "reduceRight" } else { "reduce" };
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let f = callback(vm, c, name)?;
    let mut f = vm.callback(&f);
    if len == 0.0 && c.args.len() < 2 {
        return Err(vm.type_error("Reduce of empty array with no initial value"));
    }
    // `i` counts steps; the index is `i` or `len - 1 - i`.
    let idx = |i: f64| if right { len - 1.0 - i } else { i };
    let mut i = 0.0;
    let mut acc;
    if c.args.len() >= 2 {
        acc = c.arg(1);
    } else {
        let mut found = None;
        while i < len {
            vm.tick(1)?;
            let k = idx(i);
            i += 1.0;
            if has_i(vm, o, k)? {
                found = Some(get_i(vm, o, k)?);
                break;
            }
        }
        match found {
            Some(v) => acc = v,
            None => return Err(vm.type_error("Reduce of empty array with no initial value")),
        }
    }
    while i < len {
        vm.tick(1)?;
        let k = idx(i);
        if !right {
            let Some(nk) = next_present(vm, o, k, len)? else {
                break;
            };
            i = nk;
        } else {
            let Some(pk) = prev_present(vm, o, k)? else {
                break;
            };
            i = len - 1.0 - pk;
        }
        let k = idx(i);
        let v = get_i(vm, o, k)?;
        acc = vm.call_callback(
            &mut f,
            &Value::Undefined,
            &[acc, v, num(k), Value::Object(o)],
        )?;
        i += 1.0;
    }
    Ok(acc)
}

fn reduce(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    reduce_impl(vm, c, false)
}

fn reduce_right(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    reduce_impl(vm, c, true)
}

/// §23.1.3.26 Array.prototype.reverse
fn reverse(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let middle = (len / 2.0).floor();
    let mut lower = 0.0;
    while lower != middle {
        vm.tick(1)?;
        let upper = len - lower - 1.0;
        let lower_exists = has_i(vm, o, lower)?;
        let lv = if lower_exists {
            get_i(vm, o, lower)?
        } else {
            Value::Undefined
        };
        let upper_exists = has_i(vm, o, upper)?;
        let uv = if upper_exists {
            get_i(vm, o, upper)?
        } else {
            Value::Undefined
        };
        match (lower_exists, upper_exists) {
            (true, true) => {
                set_i(vm, o, lower, uv)?;
                set_i(vm, o, upper, lv)?;
            }
            (false, true) => {
                set_i(vm, o, lower, uv)?;
                del_i(vm, o, upper)?;
            }
            (true, false) => {
                del_i(vm, o, lower)?;
                set_i(vm, o, upper, lv)?;
            }
            (false, false) => {
                // Skip runs of holes on sparse plain arrays.
                if len > 10_000.0 && plain_chain(vm, o) {
                    let nl = skip_absent(vm, o, lower, middle)?;
                    let nu = prev_present(vm, o, upper)?;
                    let from_upper = nu.map(|u| len - 1.0 - u);
                    let next = match (nl, from_upper) {
                        (Some(a), Some(b)) => a.min(b),
                        (Some(a), None) => a,
                        (None, Some(b)) => b,
                        (None, None) => middle,
                    };
                    if next > lower + 1.0 {
                        lower = next.min(middle);
                        continue;
                    }
                }
            }
        }
        lower += 1.0;
    }
    Ok(Value::Object(o))
}

/// §23.1.3.27 Array.prototype.shift
fn shift(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    if len == 0.0 {
        set_len(vm, o, 0.0)?;
        return Ok(Value::Undefined);
    }
    if let Some(first) = with_packed(vm, o, |d| d.remove(0)) {
        return Ok(match first {
            Value::Empty => Value::Undefined,
            v => v,
        });
    }
    let first = get_i(vm, o, 0.0)?;
    let mut k = 1.0;
    while k < len {
        vm.tick(1)?;
        if has_i(vm, o, k)? {
            let v = get_i(vm, o, k)?;
            set_i(vm, o, k - 1.0, v)?;
        } else {
            del_i(vm, o, k - 1.0)?;
        }
        k += 1.0;
    }
    del_i(vm, o, len - 1.0)?;
    set_len(vm, o, len - 1.0)?;
    Ok(first)
}

/// The steps of Array.prototype.slice after the indices are known, when
/// they cannot be observed: ArraySpeciesCreate makes an ordinary Array
/// ([`species_is_array`]) and `o` has dense elements over `k..fin` whose
/// holes (and the positions past them) are absent on its whole chain
/// ([`no_proto_elements`], needed only if there are any). The result is a
/// copy of those elements, holes included, with length `count`. `None`
/// (nothing done) otherwise.
fn slice_fast(vm: &mut Vm, o: ObjRef, k: f64, fin: f64, count: f64) -> JsResult<Option<Value>> {
    if !species_is_array(vm, o) {
        return Ok(None);
    }
    // `o` is an Array: the indices are below 2^32.
    let (lo, hi) = (k as usize, fin.max(k) as usize);
    let (range, packed) = {
        let ob = vm.obj(o);
        let Some(d) = ob.props.dense() else {
            return Ok(None);
        };
        let end = hi.min(d.len());
        let start = lo.min(end);
        let packed = hi <= d.len()
            && !d[start..end]
                .iter()
                .any(|r| matches!(r, &oxide_js_vm::RawValue::Empty));
        (start..end, packed)
    };
    if !packed && !no_proto_elements(vm, o) {
        return Ok(None);
    }
    let Some(a) = vm.new_array_from_parts(&[oxide_js_vm::ArrayPart::Dense(o, range)], count as u32)
    else {
        return Ok(None);
    };
    vm.tick(count as u64)?;
    Ok(Some(Value::Object(a)))
}

/// §23.1.3.28 Array.prototype.slice
fn slice(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let mut k = relative_index(vm, &c.arg(0), len, 0.0)?;
    let fin = relative_index(vm, &c.arg(1), len, len)?;
    let count = (fin - k).max(0.0);
    if let Some(a) = slice_fast(vm, o, k, fin, count)? {
        return Ok(a);
    }
    let a = array_species_create(vm, o, count)?;
    let start = k;
    while k < fin {
        vm.tick(1)?;
        let Some(nk) = next_present(vm, o, k, fin)? else {
            break;
        };
        k = nk;
        let v = get_i(vm, o, k)?;
        create_i(vm, a, k - start, v)?;
        k += 1.0;
    }
    set_len(vm, a, count)?;
    Ok(Value::Object(a))
}

/// SortCompare ([§23.1.3.30.2](https://tc39.es/ecma262/#sec-sortcompare))
/// with `cmp` prepared by [`Vm::callback`] (`None`: no comparator).
fn sort_compare(
    vm: &mut Vm,
    cmp: Option<&mut oxide_js_vm::interp::Callback>,
    x: &Value,
    y: &Value,
) -> JsResult<f64> {
    match (x.is_undefined(), y.is_undefined()) {
        (true, true) => return Ok(0.0),
        (true, false) => return Ok(1.0),
        (false, true) => return Ok(-1.0),
        _ => {}
    }
    if let Some(cmp) = cmp {
        let r = vm.call_callback(cmp, &Value::Undefined, &[x.clone(), y.clone()])?;
        let v = match r {
            Value::Number(n) => n,
            r => vm.to_number(&r)?,
        };
        return Ok(if v.is_nan() { 0.0 } else { v });
    }
    if let (Value::String(a), Value::String(b)) = (x, y) {
        return Ok(units_order(a, b));
    }
    let xs = vm.to_string(x)?;
    let ys = vm.to_string(y)?;
    Ok(units_order(&xs, &ys))
}

fn units_order(a: &JsStr, b: &JsStr) -> f64 {
    match a.units().cmp(b.units()) {
        std::cmp::Ordering::Less => -1.0,
        std::cmp::Ordering::Equal => 0.0,
        std::cmp::Ordering::Greater => 1.0,
    }
}

/// Stable merge sort with a fallible comparator returning a number
/// (`> 0` means the first argument sorts after the second).
pub(crate) fn merge_sort<T: Clone>(
    vm: &mut Vm,
    mut items: Vec<T>,
    cmp: &mut dyn FnMut(&mut Vm, &T, &T) -> JsResult<f64>,
) -> JsResult<Vec<T>> {
    let n = items.len();
    if n < 2 {
        return Ok(items);
    }
    // Insertion sort small runs first.
    const RUN: usize = 8;
    let mut s = 0;
    while s < n {
        let e = (s + RUN).min(n);
        for i in s + 1..e {
            let mut j = i;
            while j > s {
                vm.tick(1)?;
                if cmp(vm, &items[j - 1], &items[j])? > 0.0 {
                    items.swap(j - 1, j);
                    j -= 1;
                } else {
                    break;
                }
            }
        }
        s = e;
    }
    if n <= RUN {
        return Ok(items);
    }
    let mut buf: Vec<T> = items.clone();
    let mut width = RUN;
    while width < n {
        let mut lo = 0;
        while lo < n {
            let mid = (lo + width).min(n);
            let hi = (lo + 2 * width).min(n);
            let (mut i, mut j, mut k) = (lo, mid, lo);
            while i < mid && j < hi {
                vm.tick(1)?;
                if cmp(vm, &items[i], &items[j])? <= 0.0 {
                    buf[k] = items[i].clone();
                    i += 1;
                } else {
                    buf[k] = items[j].clone();
                    j += 1;
                }
                k += 1;
            }
            while i < mid {
                buf[k] = items[i].clone();
                i += 1;
                k += 1;
            }
            while j < hi {
                buf[k] = items[j].clone();
                j += 1;
                k += 1;
            }
            lo = hi;
        }
        std::mem::swap(&mut items, &mut buf);
        width *= 2;
    }
    Ok(items)
}

/// The values SortIndexedProperties(`o`, `len`, …, skip-holes) collects
/// ([§23.1.3.30.1](https://tc39.es/ecma262/#sec-sortindexedproperties)
/// steps 1–3), read straight from the dense elements of Array `o` when
/// that is unobservable: every position below `len` is a dense element,
/// or no prototype can have indexed properties (so a hole, or a position
/// past the dense part, is absent on the whole chain and HasProperty is
/// false without running anything). The values are rooted. `None`
/// (nothing done) otherwise.
fn sort_dense_items(vm: &mut Vm, o: ObjRef, len: f64) -> JsResult<Option<Vec<Value>>> {
    let packed = {
        let ob = vm.obj(o);
        if !matches!(ob.kind, ObjectKind::Array { .. }) {
            return Ok(None);
        }
        let Some(d) = ob.props.dense() else {
            return Ok(None);
        };
        len <= d.len() as f64
            && !d[..len as usize]
                .iter()
                .any(|r| matches!(r, &oxide_js_vm::RawValue::Empty))
    };
    if !packed && !no_proto_elements(vm, o) {
        return Ok(None);
    }
    let items: Vec<Value> = {
        let ob = vm.obj(o);
        let Some(d) = ob.props.dense() else {
            return Ok(None);
        };
        let end = (len as usize).min(d.len());
        d[..end]
            .iter()
            .filter(|r| !matches!(r, &&oxide_js_vm::RawValue::Empty))
            .map(|r| vm.val(r))
            .collect()
    };
    if items.len() >= 1 << 27 {
        return Err(vm.range_error("Array is too large to sort"));
    }
    vm.tick(len as u64)?;
    for v in &items {
        vm.root(v);
    }
    Ok(Some(items))
}

/// SortIndexedProperties ([§23.1.3.30.1](https://tc39.es/ecma262/#sec-sortindexedproperties)).
fn sort_indexed_properties(
    vm: &mut Vm,
    o: ObjRef,
    len: f64,
    cmp: &Value,
    skip_holes: bool,
) -> JsResult<Vec<Value>> {
    let mut items = Vec::new();
    let mut k = 0.0;
    while k < len {
        vm.tick(1)?;
        if skip_holes {
            let Some(nk) = next_present(vm, o, k, len)? else {
                break;
            };
            k = nk;
        }
        let v = get_i(vm, o, k)?;
        if items.len() >= 1 << 27 {
            return Err(vm.range_error("Array is too large to sort"));
        }
        items.push(v);
        k += 1.0;
    }
    sort_items(vm, items, cmp)
}

/// Step 4 of SortIndexedProperties: `items` sorted with SortCompare. The
/// comparator is prepared once ([`Vm::callback`]). Without one, a list of
/// primitives other than symbols is sorted by their strings computed once
/// each (ToString of such a value runs nothing and cannot fail) with a
/// stable sort, `undefined` last: the order SortCompare gives.
fn sort_items(vm: &mut Vm, items: Vec<Value>, cmp: &Value) -> JsResult<Vec<Value>> {
    if !cmp.is_undefined() {
        let mut cb = vm.callback(cmp);
        return merge_sort(vm, items, &mut |vm, x, y| {
            sort_compare(vm, Some(&mut cb), x, y)
        });
    }
    if items.len() >= 2
        && items
            .iter()
            .all(|v| !matches!(v, Value::Object(_) | Value::Symbol(_) | Value::Empty))
    {
        vm.tick(items.len() as u64)?;
        let mut keyed: Vec<(JsStr, Value)> = Vec::with_capacity(items.len());
        let mut undefined = 0;
        for v in items {
            match v {
                Value::Undefined => undefined += 1,
                Value::String(s) => keyed.push((s.clone(), Value::String(s))),
                v => keyed.push((vm.to_string(&v)?, v)),
            }
        }
        // A consistent total order: any stable sort gives the same list.
        keyed.sort_by(|a, b| a.0.units().cmp(b.0.units()));
        let mut out: Vec<Value> = keyed.into_iter().map(|(_, v)| v).collect();
        out.resize(out.len() + undefined, Value::Undefined);
        return Ok(out);
    }
    merge_sort(vm, items, &mut |vm, x, y| sort_compare(vm, None, x, y))
}

fn check_comparator(vm: &mut Vm, cmp: &Value, method: &str) -> JsResult<()> {
    if !cmp.is_undefined() && !vm.is_callable(cmp) {
        return Err(vm.type_error(&format!(
            "{method}: comparator must be a function or undefined"
        )));
    }
    Ok(())
}

/// §23.1.3.30 Array.prototype.sort
fn sort(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let cmp = c.arg(0);
    check_comparator(vm, &cmp, "Array.prototype.sort")?;
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let sorted = match sort_dense_items(vm, o, len)? {
        Some(items) => sort_items(vm, items, &cmp)?,
        None => sort_indexed_properties(vm, o, len, &cmp, true)?,
    };
    // The writes in place when nothing can observe them (the comparator
    // may have changed the array or its prototypes since the read).
    if len <= MAX_ARRAY_LEN {
        let holes_ok = no_proto_elements(vm, o);
        if vm.sort_write_dense(o, &sorted, len as u32, holes_ok) {
            vm.tick(len as u64)?;
            return Ok(Value::Object(o));
        }
    }
    let n = sorted.len() as f64;
    for (j, v) in sorted.into_iter().enumerate() {
        set_i(vm, o, j as f64, v)?;
    }
    let mut j = n;
    while j < len {
        vm.tick(1)?;
        let Some(nj) = next_present(vm, o, j, len)? else {
            break;
        };
        j = nj;
        del_i(vm, o, j)?;
        j += 1.0;
    }
    Ok(Value::Object(o))
}

/// §23.1.3.35 Array.prototype.toSorted
fn to_sorted(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let cmp = c.arg(0);
    check_comparator(vm, &cmp, "Array.prototype.toSorted")?;
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let a = array_create(vm, len, None)?;
    let sorted = sort_indexed_properties(vm, o, len, &cmp, false)?;
    for (j, v) in sorted.into_iter().enumerate() {
        create_i(vm, a, j as f64, v)?;
    }
    Ok(Value::Object(a))
}

/// §23.1.3.31 Array.prototype.splice
fn splice(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let start = relative_index(vm, &c.arg(0), len, 0.0)?;
    let items: &[Value] = if c.args.len() > 2 { &c.args[2..] } else { &[] };
    let item_count = items.len() as f64;
    let dc = if c.args.is_empty() {
        0.0
    } else if c.args.len() == 1 {
        len - start
    } else {
        let d = vm.to_integer_or_infinity(&c.arg(1))?;
        d.max(0.0).min(len - start)
    };
    if len + item_count - dc > MAX_SAFE {
        return Err(vm.type_error("Array.prototype.splice: length exceeds 2^53 - 1"));
    }
    let a = array_species_create(vm, o, dc)?;
    // Packed arrays: move the elements in place (the deleted ones go to
    // `a` through the generic path below only when `a` is not a plain
    // array).
    if len + item_count - dc < 4294967295.0
        && a != o
        && matches!(vm.obj_for_kind(a).kind, ObjectKind::Array { length, .. } if length == 0 || f64::from(length) == dc)
        && vm.obj(a).extensible
        && vm.obj(a).props.dense().is_some_and(Vec::is_empty)
        && let Some(removed) = with_packed(vm, o, |d| {
            let s = start as usize;
            let e = s + dc as usize;
            d.splice(s..e, items)
        })
    {
        let n = removed.len() as u32;
        let ao = vm.obj_mut(a);
        ao.props.elements = oxide_js_vm::shape::Elements::Dense(Vec::new());
        let removed = vm.dense_elements(removed);
        let ao = vm.obj_mut(a);
        ao.props.elements = removed;
        if let ObjectKind::Array { length, .. } = &mut ao.kind {
            *length = n;
        }
        return Ok(Value::Object(a));
    }
    let mut k = 0.0;
    while k < dc {
        vm.tick(1)?;
        let from = start + k;
        if has_i(vm, o, from)? {
            let v = get_i(vm, o, from)?;
            create_i(vm, a, k, v)?;
        }
        k += 1.0;
    }
    set_len(vm, a, dc)?;
    if item_count < dc {
        let mut k = start;
        while k < len - dc {
            vm.tick(1)?;
            let from = k + dc;
            let to = k + item_count;
            if has_i(vm, o, from)? {
                let v = get_i(vm, o, from)?;
                set_i(vm, o, to, v)?;
            } else {
                del_i(vm, o, to)?;
            }
            k += 1.0;
        }
        let mut k = len;
        while k > len - dc + item_count {
            vm.tick(1)?;
            del_i(vm, o, k - 1.0)?;
            k -= 1.0;
        }
    } else if item_count > dc {
        let mut k = len - dc;
        while k > start {
            vm.tick(1)?;
            let from = k + dc - 1.0;
            let to = k + item_count - 1.0;
            if has_i(vm, o, from)? {
                let v = get_i(vm, o, from)?;
                set_i(vm, o, to, v)?;
            } else {
                del_i(vm, o, to)?;
            }
            k -= 1.0;
        }
    }
    for (i, e) in items.iter().enumerate() {
        set_i(vm, o, start + i as f64, e.clone())?;
    }
    set_len(vm, o, len - dc + item_count)?;
    Ok(Value::Object(a))
}

/// §23.1.3.34 Array.prototype.toReversed
fn to_reversed(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let a = array_create(vm, len, None)?;
    let mut k = 0.0;
    while k < len {
        vm.tick(1)?;
        let v = get_i(vm, o, len - k - 1.0)?;
        create_i(vm, a, k, v)?;
        k += 1.0;
    }
    Ok(Value::Object(a))
}

/// §23.1.3.36 Array.prototype.toSpliced
fn to_spliced(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let start = relative_index(vm, &c.arg(0), len, 0.0)?;
    let items: &[Value] = if c.args.len() > 2 { &c.args[2..] } else { &[] };
    let insert = items.len() as f64;
    let skip = if c.args.is_empty() {
        0.0
    } else if c.args.len() == 1 {
        len - start
    } else {
        let s = vm.to_integer_or_infinity(&c.arg(1))?;
        s.max(0.0).min(len - start)
    };
    let new_len = len + insert - skip;
    if new_len > MAX_SAFE {
        return Err(vm.type_error("Array.prototype.toSpliced: length exceeds 2^53 - 1"));
    }
    let a = array_create(vm, new_len, None)?;
    let mut i = 0.0;
    let mut r = start + skip;
    while i < start {
        vm.tick(1)?;
        let v = get_i(vm, o, i)?;
        create_i(vm, a, i, v)?;
        i += 1.0;
    }
    for e in items {
        create_i(vm, a, i, e.clone())?;
        i += 1.0;
    }
    while i < new_len {
        vm.tick(1)?;
        let v = get_i(vm, o, r)?;
        create_i(vm, a, i, v)?;
        i += 1.0;
        r += 1.0;
    }
    Ok(Value::Object(a))
}

/// §23.1.3.37 Array.prototype.unshift
fn unshift(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let n = c.args.len() as f64;
    if n > 0.0 {
        if len + n > MAX_SAFE {
            return Err(vm.type_error("Array.prototype.unshift: length exceeds 2^53 - 1"));
        }
        // Packed arrays: insert in place (see `with_packed`; moving a hole
        // is deleting the target, as the spec's loop does).
        if len + n < 4294967295.0
            && let Some(l) = with_packed(vm, o, |d| {
                d.splice(0..0, c.args);
                d.len()
            })
        {
            vm.tick(len as u64 + 1)?;
            return Ok(num(l as f64));
        }
        let mut k = len;
        while k > 0.0 {
            vm.tick(1)?;
            let from = k - 1.0;
            let to = k + n - 1.0;
            if has_i(vm, o, from)? {
                let v = get_i(vm, o, from)?;
                set_i(vm, o, to, v)?;
            } else {
                del_i(vm, o, to)?;
            }
            k -= 1.0;
        }
        for (j, e) in c.args.iter().enumerate() {
            set_i(vm, o, j as f64, e.clone())?;
        }
    }
    set_len(vm, o, len + n)?;
    Ok(num(len + n))
}

/// §23.1.3.39 Array.prototype.with
fn with(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = vm.to_object(&c.this)?;
    let len = len_of(vm, o)?;
    let rel = vm.to_integer_or_infinity(&c.arg(0))?;
    let idx = if rel >= 0.0 { rel } else { len + rel };
    if idx >= len || idx < 0.0 {
        return Err(vm.range_error("Array.prototype.with: index out of range"));
    }
    let a = array_create(vm, len, None)?;
    let value = c.arg(1);
    let mut k = 0.0;
    while k < len {
        vm.tick(1)?;
        let v = if k == idx {
            value.clone()
        } else {
            get_i(vm, o, k)?
        };
        create_i(vm, a, k, v)?;
        k += 1.0;
    }
    Ok(Value::Object(a))
}

// ------------------------------------------------------- Array.fromAsync

/// Source of Array.fromAsync ([§23.1.2.2](https://tc39.es/ecma262/#sec-array.fromasync)),
/// written as an async function over native helpers so that every Await
/// follows the async function machinery. It references no globals (they
/// may not exist yet and could be tampered with).
const FROM_ASYNC_SRC: &str = r#"(function (h) {
  'use strict';
  var isConstructor = h[0], isCallable = h[1], construct = h[2], arrayCreate = h[3],
      createDataProp = h[4], setLength = h[5], getAsyncIter = h[6], call = h[7],
      toObject = h[8], lengthOf = h[9], get = h[10], getMethod = h[11], isObject = h[12],
      throwTypeError = h[13], iterComplete = h[14], iterValue = h[15];
  async function closeIter(iter, e) {
    try {
      var r = getMethod(iter, 'return');
      if (r !== void 0) await call(r, iter);
    } catch (_) {}
    throw e;
  }
  return async function fromAsync(asyncItems, mapper = void 0, thisArg = void 0) {
    var C = this;
    var mapping = false;
    if (mapper !== void 0) {
      if (!isCallable(mapper)) throwTypeError('Array.fromAsync: mapper is not a function');
      mapping = true;
    }
    var rec = getAsyncIter(asyncItems);
    var A, k, v;
    if (rec !== null) {
      var iter = rec[0], next = rec[1];
      A = isConstructor(C) ? construct(C) : arrayCreate(0);
      k = 0;
      while (true) {
        var r = await call(next, iter);
        if (!isObject(r)) throwTypeError('Array.fromAsync: iterator result is not an object');
        if (iterComplete(r)) {
          setLength(A, k);
          return A;
        }
        v = iterValue(r);
        if (mapping) {
          try {
            v = await call(mapper, thisArg, v, k);
          } catch (e) {
            await closeIter(iter, e);
          }
        }
        try {
          createDataProp(A, k, v);
        } catch (e) {
          await closeIter(iter, e);
        }
        k++;
      }
    }
    var arrayLike = toObject(asyncItems);
    var len = lengthOf(arrayLike);
    A = isConstructor(C) ? construct(C, len) : arrayCreate(len);
    k = 0;
    while (k < len) {
      v = await get(arrayLike, k);
      if (mapping) v = await call(mapper, thisArg, v, k);
      createDataProp(A, k, v);
      k++;
    }
    setLength(A, len);
    return A;
  };
})"#;

/// Installs Array.fromAsync (needs Promise and async functions, so it runs
/// after those are initialized).
pub(crate) fn init_from_async(vm: &mut Vm) {
    let helpers: [oxide_js_vm::NativeFn; 16] = [
        |vm, c| Ok(Value::Bool(vm.is_constructor(&c.arg(0)))),
        |vm, c| Ok(Value::Bool(vm.is_callable(&c.arg(0)))),
        |vm, c| {
            let args: Vec<Value> = c.args.iter().skip(1).cloned().collect();
            match vm.construct(&c.arg(0), &args, None)? {
                v @ Value::Object(_) => Ok(v),
                _ => Err(vm.type_error("constructor returned a non-object")),
            }
        },
        |vm, c| {
            let n = vm.to_number(&c.arg(0))?;
            Ok(Value::Object(array_create(vm, n, None)?))
        },
        |vm, c| {
            let Value::Object(o) = c.arg(0) else {
                return Err(vm.type_error("not an object"));
            };
            let k = vm.to_property_key(&c.arg(1))?;
            vm.create_data_property_or_throw(o, k, c.arg(2))?;
            Ok(Value::Undefined)
        },
        |vm, c| {
            let Value::Object(o) = c.arg(0) else {
                return Err(vm.type_error("not an object"));
            };
            vm.set_prop(o, "length", c.arg(1), true)?;
            Ok(Value::Undefined)
        },
        |vm, c| {
            let items = c.arg(0);
            let ak = PropertyKey::Symbol(vm.symbols.async_iterator.clone());
            let using_async = vm.get_method(&items, &ak)?;
            let rec = if using_async.is_undefined() {
                let ik = PropertyKey::Symbol(vm.symbols.iterator.clone());
                let using_sync = vm.get_method(&items, &ik)?;
                if using_sync.is_undefined() {
                    return Ok(Value::Null);
                }
                let (it, next) = vm.get_iterator_from_method(&items, &using_sync)?;
                vm.create_async_from_sync_iterator(it, next)
            } else {
                vm.get_iterator_from_method(&items, &using_async)?
            };
            Ok(Value::Object(vm.new_array(vec![rec.0, rec.1])))
        },
        |vm, c| {
            let args: Vec<Value> = c.args.iter().skip(2).cloned().collect();
            vm.call(&c.arg(0), c.arg(1), &args)
        },
        |vm, c| Ok(Value::Object(vm.to_object(&c.arg(0))?)),
        |vm, c| {
            let Value::Object(o) = c.arg(0) else {
                return Err(vm.type_error("not an object"));
            };
            Ok(num(len_of(vm, o)?))
        },
        |vm, c| {
            let Value::Object(o) = c.arg(0) else {
                return Err(vm.type_error("not an object"));
            };
            let k = vm.to_property_key(&c.arg(1))?;
            vm.get(o, &k, &c.arg(0))
        },
        |vm, c| {
            let k = vm.to_property_key(&c.arg(1))?;
            vm.get_method(&c.arg(0), &k)
        },
        |_, c| Ok(Value::Bool(c.arg(0).is_object())),
        |vm, c| {
            let m = vm.to_string(&c.arg(0))?.to_rust_string();
            Err(vm.type_error(&m))
        },
        |vm, c| {
            let Value::Object(o) = c.arg(0) else {
                return Err(vm.type_error("not an object"));
            };
            Ok(Value::Bool(
                vm.get(o, &PropertyKey::from_static("done"), &c.arg(0))?
                    .to_boolean(),
            ))
        },
        |vm, c| {
            let Value::Object(o) = c.arg(0) else {
                return Err(vm.type_error("not an object"));
            };
            vm.get(o, &PropertyKey::from_static("value"), &c.arg(0))
        },
    ];
    let fns: Vec<Value> = helpers
        .iter()
        .map(|f| Value::Object(vm.new_native("", 0, *f, false)))
        .collect();
    let h = vm.new_array(fns);
    let realm = vm.realm;
    let Ok(factory) = vm.eval_script_in(FROM_ASYNC_SRC, realm) else {
        return;
    };
    let Ok(Value::Object(f)) = vm.call(&factory, Value::Undefined, &[Value::Object(h)]) else {
        return;
    };
    // Expose it through a built-in function object (native toString,
    // %Function.prototype% as prototype) that forwards to the async body.
    let ctor = vm.intrinsics().array;
    let w = vm.define_method(ctor, "fromAsync", 1, |vm, c| {
        let f = vm
            .native_slots(c.callee)
            .first()
            .cloned()
            .unwrap_or_default();
        vm.call(&f, c.this.clone(), c.args)
    });
    if let ObjectKind::Native(n) = &mut vm.obj_mut(w).kind {
        n.slots = vec![Value::Object(f)];
    }
}

#[cfg(test)]
#[path = "array_tests.rs"]
mod tests;
