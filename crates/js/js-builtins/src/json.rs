//! The JSON object ([§25.5](https://tc39.es/ecma262/#sec-json-object)),
//! including the JSON.parse source text access proposal
//! (`JSON.rawJSON`, `JSON.isRawJSON`, reviver `context.source`).
//!
//! Raw JSON objects are `ObjectKind::Slots(RAW_JSON_TAG, [])`.

use std::rc::Rc;

use oxide_js_vm::shape::{ShapeId, attrs};
use oxide_js_vm::{
    CallCtx, ErrorType, JsResult, JsStr, ObjRef, ObjectKind, PropertyKey, Throw, Value, Vm,
};

use crate::object::{is_array, plain_shape};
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
    /// Recently seen object keys (objects in JSON documents tend to repeat
    /// the same keys): reusing the string saves an allocation and makes
    /// shape lookups compare by identity.
    keys: Vec<Option<JsStr>>,
    /// The values of the objects and arrays being read, outermost first
    /// (each is made, with all its values at once, when it ends).
    values: Vec<Value>,
    /// By nesting depth, the shape of the last object read there (0: none
    /// yet): the next one most likely has the same keys in the same order,
    /// which are then compared with the text in place. Only shapes whose
    /// keys have no character that JSON escapes.
    templates: Vec<ShapeId>,
    depth: usize,
}

const KEY_CACHE: usize = 256;

/// Whether `c` ends the plain run of a string literal's text: a quote, a
/// backslash or a control character.
#[inline]
fn is_special(c: u16) -> bool {
    c < 0x20 || c == 0x22 || c == 0x5c
}

fn is_ws(c: u16) -> bool {
    matches!(c, 0x09 | 0x0a | 0x0d | 0x20)
}

impl Parser<'_> {
    #[inline]
    fn ws(&mut self) {
        while self.i < self.s.len() && is_ws(self.s[self.i]) {
            self.i += 1;
        }
    }

    #[inline]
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

    /// A value, without parse records.
    fn value(&mut self, vm: &mut Vm) -> JsResult<Value> {
        self.ws();
        match self.peek() {
            Some(0x7b) => self.object(vm),
            Some(0x5b) => self.array(vm),
            _ => self.scalar(vm),
        }
    }

    /// A value that is not an object or an array.
    fn scalar(&mut self, vm: &mut Vm) -> JsResult<Value> {
        Ok(match self.peek() {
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
        })
    }

    /// A value with its parse record (for a reviver).
    fn record(&mut self, vm: &mut Vm) -> JsResult<Record> {
        vm.check_stack()?;
        self.ws();
        match self.peek() {
            Some(0x7b) => {
                self.i += 1;
                let o = vm.new_object();
                let mut entries = Vec::new();
                self.ws();
                if self.peek() == Some(0x7d) {
                    self.i += 1;
                } else {
                    self.members(vm, o, Some(&mut entries))?;
                }
                Ok(Record {
                    value: Value::Object(o),
                    entries,
                    ..Record::default()
                })
            }
            Some(0x5b) => self.array_record(vm),
            _ => {
                let start = self.i;
                let value = self.scalar(vm)?;
                Ok(Record {
                    value,
                    source: Some(JsStr::from_units(&self.s[start..self.i])),
                    ..Record::default()
                })
            }
        }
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
            if is_special(c) {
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
        let rest = &self.s[start..];
        let j = start
            + rest
                .iter()
                .position(|&c| is_special(c))
                .unwrap_or(rest.len());
        if self.s.get(j) == Some(&0x22) {
            self.i = j + 1;
            return Ok(JsStr::from_units(&self.s[start..j]));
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

    /// The `"key":` at the cursor, if its key is exactly `key` (which has
    /// no character that JSON escapes): moves past the colon.
    #[inline]
    fn follow_key(&mut self, key: &PropertyKey) -> bool {
        let PropertyKey::String(k) = key else {
            return false;
        };
        let k = k.units();
        let start = self.i + 1;
        let end = start + k.len();
        if self.peek() != Some(0x22) || self.s.get(end) != Some(&0x22) || self.s[start..end] != *k {
            return false;
        }
        let at = self.i;
        self.i = end + 1;
        self.ws();
        if self.peek() != Some(0x3a) {
            // The error is reported by the general path.
            self.i = at;
            return false;
        }
        self.i += 1;
        true
    }

    /// The colon after a key.
    fn colon(&mut self, vm: &mut Vm) -> JsResult<()> {
        self.ws();
        if self.peek() != Some(0x3a) {
            return Err(self.err(vm));
        }
        self.i += 1;
        Ok(())
    }

    /// After a member or an element: whether another one follows (`end`:
    /// the closing bracket).
    #[inline]
    fn more(&mut self, vm: &mut Vm, end: u16) -> JsResult<bool> {
        self.ws();
        match self.peek() {
            Some(0x2c) => {
                self.i += 1;
                Ok(true)
            }
            Some(c) if c == end => {
                self.i += 1;
                Ok(false)
            }
            _ => Err(self.err(vm)),
        }
    }

    /// An object. Its values are collected first and the object is made
    /// with its final shape, instead of passing through one shape per
    /// property. Reading the text runs no script, so nothing can see the
    /// difference.
    fn object(&mut self, vm: &mut Vm) -> JsResult<Value> {
        vm.check_stack()?;
        self.i += 1;
        self.ws();
        if self.peek() == Some(0x7d) {
            self.i += 1;
            return Ok(Value::Object(vm.new_object()));
        }
        let base = self.values.len();
        let depth = self.depth;
        self.depth += 1;
        if self.templates.len() <= depth {
            self.templates.resize(depth + 1, 0);
        }
        let template = self.templates[depth];
        // While the keys are those of the template.
        let mut following = template != 0;
        let mut shape: ShapeId = 0;
        // Whether every key was written without escapes.
        let mut simple = true;
        loop {
            self.ws();
            let n = self.values.len() - base;
            if following {
                if let Some((k, _)) = vm.shapes.shape_props(template).get(n)
                    && self.follow_key(k)
                {
                    let v = self.value(vm)?;
                    self.values.push(v);
                    if self.more(vm, 0x7d)? {
                        continue;
                    }
                    break;
                }
                following = false;
                shape = prefix_shape(vm, template, n);
            }
            if self.peek() != Some(0x22) {
                return Err(self.err(vm));
            }
            let start = self.i;
            let k = self.key(vm)?;
            // (Two quotes and the key itself: no escape in it.)
            simple &= self.i - start == k.len() + 2;
            let key = PropertyKey::from_str_value(k);
            let at = if matches!(key, PropertyKey::Index(_)) {
                None
            } else if let Some((i, _)) = vm.shapes.own_slot(shape, &key) {
                // A repeated key: the last value counts, in the first place.
                Some(i as usize)
            } else {
                vm.shapes.add_shape(shape, &key, attrs::WEC).map(|to| {
                    shape = to;
                    n
                })
            };
            let Some(at) = at else {
                // An element, or more properties than a shape has: the
                // object as it is so far, then its other members.
                self.i = start;
                let o = record_object(vm, shape, &self.values[base..])?;
                self.values.truncate(base);
                self.members(vm, o, None)?;
                self.depth = depth;
                return Ok(Value::Object(o));
            };
            self.colon(vm)?;
            let v = self.value(vm)?;
            if at == n {
                self.values.push(v);
            } else {
                self.values[base + at] = v;
            }
            if !self.more(vm, 0x7d)? {
                break;
            }
        }
        let n = self.values.len() - base;
        if following {
            shape = prefix_shape(vm, template, n);
        }
        if simple {
            self.templates[depth] = shape;
        }
        let o = record_object(vm, shape, &self.values[base..])?;
        self.values.truncate(base);
        self.depth = depth;
        Ok(Value::Object(o))
    }

    /// The members of `o` from the cursor (at a key) to the closing brace,
    /// each defined on its own; with `entries`, also their parse records.
    fn members(
        &mut self,
        vm: &mut Vm,
        o: ObjRef,
        mut entries: Option<&mut Vec<(PropertyKey, Record)>>,
    ) -> JsResult<()> {
        loop {
            self.ws();
            if self.peek() != Some(0x22) {
                return Err(self.err(vm));
            }
            let k = self.key(vm)?;
            self.colon(vm)?;
            let key = PropertyKey::from_str_value(k);
            if let Some(entries) = &mut entries {
                let r = self.record(vm)?;
                vm.create_data_property_or_throw(o, key.clone(), r.value.clone())?;
                entries.retain(|(k2, _)| *k2 != key);
                entries.push((key, r));
            } else {
                let v = self.value(vm)?;
                vm.create_data_property_or_throw(o, key, v)?;
            }
            if !self.more(vm, 0x7d)? {
                return Ok(());
            }
        }
    }

    fn array(&mut self, vm: &mut Vm) -> JsResult<Value> {
        vm.check_stack()?;
        self.i += 1;
        let base = self.values.len();
        self.ws();
        if self.peek() == Some(0x5d) {
            self.i += 1;
        } else {
            self.depth += 1;
            loop {
                let v = self.value(vm)?;
                self.values.push(v);
                if !self.more(vm, 0x5d)? {
                    break;
                }
            }
            self.depth -= 1;
        }
        let a = vm.new_array(self.values.split_off(base));
        Ok(Value::Object(a))
    }

    fn array_record(&mut self, vm: &mut Vm) -> JsResult<Record> {
        self.i += 1;
        let mut values = Vec::new();
        let mut elements = Vec::new();
        self.ws();
        if self.peek() == Some(0x5d) {
            self.i += 1;
        } else {
            loop {
                let r = self.record(vm)?;
                values.push(r.value.clone());
                elements.push(r);
                if !self.more(vm, 0x5d)? {
                    break;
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

/// The canonical shape with the first `n` properties of canonical shape
/// `shape` (a template: writable, enumerable, configurable data
/// properties, fewer than a shape may have).
fn prefix_shape(vm: &mut Vm, shape: ShapeId, n: usize) -> ShapeId {
    if n == vm.shapes.shape_props(shape).len() {
        return shape;
    }
    let mut s = 0;
    for i in 0..n {
        let key = vm.shapes.shape_props(shape)[i].0.clone();
        s = vm.shapes.transition_to(s, &key, attrs::WEC);
    }
    s
}

/// A new object with the properties of canonical shape `shape` and
/// `values`.
fn record_object(vm: &mut Vm, shape: ShapeId, values: &[Value]) -> JsResult<ObjRef> {
    if let Some(o) = vm.new_record(shape, values) {
        return Ok(o);
    }
    let o = vm.new_object();
    for (i, v) in values.iter().enumerate() {
        let key = vm.shapes.shape_props(shape)[i].0.clone();
        vm.create_data_property_or_throw(o, key, v.clone())?;
    }
    Ok(o)
}

/// Parses a complete JSON text with `read`.
fn parse_text<T>(
    vm: &mut Vm,
    s: &[u16],
    read: impl FnOnce(&mut Parser<'_>, &mut Vm) -> JsResult<T>,
) -> JsResult<T> {
    let mut p = Parser {
        s,
        i: 0,
        keys: vec![None; KEY_CACHE],
        values: Vec::new(),
        templates: Vec::new(),
        depth: 0,
    };
    let r = read(&mut p, vm)?;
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
    if !vm.is_callable(&reviver) {
        return parse_text(vm, text.units(), |p, vm| p.value(vm));
    }
    let rec = parse_text(vm, text.units(), |p, vm| p.record(vm))?;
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
    parse_text(vm, u, |p, vm| p.value(vm))?;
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
    /// Shapes of objects found to have no `toJSON`, own or inherited, since
    /// script last ran ([`State::script_ran`]).
    no_to_json: Vec<ShapeId>,
    /// The quoted keys of the record shapes met so far.
    records: Vec<RecordKeys>,
}

impl State {
    /// Script may have run: what is known about prototypes is void.
    fn script_ran(&mut self) {
        self.no_to_json.clear();
    }

    /// Whether `o` has no `toJSON`, own or inherited, as far as that is
    /// known without running script or asking an exotic object.
    fn lacks_to_json(&mut self, vm: &Vm, o: ObjRef) -> bool {
        if !matches!(
            vm.obj_for_kind(o).kind,
            ObjectKind::Ordinary | ObjectKind::Array { .. }
        ) {
            return false;
        }
        // (A shape names its objects' prototype.)
        let shape = vm.obj(o).props.shape();
        if let Some(s) = shape
            && self.no_to_json.contains(&s)
        {
            return true;
        }
        let lacks = vm.plain_chain_lacks(o, &self.to_json);
        if lacks && let Some(s) = shape {
            if self.no_to_json.len() >= MAX_REMEMBERED {
                self.no_to_json.clear();
            }
            self.no_to_json.push(s);
        }
        lacks
    }

    /// The index in `records` of the quoted keys of `shape`, when all its
    /// properties are enumerable data properties with string keys.
    fn record_keys(&mut self, vm: &Vm, shape: ShapeId) -> Option<usize> {
        if let Some(i) = self.records.iter().position(|r| r.shape == shape) {
            return Some(i);
        }
        let props = vm.shapes.shape_props(shape);
        if props.iter().any(|(k, a)| {
            k.is_symbol() || *a & (attrs::ENUMERABLE | attrs::ACCESSOR) != attrs::ENUMERABLE
        }) {
            return None;
        }
        let mut quoted = Vec::new();
        let mut ends = Vec::with_capacity(props.len());
        for (k, _) in props {
            quote(&mut quoted, k.to_js_string().units());
            ends.push(quoted.len());
        }
        if self.records.len() >= MAX_REMEMBERED {
            self.records.clear();
        }
        self.records.push(RecordKeys {
            shape,
            quoted: quoted.into(),
            ends: ends.into(),
        });
        Some(self.records.len() - 1)
    }

    /// What comes before a member or an element (`first`: of its object or
    /// array).
    fn separate(&mut self, first: bool) {
        if !first {
            self.out.push(0x2c);
        }
        if !self.gap.is_empty() {
            newline_indent(self);
        }
    }

    /// The colon after a key.
    fn colon(&mut self) {
        self.out.push(0x3a);
        if !self.gap.is_empty() {
            self.out.push(0x20);
        }
    }
}

/// Most entries of [`State::no_to_json`] and [`State::records`].
const MAX_REMEMBERED: usize = 16;

/// The keys of a shape, as `JSON.stringify` writes them.
struct RecordKeys {
    shape: ShapeId,
    /// Every key, quoted, one after the other.
    quoted: Rc<[u16]>,
    /// Where each one ends in `quoted`.
    ends: Rc<[usize]>,
}

/// The name a value is serialized under; a value only where script sees it.
#[derive(Clone, Copy)]
enum Name<'a> {
    Key(&'a PropertyKey),
    Index(usize),
    /// The property at a position of a shape.
    At(ShapeId, usize),
}

impl Name<'_> {
    fn to_value(self, vm: &Vm) -> Value {
        match self {
            Name::Key(k) => k.to_value(),
            Name::Index(i) => PropertyKey::from_u64(i as u64).to_value(),
            Name::At(shape, pos) => vm.shapes.shape_props(shape)[pos].0.to_value(),
        }
    }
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
        no_to_json: Vec::new(),
        records: Vec::new(),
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
    if serialize_property(vm, &mut st, &PropertyKey::from_static(""), wrapper)? {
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
    key: &PropertyKey,
    holder: ObjRef,
) -> JsResult<bool> {
    let value = vm.get(holder, key, &Value::Object(holder))?;
    // (A getter, a proxy, ...)
    st.script_ran();
    serialize_value(vm, st, value, Name::Key(key), holder)
}

/// SerializeJSONProperty after its first step: `value` is the property
/// `name` of `holder`.
fn serialize_value(
    vm: &mut Vm,
    st: &mut State,
    mut value: Value,
    name: Name<'_>,
    holder: ObjRef,
) -> JsResult<bool> {
    let ask = match &value {
        Value::Object(o) => !st.lacks_to_json(vm, *o),
        Value::BigInt(_) => true,
        _ => false,
    };
    if ask {
        let to_json = vm.get_v(&value, &st.to_json)?;
        if vm.is_callable(&to_json) {
            let name = name.to_value(vm);
            value = vm.call(&to_json, value.clone(), &[name])?;
        }
        st.script_ran();
    }
    if let Some(r) = &st.replacer {
        let r = r.clone();
        let name = name.to_value(vm);
        value = vm.call(&r, Value::Object(holder), &[name, value])?;
        st.script_ran();
    }
    if let Value::Object(o) = value {
        match &vm.obj_for_kind(o).kind {
            ObjectKind::Number(_) => {
                value = Value::Number(vm.to_number(&value)?);
                st.script_ran();
            }
            ObjectKind::String(_) => {
                value = Value::String(vm.to_string(&value)?);
                st.script_ran();
            }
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
                write_number(&mut st.out, *n);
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

/// Appends Number::toString of finite `n`.
fn write_number(out: &mut Vec<u16>, n: f64) {
    // Small integers (ids, counts) without making a string.
    if n.fract() == 0.0 && n.abs() < 1e9 {
        let mut x = n.abs() as u32;
        let mut buf = [0u16; 10];
        let mut i = buf.len();
        loop {
            i -= 1;
            buf[i] = u16::from(b'0') + (x % 10) as u16;
            x /= 10;
            if x == 0 {
                break;
            }
        }
        // (-0 is written "0".)
        if n < 0.0 {
            out.push(u16::from(b'-'));
        }
        out.extend_from_slice(&buf[i..]);
        return;
    }
    out.extend_from_slice(oxide_js_vm::conv::number_to_jsstr(n).units());
}

/// QuoteJSONString ( value ) ([§25.5.2.3](https://tc39.es/ecma262/#sec-quotejsonstring)).
fn quote(out: &mut Vec<u16>, s: &[u16]) {
    out.push(0x22);
    let mut i = 0;
    while i < s.len() {
        // Text that needs no escape is copied as it is.
        let run = s[i..]
            .iter()
            .position(|&c| is_special(c) || (0xd800..=0xdfff).contains(&c))
            .unwrap_or(s.len() - i);
        out.extend_from_slice(&s[i..i + run]);
        i += run;
        let Some(&c) = s.get(i) else { break };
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
    vm.check_stack()?;
    check_cycle(vm, st, o)?;
    vm.root(&Value::Object(o));
    st.stack.push(o);
    let stepback = st.indent.len();
    let gap = st.gap.clone();
    st.indent.extend_from_slice(&gap);
    st.out.push(0x7b);
    let any = match record_shape(vm, st, o) {
        Some((shape, keys)) => serialize_record(vm, st, o, shape, keys)?,
        None => serialize_members(vm, st, o)?,
    };
    st.indent.truncate(stepback);
    if any && !gap.is_empty() {
        newline_indent(st);
    }
    st.out.push(0x7d);
    st.stack.pop();
    Ok(())
}

/// The shape of `o` and the index of its keys ([`State::record_keys`]) when
/// all of its properties are written and are plain data properties.
fn record_shape(vm: &Vm, st: &mut State, o: ObjRef) -> Option<(ShapeId, usize)> {
    if st.props.is_some() {
        return None;
    }
    let shape = plain_shape(vm, o)?;
    let keys = st.record_keys(vm, shape)?;
    Some((shape, keys))
}

/// The members of `o`, which has `shape` with the keys `keys`; returns
/// whether there was any.
fn serialize_record(
    vm: &mut Vm,
    st: &mut State,
    o: ObjRef,
    shape: ShapeId,
    keys: usize,
) -> JsResult<bool> {
    // (`records` may change while the values are written.)
    let (quoted, ends) = {
        let k = &st.records[keys];
        (k.quoted.clone(), k.ends.clone())
    };
    vm.tick(ends.len() as u64)?;
    let mut any = false;
    let mut start = 0;
    for (pos, &end) in ends.iter().enumerate() {
        let mark = st.out.len();
        st.separate(!any);
        st.out.extend_from_slice(&quoted[start..end]);
        start = end;
        st.colon();
        // The keys are those the object had at the start. While it keeps
        // the shape (a `toJSON` or a getter further down may change it),
        // the value is in the slot the shape says.
        let value = if plain_shape(vm, o) == Some(shape) {
            vm.named_slot_value(o, vm.shapes.shape_slot(shape, pos as u32))
        } else {
            None
        };
        let written = match value {
            Some(v) => serialize_value(vm, st, v, Name::At(shape, pos), o)?,
            None => {
                let key = vm.shapes.shape_props(shape)[pos].0.clone();
                serialize_property(vm, st, &key, o)?
            }
        };
        if written {
            any = true;
        } else {
            st.out.truncate(mark);
        }
    }
    Ok(any)
}

/// The members of `o`, whatever it is; returns whether there was any.
fn serialize_members(vm: &mut Vm, st: &mut State, o: ObjRef) -> JsResult<bool> {
    let keys = match &st.props {
        Some(p) => p.clone(),
        None => {
            let keys = enumerable_own_keys(vm, o)?;
            st.script_ran();
            keys
        }
    };
    let mut any = false;
    for k in keys {
        vm.tick(1)?;
        let mark = st.out.len();
        st.separate(!any);
        quote(&mut st.out, k.to_js_string().units());
        st.colon();
        if serialize_property(vm, st, &k, o)? {
            any = true;
        } else {
            st.out.truncate(mark);
        }
    }
    Ok(any)
}

/// SerializeJSONArray ( state, value ) ([§25.5.2.6](https://tc39.es/ecma262/#sec-serializejsonarray)).
fn serialize_array(vm: &mut Vm, st: &mut State, o: ObjRef) -> JsResult<()> {
    vm.check_stack()?;
    check_cycle(vm, st, o)?;
    vm.root(&Value::Object(o));
    st.stack.push(o);
    let stepback = st.indent.len();
    let gap = st.gap.clone();
    st.indent.extend_from_slice(&gap);
    let len = vm.length_of_array_like(o)?;
    if !matches!(vm.obj_for_kind(o).kind, ObjectKind::Array { .. }) {
        st.script_ran();
    }
    st.out.push(0x5b);
    for i in 0..len {
        vm.tick(1)?;
        if st.out.len() > oxide_js_vm::MAX_STRING_LEN {
            return Err(vm.range_error("Invalid string length"));
        }
        st.separate(i == 0);
        let written = match array_element(vm, o, i) {
            Some(v) => serialize_value(vm, st, v, Name::Index(i), o)?,
            None => serialize_property(vm, st, &PropertyKey::from_u64(i as u64), o)?,
        };
        if !written {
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

/// Element `i` of `o` if it is an Array that has it as a plain element.
fn array_element(vm: &Vm, o: ObjRef, i: usize) -> Option<Value> {
    let ob = vm.obj_for_kind(o);
    if !matches!(ob.kind, ObjectKind::Array { .. }) {
        return None;
    }
    let r = ob.props.dense()?.get(i).filter(|r| !r.is_empty())?;
    Some(vm.val(r))
}
