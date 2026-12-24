//! String objects ([§22.1](https://tc39.es/ecma262/#sec-string-objects)),
//! including the Annex B additions
//! ([§B.2.2](https://tc39.es/ecma262/#sec-additional-properties-of-the-string.prototype-object)).

use oxide_js_vm::shape::attrs;
use oxide_js_vm::{
    CallCtx, JsResult, JsStr, MAX_STRING_LEN, NativeFn, ObjectKind, PropertyKey, Value, Vm,
};

use crate::regexp::{is_regexp, regexp_create};
use crate::unorm;
use crate::util::{make_ctor, require_coercible};

/// thisStringValue ([§22.1.3](https://tc39.es/ecma262/#thisstringvalue)).
pub(crate) fn this_string(vm: &mut Vm, v: &Value) -> JsResult<JsStr> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Object(o) => match &vm.obj_for_kind(*o).kind {
            ObjectKind::String(s) => Ok(s.clone()),
            _ => Err(vm.type_error("not a String")),
        },
        _ => Err(vm.type_error("not a String")),
    }
}

pub(crate) fn init(vm: &mut Vm) {
    let op = vm.intrinsics().object_prototype;
    let proto = vm.new_object_with(Some(op), ObjectKind::String(JsStr::empty()));
    vm.define_value(proto, "length", Value::Number(0.0), 0);
    vm.intrinsics_mut().string_prototype = proto;
    let ctor = make_ctor(vm, "String", 1, string_ctor, proto);
    vm.define_method(ctor, "fromCharCode", 1, from_char_code);
    vm.define_method(ctor, "fromCodePoint", 1, from_code_point);
    vm.define_method(ctor, "raw", 1, raw);

    let methods: &[(&str, u32, NativeFn)] = &[
        ("at", 1, at),
        ("charAt", 1, char_at),
        ("charCodeAt", 1, char_code_at),
        ("codePointAt", 1, code_point_at),
        ("concat", 1, concat),
        ("endsWith", 1, ends_with),
        ("includes", 1, includes),
        ("indexOf", 1, index_of),
        ("isWellFormed", 0, is_well_formed),
        ("lastIndexOf", 1, last_index_of),
        ("localeCompare", 1, locale_compare),
        ("match", 1, match_),
        ("matchAll", 1, match_all),
        ("normalize", 0, normalize),
        ("padEnd", 1, pad_end),
        ("padStart", 1, pad_start),
        ("repeat", 1, repeat),
        ("replace", 2, replace),
        ("replaceAll", 2, replace_all),
        ("search", 1, search),
        ("slice", 2, slice),
        ("split", 2, split),
        ("startsWith", 1, starts_with),
        ("substring", 2, substring),
        ("toLocaleLowerCase", 0, to_locale_lower_case),
        ("toLocaleUpperCase", 0, to_locale_upper_case),
        ("toLowerCase", 0, to_lower_case),
        ("toUpperCase", 0, to_upper_case),
        ("toString", 0, to_string),
        ("toWellFormed", 0, to_well_formed),
        ("trim", 0, trim),
        ("valueOf", 0, to_string),
        // Annex B.
        ("substr", 2, substr),
        ("anchor", 1, anchor),
        ("big", 0, big),
        ("blink", 0, blink),
        ("bold", 0, bold),
        ("fixed", 0, fixed),
        ("fontcolor", 1, fontcolor),
        ("fontsize", 1, fontsize),
        ("italics", 0, italics),
        ("link", 1, link),
        ("small", 0, small),
        ("strike", 0, strike),
        ("sub", 0, sub),
        ("sup", 0, sup),
    ];
    for &(name, len, f) in methods {
        vm.define_method(proto, name, len, f);
    }
    // §B.2.2.15-16: trimLeft/trimRight are the same function objects.
    let ts = vm.define_method(proto, "trimStart", 0, trim_start);
    let te = vm.define_method(proto, "trimEnd", 0, trim_end);
    vm.define_value(proto, "trimLeft", Value::Object(ts), attrs::WC);
    vm.define_value(proto, "trimRight", Value::Object(te), attrs::WC);

    let it = PropertyKey::Symbol(vm.symbols.iterator.clone());
    vm.define_method(proto, it, 0, |vm, c| {
        require_coercible(vm, &c.this, "String.prototype[Symbol.iterator]")?;
        let s = vm.to_string(&c.this)?;
        Ok(crate::iterator::create_string_iterator(
            vm,
            Value::String(s),
        ))
    });
}

/// String ( value ) ([§22.1.1.1](https://tc39.es/ecma262/#sec-string-constructor-string-value)).
fn string_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = if c.args.is_empty() {
        JsStr::empty()
    } else {
        match (&c.arg(0), c.new_target) {
            (Value::Symbol(s), None) => s.descriptive_string(),
            (v, _) => vm.to_string(v)?,
        }
    };
    match c.new_target {
        None => Ok(Value::String(s)),
        Some(nt) => {
            let p = vm.get_prototype_from_constructor(nt, |i| i.string_prototype)?;
            let len = s.len();
            let o = vm.new_object_with(Some(p), ObjectKind::String(s));
            vm.define_value(o, "length", Value::Number(len as f64), 0);
            Ok(Value::Object(o))
        }
    }
}

// ------------------------------------------------------------------ helpers

/// The RangeError thrown when a result would exceed the maximum length.
pub(crate) fn length_error(vm: &mut Vm) -> oxide_js_vm::Throw {
    vm.range_error("Invalid string length")
}

/// Wraps code units as a string value, checking the maximum length.
pub(crate) fn make_str(vm: &mut Vm, v: Vec<u16>) -> JsResult<Value> {
    if v.len() > MAX_STRING_LEN {
        return Err(length_error(vm));
    }
    Ok(Value::String(JsStr::from_vec(v)))
}

/// RequireObjectCoercible(this) followed by ToString(this).
fn this_str(vm: &mut Vm, c: &CallCtx<'_>, method: &str) -> JsResult<JsStr> {
    if let Value::String(s) = &c.this {
        return Ok(s.clone());
    }
    require_string_coercible(vm, &c.this, method)?;
    vm.to_string(&c.this)
}

/// RequireObjectCoercible for the receiver of `String.prototype.{method}`
/// (the error text is only built when it is thrown).
fn require_string_coercible(vm: &mut Vm, v: &Value, method: &str) -> JsResult<()> {
    if v.is_nullish() {
        return require_coercible(vm, v, &format!("String.prototype.{method}"));
    }
    Ok(())
}

/// StringIndexOf ([§6.1.4.1](https://tc39.es/ecma262/#sec-stringindexof)).
pub(crate) fn string_index_of(hay: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return (from <= hay.len()).then_some(from);
    }
    if needle.len() > hay.len() {
        return None;
    }
    let first = needle[0];
    let last_start = hay.len() - needle.len();
    let mut i = from;
    while i <= last_start {
        i += unit_position(&hay[i..=last_start], first)?;
        if hay[i..i + needle.len()] == *needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// The first position of `u`; whole blocks without it are passed over with
/// a loop the compiler vectorizes.
fn unit_position(hay: &[u16], u: u16) -> Option<usize> {
    const BLOCK: usize = 32;
    let (blocks, _) = hay.as_chunks::<BLOCK>();
    let skip = blocks
        .iter()
        .take_while(|b| !b.iter().fold(false, |found, &x| found | (x == u)))
        .count()
        * BLOCK;
    hay[skip..].iter().position(|&x| x == u).map(|i| skip + i)
}

pub(crate) fn is_lead(c: u16) -> bool {
    (0xD800..=0xDBFF).contains(&c)
}

pub(crate) fn is_trail(c: u16) -> bool {
    (0xDC00..=0xDFFF).contains(&c)
}

/// CodePointAt ([§11.1.4](https://tc39.es/ecma262/#sec-codepointat)):
/// (code point, code unit count, is unpaired surrogate).
pub(crate) fn code_point_at_units(s: &[u16], i: usize) -> (u32, usize, bool) {
    let Some(&first) = s.get(i) else {
        return (0, 1, false);
    };
    if !is_lead(first) && !is_trail(first) {
        return (u32::from(first), 1, false);
    }
    if is_trail(first) {
        return (u32::from(first), 1, true);
    }
    match s.get(i + 1) {
        Some(&second) if is_trail(second) => (
            0x10000 + ((u32::from(first) - 0xD800) << 10) + (u32::from(second) - 0xDC00),
            2,
            false,
        ),
        _ => (u32::from(first), 1, true),
    }
}

fn push_code_point(out: &mut Vec<u16>, cp: u32) {
    if cp > 0xFFFF {
        let v = cp - 0x10000;
        out.push(0xD800 + (v >> 10) as u16);
        out.push(0xDC00 + (v & 0x3FF) as u16);
    } else {
        out.push(cp as u16);
    }
}

/// Converts `ToIntegerOrInfinity(v)` clamped into `[0, len]`.
fn clamp_pos(vm: &mut Vm, v: &Value, len: usize) -> JsResult<usize> {
    let n = vm.to_integer_or_infinity(v)?;
    Ok(n.clamp(0.0, len as f64) as usize)
}

// ------------------------------------------------------------ constructors

/// String.fromCharCode ([§22.1.2.1](https://tc39.es/ecma262/#sec-string.fromcharcode)).
fn from_char_code(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let mut out = Vec::with_capacity(c.args.len());
    for a in c.args {
        let n = vm.to_number(a)?;
        out.push(oxide_js_vm::conv::f64_to_uint32(n) as u16);
    }
    make_str(vm, out)
}

/// String.fromCodePoint ([§22.1.2.2](https://tc39.es/ecma262/#sec-string.fromcodepoint)).
fn from_code_point(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let mut out = Vec::with_capacity(c.args.len());
    for a in c.args {
        let n = vm.to_number(a)?;
        if n.fract() != 0.0 || !(0.0..=1_114_111.0).contains(&n) || n.is_nan() {
            let s = oxide_js_vm::conv::number_to_jsstr(n);
            return Err(vm.range_error(&format!("Invalid code point {s}")));
        }
        push_code_point(&mut out, n as u32);
    }
    make_str(vm, out)
}

/// String.raw ([§22.1.2.4](https://tc39.es/ecma262/#sec-string.raw)).
fn raw(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let cooked = vm.to_object(&c.arg(0))?;
    let r = vm.get(
        cooked,
        &PropertyKey::from_static("raw"),
        &Value::Object(cooked),
    )?;
    vm.root(&r);
    let literals = vm.to_object(&r)?;
    let len = vm.length_of_array_like(literals)?;
    let mut out = Vec::new();
    let subs = c.args.get(1..).unwrap_or(&[]);
    let mut i = 0usize;
    while i < len {
        let seg = vm.get(
            literals,
            &PropertyKey::from_u64(i as u64),
            &Value::Object(literals),
        )?;
        let seg = vm.to_string(&seg)?;
        out.extend_from_slice(seg.units());
        if out.len() > MAX_STRING_LEN {
            return Err(length_error(vm));
        }
        if i + 1 == len {
            break;
        }
        if let Some(s) = subs.get(i) {
            let s = vm.to_string(s)?;
            out.extend_from_slice(s.units());
        }
        i += 1;
    }
    make_str(vm, out)
}

// --------------------------------------------------------------- accessors

/// String.prototype.at ([§22.1.3.1](https://tc39.es/ecma262/#sec-string.prototype.at)).
fn at(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "at")?;
    let len = s.len() as f64;
    let rel = vm.to_integer_or_infinity(&c.arg(0))?;
    let k = if rel >= 0.0 { rel } else { len + rel };
    if k < 0.0 || k >= len {
        return Ok(Value::Undefined);
    }
    Ok(Value::String(s.slice(k as usize, k as usize + 1)))
}

/// String.prototype.charAt ([§22.1.3.2](https://tc39.es/ecma262/#sec-string.prototype.charat)).
fn char_at(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "charAt")?;
    let p = vm.to_integer_or_infinity(&c.arg(0))?;
    if p < 0.0 || p >= s.len() as f64 {
        return Ok(Value::String(JsStr::empty()));
    }
    Ok(Value::String(s.slice(p as usize, p as usize + 1)))
}

/// String.prototype.charCodeAt ([§22.1.3.3](https://tc39.es/ecma262/#sec-string.prototype.charcodeat)).
fn char_code_at(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "charCodeAt")?;
    let p = vm.to_integer_or_infinity(&c.arg(0))?;
    if p < 0.0 || p >= s.len() as f64 {
        return Ok(Value::Number(f64::NAN));
    }
    Ok(Value::Number(f64::from(s.units()[p as usize])))
}

/// String.prototype.codePointAt ([§22.1.3.4](https://tc39.es/ecma262/#sec-string.prototype.codepointat)).
fn code_point_at(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "codePointAt")?;
    let p = vm.to_integer_or_infinity(&c.arg(0))?;
    if p < 0.0 || p >= s.len() as f64 {
        return Ok(Value::Undefined);
    }
    Ok(Value::Number(f64::from(
        code_point_at_units(s.units(), p as usize).0,
    )))
}

/// String.prototype.concat ([§22.1.3.5](https://tc39.es/ecma262/#sec-string.prototype.concat)).
fn concat(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "concat")?;
    let mut out = s.units().to_vec();
    for a in c.args {
        let t = vm.to_string(a)?;
        out.extend_from_slice(t.units());
        if out.len() > MAX_STRING_LEN {
            return Err(length_error(vm));
        }
    }
    make_str(vm, out)
}

/// Shared prologue of startsWith/endsWith/includes: the search string,
/// rejecting regexps.
fn search_string_arg(vm: &mut Vm, v: &Value, method: &str) -> JsResult<JsStr> {
    if is_regexp(vm, v)? {
        return Err(vm.type_error(&format!(
            "First argument to String.prototype.{method} must not be a regular expression"
        )));
    }
    vm.to_string(v)
}

/// String.prototype.endsWith ([§22.1.3.7](https://tc39.es/ecma262/#sec-string.prototype.endswith)).
fn ends_with(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "endsWith")?;
    let search = search_string_arg(vm, &c.arg(0), "endsWith")?;
    let len = s.len();
    let end = if c.arg(1).is_undefined() {
        len
    } else {
        clamp_pos(vm, &c.arg(1), len)?
    };
    let sl = search.len();
    if sl == 0 {
        return Ok(Value::Bool(true));
    }
    if sl > end {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(s.units()[end - sl..end] == *search.units()))
}

/// String.prototype.includes ([§22.1.3.8](https://tc39.es/ecma262/#sec-string.prototype.includes)).
fn includes(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "includes")?;
    let search = search_string_arg(vm, &c.arg(0), "includes")?;
    let start = clamp_pos(vm, &c.arg(1), s.len())?;
    Ok(Value::Bool(
        string_index_of(s.units(), search.units(), start).is_some(),
    ))
}

/// String.prototype.indexOf ([§22.1.3.9](https://tc39.es/ecma262/#sec-string.prototype.indexof)).
fn index_of(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "indexOf")?;
    let search = vm.to_string(&c.arg(0))?;
    let start = clamp_pos(vm, &c.arg(1), s.len())?;
    Ok(Value::Number(
        string_index_of(s.units(), search.units(), start).map_or(-1.0, |i| i as f64),
    ))
}

fn well_formed(u: &[u16]) -> bool {
    let mut i = 0;
    while i < u.len() {
        let (_, n, lone) = code_point_at_units(u, i);
        if lone {
            return false;
        }
        i += n;
    }
    true
}

/// String.prototype.isWellFormed ([§22.1.3.10](https://tc39.es/ecma262/#sec-string.prototype.iswellformed)).
fn is_well_formed(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "isWellFormed")?;
    Ok(Value::Bool(well_formed(s.units())))
}

/// String.prototype.lastIndexOf ([§22.1.3.11](https://tc39.es/ecma262/#sec-string.prototype.lastindexof)).
fn last_index_of(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "lastIndexOf")?;
    let search = vm.to_string(&c.arg(0))?;
    let num = vm.to_number(&c.arg(1))?;
    let pos = if num.is_nan() {
        f64::INFINITY
    } else {
        oxide_js_vm::conv::f64_to_integer(num)
    };
    let len = s.len();
    let sl = search.len();
    if sl > len {
        return Ok(Value::Number(-1.0));
    }
    let start = (pos.clamp(0.0, len as f64) as usize).min(len - sl);
    let (h, n) = (s.units(), search.units());
    let mut i = start as isize;
    while i >= 0 {
        let k = i as usize;
        if h[k..k + sl] == *n {
            return Ok(Value::Number(k as f64));
        }
        i -= 1;
    }
    Ok(Value::Number(-1.0))
}

/// String.prototype.localeCompare ([ECMA-402 §19.1.1](https://tc39.es/ecma402/#sup-String.prototype.localeCompare)):
/// compares with an `Intl.Collator` built from `locales` and `options`.
fn locale_compare(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "localeCompare")?;
    let that = vm.to_string(&c.arg(0))?;
    #[cfg(feature = "intl")]
    return crate::intl::collator::locale_compare(
        vm,
        s.units(),
        that.units(),
        &c.arg(1),
        &c.arg(2),
    );
    // Without ECMA-402: an implementation-defined but consistent order
    // (code units), as ECMA-262 allows.
    #[cfg(not(feature = "intl"))]
    Ok(Value::Number(match s.units().cmp(that.units()) {
        std::cmp::Ordering::Less => -1.0,
        std::cmp::Ordering::Equal => 0.0,
        std::cmp::Ordering::Greater => 1.0,
    }))
}

/// Shared body of match/search: delegate to `regexp[@@sym]` or create a
/// regexp with `flags` and invoke its `@@sym` method.
fn regexp_delegate(
    vm: &mut Vm,
    c: &CallCtx<'_>,
    method: &str,
    sym: PropertyKey,
    flags: Option<&str>,
) -> JsResult<Value> {
    require_string_coercible(vm, &c.this, method)?;
    let rx = c.arg(0);
    if rx.is_object() {
        let m = vm.get_method(&rx, &sym)?;
        if !m.is_undefined() {
            return vm.call(&m, rx, std::slice::from_ref(&c.this));
        }
    }
    let s = vm.to_string(&c.this)?;
    let flags = flags.map_or(Value::Undefined, Value::str);
    let r = regexp_create(vm, &rx, &flags)?;
    let f = vm.get_v(&r, &sym)?;
    vm.call(&f, r, &[Value::String(s)])
}

/// String.prototype.match ([§22.1.3.13](https://tc39.es/ecma262/#sec-string.prototype.match)).
fn match_(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let k = PropertyKey::Symbol(vm.symbols.match_.clone());
    regexp_delegate(vm, c, "match", k, None)
}

/// Throws unless `flags` of regexp `rx` contains "g" (matchAll/replaceAll).
fn require_global_flag(vm: &mut Vm, rx: &Value, method: &str) -> JsResult<()> {
    if is_regexp(vm, rx)? {
        let flags = vm.get_v(rx, &PropertyKey::from_static("flags"))?;
        require_coercible(vm, &flags, "flags")?;
        let f = vm.to_string(&flags)?;
        if !f.units().contains(&u16::from(b'g')) {
            return Err(vm.type_error(&format!(
                "String.prototype.{method} called with a non-global RegExp argument"
            )));
        }
    }
    Ok(())
}

/// String.prototype.matchAll ([§22.1.3.14](https://tc39.es/ecma262/#sec-string.prototype.matchall)).
fn match_all(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    require_coercible(vm, &c.this, "String.prototype.matchAll")?;
    let rx = c.arg(0);
    if rx.is_object() {
        require_global_flag(vm, &rx, "matchAll")?;
    }
    let k = PropertyKey::Symbol(vm.symbols.match_all.clone());
    regexp_delegate(vm, c, "matchAll", k, Some("g"))
}

/// String.prototype.normalize ([§22.1.3.15](https://tc39.es/ecma262/#sec-string.prototype.normalize)).
fn normalize(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "normalize")?;
    let form = if c.arg(0).is_undefined() {
        unorm::Form::Nfc
    } else {
        let f = vm.to_string(&c.arg(0))?;
        if f.eq_str("NFC") {
            unorm::Form::Nfc
        } else if f.eq_str("NFD") {
            unorm::Form::Nfd
        } else if f.eq_str("NFKC") {
            unorm::Form::Nfkc
        } else if f.eq_str("NFKD") {
            unorm::Form::Nfkd
        } else {
            return Err(
                vm.range_error("The normalization form should be one of NFC, NFD, NFKC, NFKD.")
            );
        }
    };
    vm.tick(s.len() as u64 / 16)?;
    let r = unorm::normalize(s.units(), form);
    make_str(vm, r)
}

/// StringPad ([§22.1.3.17.2](https://tc39.es/ecma262/#sec-stringpad)).
fn string_pad(vm: &mut Vm, c: &CallCtx<'_>, method: &str, at_start: bool) -> JsResult<Value> {
    let s = this_str(vm, c, method)?;
    let max = vm.to_length(&c.arg(0))?;
    let len = s.len();
    if max <= len as f64 {
        return Ok(Value::String(s));
    }
    let fill = if c.arg(1).is_undefined() {
        JsStr::from(" ")
    } else {
        vm.to_string(&c.arg(1))?
    };
    if fill.is_empty() {
        return Ok(Value::String(s));
    }
    if max > MAX_STRING_LEN as f64 {
        return Err(length_error(vm));
    }
    let max = max as usize;
    vm.tick(max as u64 / 64)?;
    let fill_len = max - len;
    let mut pad = Vec::with_capacity(max);
    while pad.len() < fill_len {
        let take = (fill_len - pad.len()).min(fill.len());
        pad.extend_from_slice(&fill.units()[..take]);
    }
    if at_start {
        pad.extend_from_slice(s.units());
        make_str(vm, pad)
    } else {
        let mut out = s.units().to_vec();
        out.extend_from_slice(&pad);
        make_str(vm, out)
    }
}

/// String.prototype.padEnd ([§22.1.3.16](https://tc39.es/ecma262/#sec-string.prototype.padend)).
fn pad_end(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    string_pad(vm, c, "padEnd", false)
}

/// String.prototype.padStart ([§22.1.3.17](https://tc39.es/ecma262/#sec-string.prototype.padstart)).
fn pad_start(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    string_pad(vm, c, "padStart", true)
}

/// String.prototype.repeat ([§22.1.3.18](https://tc39.es/ecma262/#sec-string.prototype.repeat)).
fn repeat(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "repeat")?;
    let n = vm.to_integer_or_infinity(&c.arg(0))?;
    if n < 0.0 || n == f64::INFINITY {
        return Err(vm.range_error("Invalid count value"));
    }
    if n == 0.0 || s.is_empty() {
        return Ok(Value::String(JsStr::empty()));
    }
    if n * s.len() as f64 > MAX_STRING_LEN as f64 {
        return Err(length_error(vm));
    }
    let n = n as usize;
    vm.tick((n * s.len()) as u64 / 64)?;
    make_str(vm, s.units().repeat(n))
}

/// GetSubstitution ([§22.1.3.19.1](https://tc39.es/ecma262/#sec-getsubstitution)).
/// `captures` are undefined or strings; `named` is undefined or an object.
pub(crate) fn get_substitution(
    vm: &mut Vm,
    matched: &[u16],
    s: &[u16],
    position: usize,
    captures: &[Value],
    named: &Value,
    template: &[u16],
) -> JsResult<Vec<u16>> {
    let dollar = u16::from(b'$');
    let mut out = Vec::with_capacity(template.len());
    let len = s.len();
    let digit = |c: u16| (u16::from(b'0')..=u16::from(b'9')).contains(&c);
    let mut i = 0;
    while i < template.len() {
        let ch = template[i];
        if ch != dollar || i + 1 >= template.len() {
            out.push(ch);
            i += 1;
            continue;
        }
        let next = template[i + 1];
        match next {
            0x24 => {
                out.push(dollar);
                i += 2;
            }
            0x60 => {
                out.extend_from_slice(&s[..position.min(len)]);
                i += 2;
            }
            0x26 => {
                out.extend_from_slice(matched);
                i += 2;
            }
            0x27 => {
                let tail = (position + matched.len()).min(len);
                out.extend_from_slice(&s[tail..]);
                i += 2;
            }
            c if digit(c) => {
                let m = captures.len();
                let two = template.get(i + 2).is_some_and(|&d| digit(d));
                let d1 = usize::from(c - u16::from(b'0'));
                let (mut index, mut count) = if two {
                    (d1 * 10 + usize::from(template[i + 2] - u16::from(b'0')), 2)
                } else {
                    (d1, 1)
                };
                if index > m && count == 2 {
                    index = d1;
                    count = 1;
                }
                if (1..=m).contains(&index) {
                    if let Value::String(cap) = &captures[index - 1] {
                        out.extend_from_slice(cap.units());
                    }
                } else {
                    out.extend_from_slice(&template[i..i + 1 + count]);
                }
                i += 1 + count;
            }
            0x3C => {
                let gt = string_index_of(&template[i..], &[u16::from(b'>')], 0);
                match gt {
                    Some(gt) if !named.is_undefined() => {
                        let name = JsStr::from_units(&template[i + 2..i + gt]);
                        let cap = vm.get_v(named, &PropertyKey::from_str_value(name))?;
                        if !cap.is_undefined() {
                            let cs = vm.to_string(&cap)?;
                            out.extend_from_slice(cs.units());
                        }
                        i += gt + 1;
                    }
                    _ => {
                        out.extend_from_slice(&template[i..i + 2]);
                        i += 2;
                    }
                }
            }
            _ => {
                out.push(dollar);
                i += 1;
            }
        }
        if out.len() > MAX_STRING_LEN {
            return Err(length_error(vm));
        }
    }
    Ok(out)
}

/// String.prototype.replace ([§22.1.3.19](https://tc39.es/ecma262/#sec-string.prototype.replace)).
fn replace(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    require_coercible(vm, &c.this, "String.prototype.replace")?;
    let (sv, rv) = (c.arg(0), c.arg(1));
    if sv.is_object() {
        let k = PropertyKey::Symbol(vm.symbols.replace.clone());
        let m = vm.get_method(&sv, &k)?;
        if !m.is_undefined() {
            return vm.call(&m, sv, &[c.this.clone(), rv]);
        }
    }
    let s = vm.to_string(&c.this)?;
    let search = vm.to_string(&sv)?;
    let functional = vm.is_callable(&rv);
    let template = if functional {
        JsStr::empty()
    } else {
        vm.to_string(&rv)?
    };
    let Some(pos) = string_index_of(s.units(), search.units(), 0) else {
        return Ok(Value::String(s));
    };
    let replacement = if functional {
        let r = vm.call(
            &rv,
            Value::Undefined,
            &[
                Value::String(search.clone()),
                Value::Number(pos as f64),
                Value::String(s.clone()),
            ],
        )?;
        vm.to_string(&r)?.units().to_vec()
    } else {
        get_substitution(
            vm,
            search.units(),
            s.units(),
            pos,
            &[],
            &Value::Undefined,
            template.units(),
        )?
    };
    let mut out = s.units()[..pos].to_vec();
    out.extend_from_slice(&replacement);
    out.extend_from_slice(&s.units()[pos + search.len()..]);
    make_str(vm, out)
}

/// String.prototype.replaceAll ([§22.1.3.20](https://tc39.es/ecma262/#sec-string.prototype.replaceall)).
fn replace_all(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    require_coercible(vm, &c.this, "String.prototype.replaceAll")?;
    let (sv, rv) = (c.arg(0), c.arg(1));
    if sv.is_object() {
        require_global_flag(vm, &sv, "replaceAll")?;
        let k = PropertyKey::Symbol(vm.symbols.replace.clone());
        let m = vm.get_method(&sv, &k)?;
        if !m.is_undefined() {
            return vm.call(&m, sv, &[c.this.clone(), rv]);
        }
    }
    let s = vm.to_string(&c.this)?;
    let search = vm.to_string(&sv)?;
    let functional = vm.is_callable(&rv);
    let template = if functional {
        JsStr::empty()
    } else {
        vm.to_string(&rv)?
    };
    let sl = search.len();
    let advance = sl.max(1);
    let mut positions = Vec::new();
    let mut p = string_index_of(s.units(), search.units(), 0);
    while let Some(pos) = p {
        positions.push(pos);
        vm.tick(1)?;
        p = string_index_of(s.units(), search.units(), pos + advance);
    }
    let mut end = 0;
    let mut out = Vec::with_capacity(s.len());
    for pos in positions {
        out.extend_from_slice(&s.units()[end..pos]);
        let replacement = if functional {
            let r = vm.call(
                &rv,
                Value::Undefined,
                &[
                    Value::String(search.clone()),
                    Value::Number(pos as f64),
                    Value::String(s.clone()),
                ],
            )?;
            vm.to_string(&r)?.units().to_vec()
        } else {
            get_substitution(
                vm,
                search.units(),
                s.units(),
                pos,
                &[],
                &Value::Undefined,
                template.units(),
            )?
        };
        out.extend_from_slice(&replacement);
        if out.len() > MAX_STRING_LEN {
            return Err(length_error(vm));
        }
        end = pos + sl;
    }
    if end < s.len() {
        out.extend_from_slice(&s.units()[end..]);
    }
    make_str(vm, out)
}

/// String.prototype.search ([§22.1.3.21](https://tc39.es/ecma262/#sec-string.prototype.search)).
fn search(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let k = PropertyKey::Symbol(vm.symbols.search.clone());
    regexp_delegate(vm, c, "search", k, None)
}

/// String.prototype.slice ([§22.1.3.22](https://tc39.es/ecma262/#sec-string.prototype.slice)).
fn slice(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "slice")?;
    let len = s.len() as f64;
    let from = crate::util::relative_index(vm, &c.arg(0), len, 0.0)?;
    let to = crate::util::relative_index(vm, &c.arg(1), len, len)?;
    if from >= to {
        return Ok(Value::String(JsStr::empty()));
    }
    Ok(Value::String(s.slice(from as usize, to as usize)))
}

/// String.prototype.split ([§22.1.3.23](https://tc39.es/ecma262/#sec-string.prototype.split)).
fn split(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    require_coercible(vm, &c.this, "String.prototype.split")?;
    let (sep, limit) = (c.arg(0), c.arg(1));
    if sep.is_object() {
        let k = PropertyKey::Symbol(vm.symbols.split.clone());
        let m = vm.get_method(&sep, &k)?;
        if !m.is_undefined() {
            return vm.call(&m, sep, &[c.this.clone(), limit]);
        }
    }
    let s = vm.to_string(&c.this)?;
    let lim = if limit.is_undefined() {
        u32::MAX
    } else {
        vm.to_uint32(&limit)?
    } as usize;
    let r = vm.to_string(&sep)?;
    if lim == 0 {
        return Ok(Value::Object(vm.new_array(Vec::new())));
    }
    if sep.is_undefined() {
        return Ok(Value::Object(vm.new_array(vec![Value::String(s)])));
    }
    let sl = s.len();
    if sl == 0 {
        let v = if r.is_empty() {
            Vec::new()
        } else {
            vec![Value::String(s)]
        };
        return Ok(Value::Object(vm.new_array(v)));
    }
    let mut out = Vec::new();
    if r.is_empty() {
        vm.tick(sl.min(lim) as u64 / 16)?;
        for i in 0..sl.min(lim) {
            out.push(Value::String(s.slice(i, i + 1)));
        }
        return Ok(Value::Object(vm.new_array(out)));
    }
    let mut i = 0;
    let mut j = string_index_of(s.units(), r.units(), 0);
    while let Some(pos) = j {
        out.push(Value::String(s.slice(i, pos)));
        if out.len() >= lim {
            return Ok(Value::Object(vm.new_array(out)));
        }
        vm.tick(1)?;
        i = pos + r.len();
        j = string_index_of(s.units(), r.units(), i);
    }
    out.push(Value::String(s.slice(i, sl)));
    Ok(Value::Object(vm.new_array(out)))
}

/// String.prototype.startsWith ([§22.1.3.24](https://tc39.es/ecma262/#sec-string.prototype.startswith)).
fn starts_with(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "startsWith")?;
    let search = search_string_arg(vm, &c.arg(0), "startsWith")?;
    let start = clamp_pos(vm, &c.arg(1), s.len())?;
    let sl = search.len();
    if sl == 0 {
        return Ok(Value::Bool(true));
    }
    if start + sl > s.len() {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(s.units()[start..start + sl] == *search.units()))
}

/// String.prototype.substring ([§22.1.3.25](https://tc39.es/ecma262/#sec-string.prototype.substring)).
fn substring(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "substring")?;
    let len = s.len();
    let a = clamp_pos(vm, &c.arg(0), len)?;
    let b = if c.arg(1).is_undefined() {
        len
    } else {
        clamp_pos(vm, &c.arg(1), len)?
    };
    Ok(Value::String(s.slice(a.min(b), a.max(b))))
}

/// Full Unicode case mapping of a UTF-16 string (lone surrogates are kept;
/// they are neither cased nor case-ignorable, so they end any final-sigma
/// context — segmenting at them is exact).
fn map_case(units: &[u16], upper: bool) -> Vec<u16> {
    if units.iter().all(|&u| u < 0x80) {
        return units
            .iter()
            .map(|&u| {
                let b = u as u8;
                u16::from(if upper {
                    b.to_ascii_uppercase()
                } else {
                    b.to_ascii_lowercase()
                })
            })
            .collect();
    }
    let mut out = Vec::with_capacity(units.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut Vec<u16>| {
        if !run.is_empty() {
            let m = if upper {
                run.to_uppercase()
            } else {
                run.to_lowercase()
            };
            out.extend(m.encode_utf16());
            run.clear();
        }
    };
    for r in char::decode_utf16(units.iter().copied()) {
        match r {
            Ok(ch) => run.push(ch),
            Err(e) => {
                flush(&mut run, &mut out);
                out.push(e.unpaired_surrogate());
            }
        }
    }
    flush(&mut run, &mut out);
    out
}

/// String.prototype.toLowerCase ([§22.1.3.28](https://tc39.es/ecma262/#sec-string.prototype.tolowercase)).
fn to_lower_case(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "toLowerCase")?;
    vm.tick(s.len() as u64 / 64)?;
    make_str(vm, map_case(s.units(), false))
}

/// String.prototype.toUpperCase ([§22.1.3.30](https://tc39.es/ecma262/#sec-string.prototype.touppercase)).
fn to_upper_case(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "toUpperCase")?;
    vm.tick(s.len() as u64 / 64)?;
    make_str(vm, map_case(s.units(), true))
}

/// String.prototype.toLocaleLowerCase ([ECMA-402 §19.1.2](https://tc39.es/ecma402/#sup-string.prototype.tolocalelowercase)).
fn to_locale_lower_case(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "toLocaleLowerCase")?;
    vm.tick(s.len() as u64 / 64)?;
    #[cfg(feature = "intl")]
    if let Some(v) = crate::intl::transform_case(vm, s.units(), &c.arg(0), false)? {
        return make_str(vm, v);
    }
    make_str(vm, map_case(s.units(), false))
}

/// String.prototype.toLocaleUpperCase ([ECMA-402 §19.1.3](https://tc39.es/ecma402/#sup-string.prototype.tolocaleuppercase)).
fn to_locale_upper_case(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "toLocaleUpperCase")?;
    vm.tick(s.len() as u64 / 64)?;
    #[cfg(feature = "intl")]
    if let Some(v) = crate::intl::transform_case(vm, s.units(), &c.arg(0), true)? {
        return make_str(vm, v);
    }
    make_str(vm, map_case(s.units(), true))
}

/// String.prototype.toString / valueOf ([§22.1.3.29](https://tc39.es/ecma262/#sec-string.prototype.tostring)).
fn to_string(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::String(this_string(vm, &c.this)?))
}

/// String.prototype.toWellFormed ([§22.1.3.31](https://tc39.es/ecma262/#sec-string.prototype.towellformed)).
fn to_well_formed(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "toWellFormed")?;
    if well_formed(s.units()) {
        return Ok(Value::String(s));
    }
    let u = s.units();
    let mut out = Vec::with_capacity(u.len());
    let mut i = 0;
    while i < u.len() {
        let (cp, n, lone) = code_point_at_units(u, i);
        push_code_point(&mut out, if lone { 0xFFFD } else { cp });
        i += n;
    }
    make_str(vm, out)
}

/// TrimString ([§22.1.3.32.1](https://tc39.es/ecma262/#sec-trimstring)).
fn trim_impl(
    vm: &mut Vm,
    c: &CallCtx<'_>,
    method: &str,
    start: bool,
    end: bool,
) -> JsResult<Value> {
    let s = this_str(vm, c, method)?;
    let u = s.units();
    let ws = oxide_js_vm::conv::is_js_whitespace;
    let a = if start {
        u.iter().position(|&c| !ws(c)).unwrap_or(u.len())
    } else {
        0
    };
    let b = if end {
        u.iter().rposition(|&c| !ws(c)).map_or(a, |e| e + 1)
    } else {
        u.len()
    };
    Ok(Value::String(s.slice(a, b.max(a))))
}

fn trim(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    trim_impl(vm, c, "trim", true, true)
}

fn trim_start(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    trim_impl(vm, c, "trimStart", true, false)
}

fn trim_end(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    trim_impl(vm, c, "trimEnd", false, true)
}

// ------------------------------------------------------------------ Annex B

/// String.prototype.substr ([§B.2.2.1](https://tc39.es/ecma262/#sec-string.prototype.substr)).
fn substr(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = this_str(vm, c, "substr")?;
    let size = s.len() as f64;
    let start = crate::util::relative_index(vm, &c.arg(0), size, 0.0)?;
    let len = if c.arg(1).is_undefined() {
        size
    } else {
        vm.to_integer_or_infinity(&c.arg(1))?
    };
    let end = (start + len).clamp(start, size);
    if start >= end {
        return Ok(Value::String(JsStr::empty()));
    }
    Ok(Value::String(s.slice(start as usize, end as usize)))
}

/// CreateHTML ([§B.2.2.2.1](https://tc39.es/ecma262/#sec-createhtml)).
fn create_html(
    vm: &mut Vm,
    c: &CallCtx<'_>,
    method: &str,
    tag: &str,
    attr: Option<&str>,
) -> JsResult<Value> {
    let s = this_str(vm, c, method)?;
    let mut out: Vec<u16> = Vec::with_capacity(s.len() + 2 * tag.len() + 5);
    out.push(u16::from(b'<'));
    out.extend(tag.encode_utf16());
    if let Some(attr) = attr {
        let v = vm.to_string(&c.arg(0))?;
        out.push(u16::from(b' '));
        out.extend(attr.encode_utf16());
        out.extend("=\"".encode_utf16());
        for &u in v.units() {
            if u == u16::from(b'"') {
                out.extend("&quot;".encode_utf16());
            } else {
                out.push(u);
            }
        }
        out.push(u16::from(b'"'));
    }
    out.push(u16::from(b'>'));
    out.extend_from_slice(s.units());
    out.extend("</".encode_utf16());
    out.extend(tag.encode_utf16());
    out.push(u16::from(b'>'));
    make_str(vm, out)
}

macro_rules! html_methods {
    ($($fname:ident, $method:literal, $tag:literal, $attr:expr;)*) => {
        $(
            fn $fname(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
                create_html(vm, c, $method, $tag, $attr)
            }
        )*
    };
}

html_methods! {
    anchor, "anchor", "a", Some("name");
    big, "big", "big", None;
    blink, "blink", "blink", None;
    bold, "bold", "b", None;
    fixed, "fixed", "tt", None;
    fontcolor, "fontcolor", "font", Some("color");
    fontsize, "fontsize", "font", Some("size");
    italics, "italics", "i", None;
    link, "link", "a", Some("href");
    small, "small", "small", None;
    strike, "strike", "strike", None;
    sub, "sub", "sub", None;
    sup, "sup", "sup", None;
}

#[cfg(test)]
mod tests {
    use super::string_index_of;

    #[test]
    fn index_of_across_blocks() {
        let mut hay = vec![b'a' as u16; 100];
        for at in [0, 5, 31, 32, 33, 63, 64, 97] {
            hay[at..at + 2].copy_from_slice(&[1, 2]);
            let from = |f| string_index_of(&hay, &[1, 2], f);
            assert_eq!(
                (from(0), from(at), from(at + 1)),
                (Some(at), Some(at), None)
            );
            assert_eq!(string_index_of(&hay, &[2, 1], 0), None);
            hay[at..at + 2].fill(b'a' as u16);
        }
        assert_eq!(string_index_of(&hay, &[1], 0), None);
        assert_eq!(string_index_of(&hay, &[], 100), Some(100));
    }
}
