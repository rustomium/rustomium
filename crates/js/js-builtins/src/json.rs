//! The JSON object ([§25.5](https://tc39.es/ecma262/#sec-json-object)),
//! including the JSON.parse source text access proposal
//! (`JSON.rawJSON`, `JSON.isRawJSON`, reviver `context.source`).
//!
//! Raw JSON objects are `ObjectKind::Slots(RAW_JSON_TAG, [])`.

use oxide_js_vm::shape::attrs;
use oxide_js_vm::{
    CallCtx, ErrorType, JsResult, JsStr, ObjRef, ObjectKind, PropertyKey, Throw, Value, Vm,
};

use crate::object::is_array;
use crate::util::{define_global, to_string_tag};

/// `Slots` tag marking objects with an `[[IsRawJSON]]` internal slot.
const RAW_JSON_TAG: u32 = 130;

pub(crate) fn init(vm: &mut Vm) {
    let j = vm.new_object();
    define_global(vm, "JSON", Value::Object(j));
    vm.intrinsics_mut().extra.insert("JSON", j);
    vm.define_method(j, "isRawJSON", 1, |vm, c| {
        Ok(Value::Bool(is_raw_json(vm, &c.arg(0))))
    });
    vm.define_method(j, "parse", 2, parse);
    vm.define_method(j, "rawJSON", 1, raw_json);
    vm.define_method(j, "stringify", 3, stringify);
    to_string_tag(vm, j, "JSON");
}

fn syntax_error(vm: &mut Vm, msg: &str) -> Throw {
    vm.throw_error(ErrorType::Syntax, msg)
}

fn is_raw_json(vm: &Vm, v: &Value) -> bool {
    matches!(v, Value::Object(o) if matches!(vm.obj_for_kind(*o).kind, ObjectKind::Slots(RAW_JSON_TAG, _)))
}

// ---------------------------------------------------------------------------
// Parsing (§25.5.1)

/// A JSON Parse Record (source text access proposal).
#[derive(Default)]
struct Record {
    value: Value,
    source: Option<JsStr>,
    elements: Vec<Record>,
    entries: Vec<(PropertyKey, Record)>,
}

struct Parser<'a> {
    s: &'a [u16],
    i: usize,
    records: bool,
    /// Recently seen object keys (objects in JSON documents tend to repeat
    /// the same keys): reusing the string saves an allocation and makes
    /// shape lookups compare by identity.
    keys: Vec<Option<JsStr>>,
}

const KEY_CACHE: usize = 256;

fn is_ws(c: u16) -> bool {
    matches!(c, 0x09 | 0x0a | 0x0d | 0x20)
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && is_ws(self.s[self.i]) {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u16> {
        self.s.get(self.i).copied()
    }

    fn err(&self, vm: &mut Vm) -> Throw {
        match self.peek() {
            None => syntax_error(vm, "Unexpected end of JSON input"),
            Some(c) => syntax_error(
                vm,
                &format!(
                    "Unexpected token '{}' in JSON at position {}",
                    char::from_u32(u32::from(c)).unwrap_or('?'),
                    self.i
                ),
            ),
        }
    }

    fn expect_word(&mut self, vm: &mut Vm, w: &str) -> JsResult<()> {
        for b in w.bytes() {
            if self.peek() != Some(u16::from(b)) {
                return Err(self.err(vm));
            }
            self.i += 1;
        }
        Ok(())
    }

    fn value(&mut self, vm: &mut Vm) -> JsResult<Record> {
        vm.check_stack()?;
        self.ws();
        let start = self.i;
        let v = match self.peek() {
            Some(0x7b) => return self.object(vm),
            Some(0x5b) => return self.array(vm),
            Some(0x22) => Value::String(self.string(vm)?),
            Some(0x74) => {
                self.expect_word(vm, "true")?;
                Value::Bool(true)
            }
            Some(0x66) => {
                self.expect_word(vm, "false")?;
                Value::Bool(false)
            }
            Some(0x6e) => {
                self.expect_word(vm, "null")?;
                Value::Null
            }
            Some(c) if c == u16::from(b'-') || (0x30..=0x39).contains(&c) => {
                Value::Number(self.number(vm)?)
            }
            _ => return Err(self.err(vm)),
        };
        let source = self
            .records
            .then(|| JsStr::from_units(&self.s[start..self.i]));
        Ok(Record {
            value: v,
            source,
            ..Record::default()
        })
    }

    fn digits(&mut self) -> usize {
        let st = self.i;
        while self.peek().is_some_and(|c| (0x30..=0x39).contains(&c)) {
            self.i += 1;
        }
        self.i - st
    }

    fn number(&mut self, vm: &mut Vm) -> JsResult<f64> {
        let start = self.i;
        if self.peek() == Some(u16::from(b'-')) {
            self.i += 1;
        }
        match self.peek() {
            Some(0x30) => self.i += 1,
            Some(c) if (0x31..=0x39).contains(&c) => {
                self.digits();
            }
            _ => return Err(self.err(vm)),
        }
        if self.peek() == Some(u16::from(b'.')) {
            self.i += 1;
            if self.digits() == 0 {
                return Err(self.err(vm));
            }
        }
        if matches!(self.peek(), Some(0x65 | 0x45)) {
            self.i += 1;
            if matches!(self.peek(), Some(0x2b | 0x2d)) {
                self.i += 1;
            }
            if self.digits() == 0 {
                return Err(self.err(vm));
            }
        }
        let digits = &self.s[start..self.i];
        // Integers of up to 15 digits are exact in f64: no text round trip.
        let (neg, mag) = match digits.split_first() {
            Some((&0x2d, rest)) => (true, rest),
            _ => (false, digits),
        };
        if mag.len() <= 15 && mag.iter().all(|c| (0x30..=0x39).contains(c)) {
            let mut v: u64 = 0;
            for &c in mag {
                v = v * 10 + u64::from(c - 0x30);
            }
            let f = v as f64;
            return Ok(if neg { -f } else { f });
        }
        let text: String = digits.iter().map(|&c| c as u8 as char).collect();
        Ok(text.parse::<f64>().unwrap_or(f64::NAN))
    }

    fn hex4(&mut self, vm: &mut Vm) -> JsResult<u16> {
        let mut v = 0u16;
        for _ in 0..4 {
            let d = self
                .peek()
                .and_then(|c| char::from_u32(u32::from(c)))
                .and_then(|c| c.to_digit(16));
            let Some(d) = d else {
                return Err(self.err(vm));
            };
            v = v * 16 + d as u16;
            self.i += 1;
        }
        Ok(v)
    }

    /// An object key: like [`Parser::string`], through the key cache.
    fn key(&mut self, vm: &mut Vm) -> JsResult<JsStr> {
        let start = self.i + 1;
        let mut j = start;
        while let Some(&c) = self.s.get(j) {
            if c == 0x22 {
                let units = &self.s[start..j];
                let mut h: usize = units.len();
                for &u in units {
                    h = h.wrapping_mul(31).wrapping_add(usize::from(u));
                }
                let slot = h % KEY_CACHE;
                if let Some(k) = &self.keys[slot]
                    && k.units() == units
                {
                    self.i = j + 1;
                    return Ok(k.clone());
                }
                let k = JsStr::from_units(units);
                self.keys[slot] = Some(k.clone());
                self.i = j + 1;
                return Ok(k);
            }
            if c == 0x5c || c < 0x20 {
                break;
            }
            j += 1;
        }
        self.string(vm)
    }

    fn string(&mut self, vm: &mut Vm) -> JsResult<JsStr> {
        self.i += 1; // opening quote
        // Fast path: no escapes.
        let start = self.i;
        let mut j = start;
        while let Some(&c) = self.s.get(j) {
            if c == 0x22 {
                self.i = j + 1;
                return Ok(JsStr::from_units(&self.s[start..j]));
            }
            if c == 0x5c || c < 0x20 {
                break;
            }
            j += 1;
        }
        let mut out: Vec<u16> = self.s[start..j].to_vec();
        self.i = j;
        loop {
            let Some(c) = self.peek() else {
                return Err(syntax_error(vm, "Unterminated string in JSON"));
            };
            match c {
                0x22 => {
                    self.i += 1;
                    return Ok(JsStr::from_vec(out));
                }
                0x5c => {
                    self.i += 1;
                    let Some(e) = self.peek() else {
                        return Err(self.err(vm));
                    };
                    let u = match e {
                        0x22 => 0x22,
                        0x5c => 0x5c,
                        0x2f => 0x2f,
                        0x62 => 0x08,
                        0x66 => 0x0c,
                        0x6e => 0x0a,
                        0x72 => 0x0d,
                        0x74 => 0x09,
                        0x75 => {
                            self.i += 1;
                            out.push(self.hex4(vm)?);
                            continue;
                        }
                        _ => return Err(self.err(vm)),
                    };
                    self.i += 1;
                    out.push(u);
                }
                c if c < 0x20 => return Err(self.err(vm)),
                c => {
                    out.push(c);
                    self.i += 1;
                }
            }
        }
    }

    fn object(&mut self, vm: &mut Vm) -> JsResult<Record> {
        self.i += 1;
        let o = vm.new_object();
        let mut entries: Vec<(PropertyKey, Record)> = Vec::new();
        self.ws();
        if self.peek() == Some(0x7d) {
            self.i += 1;
        } else {
            loop {
                self.ws();
                if self.peek() != Some(0x22) {
                    return Err(self.err(vm));
                }
                let k = self.key(vm)?;
                self.ws();
                if self.peek() != Some(0x3a) {
                    return Err(self.err(vm));
                }
                self.i += 1;
                let r = self.value(vm)?;
                let key = PropertyKey::from_str_value(k);
                vm.create_data_property_or_throw(o, key.clone(), r.value.clone())?;
                if self.records {
                    entries.retain(|(k2, _)| *k2 != key);
                    entries.push((key, r));
                }
                self.ws();
                match self.peek() {
                    Some(0x2c) => self.i += 1,
                    Some(0x7d) => {
                        self.i += 1;
                        break;
                    }
                    _ => return Err(self.err(vm)),
                }
            }
        }
        Ok(Record {
            value: Value::Object(o),
            entries,
            ..Record::default()
        })
    }

    fn array(&mut self, vm: &mut Vm) -> JsResult<Record> {
        self.i += 1;
        let mut values = Vec::new();
        let mut elements = Vec::new();
        self.ws();
        if self.peek() == Some(0x5d) {
            self.i += 1;
        } else {
            loop {
                let r = self.value(vm)?;
                vm.root(&r.value);
                values.push(r.value.clone());
                if self.records {
                    elements.push(r);
                }
                self.ws();
                match self.peek() {
                    Some(0x2c) => self.i += 1,
                    Some(0x5d) => {
                        self.i += 1;
                        break;
                    }
                    _ => return Err(self.err(vm)),
                }
            }
        }
        let a = vm.new_array(values);
        Ok(Record {
            value: Value::Object(a),
            elements,
            ..Record::default()
        })
    }
}

/// Parses a complete JSON text.
fn parse_text(vm: &mut Vm, s: &[u16], records: bool) -> JsResult<Record> {
    let mut p = Parser {
        s,
        i: 0,
        records,
        keys: vec![None; KEY_CACHE],
    };
    let r = p.value(vm)?;
    p.ws();
    if p.i != s.len() {
        return Err(p.err(vm));
    }
    Ok(r)
}

/// JSON.parse ( text [ , reviver ] ) ([§25.5.1](https://tc39.es/ecma262/#sec-json.parse)).
fn parse(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let text = vm.to_string(&c.arg(0))?;
    let reviver = c.arg(1);
    let callable = vm.is_callable(&reviver);
    let rec = parse_text(vm, text.units(), callable)?;
    if !callable {
        return Ok(rec.value);
    }
    let root = vm.new_object();
    vm.create_data_property_or_throw(root, PropertyKey::from_static(""), rec.value.clone())?;
    internalize(vm, root, PropertyKey::from_static(""), &reviver, Some(&rec))
}

/// EnumerableOwnProperties(O, key).
fn enumerable_own_keys(vm: &mut Vm, o: ObjRef) -> JsResult<Vec<PropertyKey>> {
    let keys = vm.own_property_keys(o)?;
    let mut out = Vec::with_capacity(keys.len());
    for k in keys {
        if k.is_symbol() {
            continue;
        }
        if let Some(e) = vm.ordinary_own_enumerable(o, &k) {
            if e {
                out.push(k);
            }
        } else if let Some(d) = vm.get_own_property(o, &k)?
            && d.enumerable == Some(true)
        {
            out.push(k);
        }
    }
    Ok(out)
}

/// InternalizeJSONProperty ( holder, name, reviver, parseRecord )
/// ([§25.5.1.1](https://tc39.es/ecma262/#sec-internalizejsonproperty)).
fn internalize(
    vm: &mut Vm,
    holder: ObjRef,
    name: PropertyKey,
    reviver: &Value,
    rec: Option<&Record>,
) -> JsResult<Value> {
    vm.check_stack()?;
    let val = vm.get(holder, &name, &Value::Object(holder))?;
    vm.root(&val);
    let context = vm.new_object();
    let rec = rec.filter(|r| oxide_js_vm::conv::same_value(&r.value, &val));
    if let Some(r) = rec
        && !val.is_object()
        && let Some(src) = &r.source
    {
        vm.create_data_property_or_throw(
            context,
            PropertyKey::from_static("source"),
            Value::String(src.clone()),
        )?;
    }
    if let Value::Object(o) = val {
        if is_array(vm, &val)? {
            let len = vm.length_of_array_like(o)?;
            for i in 0..len {
                let prop = PropertyKey::from_u64(i as u64);
                let sub = rec.and_then(|r| r.elements.get(i));
                let ne = internalize(vm, o, prop.clone(), reviver, sub)?;
                if ne.is_undefined() {
                    vm.delete(o, &prop)?;
                } else {
                    vm.create_data_property(o, prop, ne)?;
                }
            }
        } else {
            let keys = enumerable_own_keys(vm, o)?;
            for k in keys {
                let sub =
                    rec.and_then(|r| r.entries.iter().find(|(k2, _)| *k2 == k).map(|(_, r)| r));
                let ne = internalize(vm, o, k.clone(), reviver, sub)?;
                if ne.is_undefined() {
                    vm.delete(o, &k)?;
                } else {
                    vm.create_data_property(o, k, ne)?;
                }
            }
        }
    }
    vm.call(
        reviver,
        Value::Object(holder),
        &[name.to_value(), val, Value::Object(context)],
    )
}

/// JSON.rawJSON ( text ) (source text access proposal).
fn raw_json(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = vm.to_string(&c.arg(0))?;
    let u = s.units();
    if u.is_empty() || is_ws(u[0]) || is_ws(u[u.len() - 1]) {
        return Err(syntax_error(vm, "Invalid value for JSON.rawJSON"));
    }
    if matches!(u[0], 0x5b | 0x7b) {
        return Err(syntax_error(
            vm,
            "JSON.rawJSON cannot create objects or arrays",
        ));
    }
    parse_text(vm, u, false)?;
    let o = vm.new_object_with(None, ObjectKind::Slots(RAW_JSON_TAG, Vec::new().into()));
    vm.define_value(o, "rawJSON", Value::String(s), attrs::ENUMERABLE);
    vm.prevent_extensions(o)?;
    Ok(Value::Object(o))
}

// ---------------------------------------------------------------------------
// Stringify (§25.5.2)

struct State {
    replacer: Option<Value>,
    props: Option<Vec<PropertyKey>>,
    stack: Vec<ObjRef>,
    indent: Vec<u16>,
    gap: Vec<u16>,
    out: Vec<u16>,
    /// The key `toJSON` (built once per call).
    to_json: PropertyKey,
}

/// JSON.stringify ( value [ , replacer [ , space ] ] ) ([§25.5.2](https://tc39.es/ecma262/#sec-json.stringify)).
fn stringify(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let value = c.arg(0);
    let replacer = c.arg(1);
    let mut space = c.arg(2);
    let mut st = State {
        replacer: None,
        props: None,
        stack: Vec::new(),
        indent: Vec::new(),
        gap: Vec::new(),
        out: Vec::new(),
        to_json: PropertyKey::from_static("toJSON"),
    };
    if let Value::Object(r) = replacer {
        if vm.is_callable(&replacer) {
            st.replacer = Some(replacer.clone());
        } else if is_array(vm, &replacer)? {
            let len = vm.length_of_array_like(r)?;
            let mut list: Vec<PropertyKey> = Vec::new();
            for k in 0..len {
                vm.tick(1)?;
                let v = vm.get(r, &PropertyKey::from_u64(k as u64), &replacer)?;
                let item = match &v {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(_) => Some(vm.to_string(&v)?),
                    Value::Object(o)
                        if matches!(
                            vm.obj_for_kind(*o).kind,
                            ObjectKind::String(_) | ObjectKind::Number(_)
                        ) =>
                    {
                        Some(vm.to_string(&v)?)
                    }
                    _ => None,
                };
                if let Some(s) = item {
                    let key = PropertyKey::from_str_value(s);
                    if !list.contains(&key) {
                        list.push(key);
                    }
                }
            }
            st.props = Some(list);
        }
    }
    if let Value::Object(o) = space {
        match vm.obj_for_kind(o).kind {
            ObjectKind::Number(_) => space = Value::Number(vm.to_number(&space)?),
            ObjectKind::String(_) => space = Value::String(vm.to_string(&space)?),
            _ => {}
        }
    }
    match &space {
        Value::Number(_) => {
            let n = vm.to_integer_or_infinity(&space)?.min(10.0);
            if n >= 1.0 {
                st.gap = vec![0x20; n as usize];
            }
        }
        Value::String(s) => st.gap = s.units()[..s.len().min(10)].to_vec(),
        _ => {}
    }
    let wrapper = vm.new_object();
    vm.create_data_property_or_throw(wrapper, PropertyKey::from_static(""), value)?;
    if serialize_property(vm, &mut st, PropertyKey::from_static(""), wrapper)? {
        if st.out.len() > oxide_js_vm::MAX_STRING_LEN {
            return Err(vm.range_error("Invalid string length"));
        }
        Ok(Value::String(JsStr::from_vec(st.out)))
    } else {
        Ok(Value::Undefined)
    }
}

/// SerializeJSONProperty ( state, key, holder ) ([§25.5.2.2](https://tc39.es/ecma262/#sec-serializejsonproperty)):
/// appends to `st.out`; returns `false` (writing nothing) for undefined.
fn serialize_property(
    vm: &mut Vm,
    st: &mut State,
    key: PropertyKey,
    holder: ObjRef,
) -> JsResult<bool> {
    vm.check_stack()?;
    let mut value = vm.get(holder, &key, &Value::Object(holder))?;
    if matches!(value, Value::Object(_) | Value::BigInt(_)) {
        let to_json = vm.get_v(&value, &st.to_json)?;
        if vm.is_callable(&to_json) {
            value = vm.call(&to_json, value.clone(), &[key.to_value()])?;
        }
    }
    if let Some(r) = &st.replacer {
        let r = r.clone();
        value = vm.call(&r, Value::Object(holder), &[key.to_value(), value])?;
    }
    if let Value::Object(o) = value {
        match &vm.obj_for_kind(o).kind {
            ObjectKind::Number(_) => value = Value::Number(vm.to_number(&value)?),
            ObjectKind::String(_) => value = Value::String(vm.to_string(&value)?),
            ObjectKind::Boolean(b) => value = Value::Bool(*b),
            ObjectKind::BigInt(b) => value = Value::BigInt(b.clone()),
            ObjectKind::Slots(RAW_JSON_TAG, _) => {
                let raw = vm.get(o, &PropertyKey::from_static("rawJSON"), &value)?;
                let s = vm.to_string(&raw)?;
                st.out.extend_from_slice(s.units());
                return Ok(true);
            }
            _ => {}
        }
    }
    match &value {
        Value::Null => st.out.extend("null".encode_utf16()),
        Value::Bool(true) => st.out.extend("true".encode_utf16()),
        Value::Bool(false) => st.out.extend("false".encode_utf16()),
        Value::String(s) => quote(&mut st.out, s.units()),
        Value::Number(n) => {
            if n.is_finite() {
                st.out
                    .extend_from_slice(oxide_js_vm::conv::number_to_jsstr(*n).units());
            } else {
                st.out.extend("null".encode_utf16());
            }
        }
        Value::BigInt(_) => return Err(vm.type_error("Do not know how to serialize a BigInt")),
        Value::Object(o) if !vm.is_callable(&value) => {
            let o = *o;
            if is_array(vm, &value)? {
                serialize_array(vm, st, o)?;
            } else {
                serialize_object(vm, st, o)?;
            }
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// QuoteJSONString ( value ) ([§25.5.2.3](https://tc39.es/ecma262/#sec-quotejsonstring)).
fn quote(out: &mut Vec<u16>, s: &[u16]) {
    out.push(0x22);
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        match c {
            0x08 => out.extend("\\b".encode_utf16()),
            0x09 => out.extend("\\t".encode_utf16()),
            0x0a => out.extend("\\n".encode_utf16()),
            0x0c => out.extend("\\f".encode_utf16()),
            0x0d => out.extend("\\r".encode_utf16()),
            0x22 => out.extend("\\\"".encode_utf16()),
            0x5c => out.extend("\\\\".encode_utf16()),
            c if c < 0x20 => out.extend(format!("\\u{c:04x}").encode_utf16()),
            0xd800..=0xdbff if s.get(i + 1).is_some_and(|n| (0xdc00..=0xdfff).contains(n)) => {
                out.push(c);
                out.push(s[i + 1]);
                i += 1;
            }
            0xd800..=0xdfff => out.extend(format!("\\u{c:04x}").encode_utf16()),
            c => out.push(c),
        }
        i += 1;
    }
    out.push(0x22);
}

fn check_cycle(vm: &mut Vm, st: &State, o: ObjRef) -> JsResult<()> {
    if st.stack.contains(&o) {
        return Err(vm.type_error("Converting circular structure to JSON"));
    }
    Ok(())
}

fn newline_indent(st: &mut State) {
    st.out.push(0x0a);
    let ind = st.indent.clone();
    st.out.extend_from_slice(&ind);
}

/// SerializeJSONObject ( state, value ) ([§25.5.2.5](https://tc39.es/ecma262/#sec-serializejsonobject)).
fn serialize_object(vm: &mut Vm, st: &mut State, o: ObjRef) -> JsResult<()> {
    check_cycle(vm, st, o)?;
    vm.root(&Value::Object(o));
    st.stack.push(o);
    let stepback = st.indent.len();
    let gap = st.gap.clone();
    st.indent.extend_from_slice(&gap);
    let keys = match &st.props {
        Some(p) => p.clone(),
        None => enumerable_own_keys(vm, o)?,
    };
    st.out.push(0x7b);
    let mut any = false;
    for k in keys {
        vm.tick(1)?;
        let mark = st.out.len();
        if any {
            st.out.push(0x2c);
        }
        if !gap.is_empty() {
            newline_indent(st);
        }
        quote(&mut st.out, k.to_js_string().units());
        st.out.push(0x3a);
        if !gap.is_empty() {
            st.out.push(0x20);
        }
        if serialize_property(vm, st, k, o)? {
            any = true;
        } else {
            st.out.truncate(mark);
        }
    }
    st.indent.truncate(stepback);
    if any && !gap.is_empty() {
        newline_indent(st);
    }
    st.out.push(0x7d);
    st.stack.pop();
    Ok(())
}

/// SerializeJSONArray ( state, value ) ([§25.5.2.6](https://tc39.es/ecma262/#sec-serializejsonarray)).
fn serialize_array(vm: &mut Vm, st: &mut State, o: ObjRef) -> JsResult<()> {
    check_cycle(vm, st, o)?;
    vm.root(&Value::Object(o));
    st.stack.push(o);
    let stepback = st.indent.len();
    let gap = st.gap.clone();
    st.indent.extend_from_slice(&gap);
    let len = vm.length_of_array_like(o)?;
    st.out.push(0x5b);
    for i in 0..len {
        vm.tick(1)?;
        if st.out.len() > oxide_js_vm::MAX_STRING_LEN {
            return Err(vm.range_error("Invalid string length"));
        }
        if i > 0 {
            st.out.push(0x2c);
        }
        if !gap.is_empty() {
            newline_indent(st);
        }
        if !serialize_property(vm, st, PropertyKey::from_u64(i as u64), o)? {
            st.out.extend("null".encode_utf16());
        }
    }
    st.indent.truncate(stepback);
    if len > 0 && !gap.is_empty() {
        newline_indent(st);
    }
    st.out.push(0x5d);
    st.stack.pop();
    Ok(())
}
