//! The DevTools protocol's `Runtime` domain for a page's realm: remote
//! objects (handles to JS values, with previews), `Runtime.evaluate`,
//! `callFunctionOn`, `getProperties`, object release, and the
//! `consoleAPICalled` / `exceptionThrown` events.
//!
//! The object table lives in the page's [`crate::state::LoopState`]
//! (traced by the GC hooks), so handles stay valid as long as the document
//! does and are released with it on navigation. Object ids name the
//! execution context (`<context>.<n>`): an id of an older document is
//! reported as not found.
//!
//! Descriptions and previews never run page code: they read internal
//! slots and own data properties only (getters show as accessors), like
//! V8's inspector. Only commands that evaluate code (`evaluate`,
//! `callFunctionOn`) run scripts.

use std::collections::HashMap;
use std::fmt::Write as _;

use oxide_js::vm::eval::ScriptError;
use oxide_js::vm::object::PromiseState;
use serde_json::{Map, json};

use crate::rt::{CallCtx, JsResult, ObjRef, ObjectKind, PropertyKey, Throw, Value, Vm};
use crate::state::{Env, env};

/// Most objects kept in the table (older handles are released first).
const MAX_OBJECTS: usize = 100_000;
/// Properties shown in an object's preview.
const PREVIEW_PROPERTIES: usize = 5;
/// Elements shown in an array's preview.
const PREVIEW_INDEXES: usize = 100;
/// Most properties `getProperties` returns.
const MAX_PROPERTIES: usize = 10_000;
/// Deepest value returned with `returnByValue`.
const MAX_BY_VALUE_DEPTH: u32 = 100;

/// A command's error: code and message.
pub type RpcError = (i64, String);

/// JSON values (the protocol's params and results).
pub use serde_json::Value as Json;

/// Parses command parameters (a JSON object).
pub fn parse(params: &str) -> Option<Json> {
    serde_json::from_str::<Json>(params)
        .ok()
        .filter(Json::is_object)
}

/// The per-page inspector state.
#[derive(Debug, Default)]
pub struct Inspector {
    /// `Runtime.enable` is in effect: console calls and exceptions are
    /// reported.
    pub enabled: bool,
    /// The execution context id of the page's main world.
    pub context: u64,
    objects: HashMap<u64, (Value, Option<String>)>,
    next_object: u64,
    next_exception: u64,
    /// Events for the browser (method, params).
    events: Vec<(String, Json)>,
    /// Replies that completed later (`awaitPromise`).
    replies: Vec<(u64, Result<Json, RpcError>)>,
    /// Console API calls are being reported (suppresses the `Log` entry of
    /// the same message).
    in_console_call: bool,
}

impl Inspector {
    /// The values the table keeps alive (for the GC hooks).
    pub fn values(&self) -> impl Iterator<Item = &Value> {
        self.objects.values().map(|(v, _)| v)
    }
}

/// Turns reporting on (`Some(context)`) or off for the page.
pub fn set_enabled(vm: &Vm, context: Option<u64>) {
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    match context {
        Some(c) => {
            st.inspector.enabled = true;
            st.inspector.context = c;
        }
        None => {
            st.inspector.enabled = false;
            st.inspector.objects.clear();
        }
    }
}

/// Whether reporting is on.
pub fn enabled(vm: &Vm) -> bool {
    env(vm).state.borrow().inspector.enabled
}

/// Takes the events and late replies for the browser.
#[allow(clippy::type_complexity)]
pub fn take_out(vm: &Vm) -> (Vec<(String, Json)>, Vec<(u64, Result<Json, RpcError>)>) {
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    (
        std::mem::take(&mut st.inspector.events),
        std::mem::take(&mut st.inspector.replies),
    )
}

fn push_event(vm: &Vm, method: &str, params: Json) {
    push_event_of(&env(vm), method, params);
}

fn push_event_of(env: &Env, method: &str, params: Json) {
    let mut st = env.state.borrow_mut();
    if st.inspector.events.len() < 10_000 {
        st.inspector.events.push((method.to_owned(), params));
    }
}

fn context(vm: &Vm) -> u64 {
    env(vm).state.borrow().inspector.context
}

/// Milliseconds since the epoch (CDP `Timestamp` of console events).
fn wall_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

// ------------------------------------------------------------ object table

fn register(vm: &Vm, v: &Value, group: Option<&str>) -> String {
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    let ctx = st.inspector.context;
    let ins = &mut st.inspector;
    ins.next_object += 1;
    let id = ins.next_object;
    if ins.objects.len() >= MAX_OBJECTS {
        let oldest = ins.objects.keys().min().copied();
        if let Some(o) = oldest {
            ins.objects.remove(&o);
        }
    }
    ins.objects
        .insert(id, (v.clone(), group.map(str::to_owned)));
    format!("{ctx}.{id}")
}

fn lookup(vm: &Vm, object_id: &str) -> Option<Value> {
    let (ctx, n) = object_id.split_once('.')?;
    let env = env(vm);
    let st = env.state.borrow();
    if ctx.parse::<u64>().ok()? != st.inspector.context {
        return None;
    }
    st.inspector
        .objects
        .get(&n.parse::<u64>().ok()?)
        .map(|(v, _)| v.clone())
}

fn not_found() -> RpcError {
    (-32000, "Could not find object with given id".into())
}

// ------------------------------------------------------------ descriptions

fn js_string(vm: &mut Vm, v: &Value) -> String {
    match vm.to_string(v) {
        Ok(s) => s.to_rust_string(),
        Err(_) => String::new(),
    }
}

/// `name` of a function object (own data property only).
fn function_name(vm: &Vm, f: ObjRef) -> String {
    vm.ordinary_get_own(f, &PropertyKey::from_static("name"))
        .and_then(|d| d.value)
        .and_then(|v| v.as_str().map(|s| s.to_rust_string()))
        .unwrap_or_default()
}

/// The constructor name of an ordinary object, read from data properties
/// of its prototype chain (`constructor.name`).
fn constructor_name(vm: &Vm, o: ObjRef) -> Option<String> {
    let mut cur = vm.obj(o).proto();
    for _ in 0..32 {
        let p = cur?;
        if let Some(Value::Object(c)) = vm
            .ordinary_get_own(p, &PropertyKey::from_static("constructor"))
            .and_then(|d| d.value)
        {
            let n = function_name(vm, c);
            if !n.is_empty() {
                return Some(n);
            }
        }
        cur = vm.obj(p).proto();
    }
    None
}

/// An element's description as Chrome shows it: `div#id.a.b`.
fn node_description(vm: &Vm, node: rustomium_dom::NodeId) -> String {
    let env = env(vm);
    let Ok(dom) = env.dom.try_borrow() else {
        return "Node".into();
    };
    if !dom.contains(node) {
        return "Node".into();
    }
    use rustomium_dom::NodeData;
    match dom.data(node) {
        NodeData::Element(e) => {
            let mut s = e.qualified_name();
            if let Some(id) = dom.get_attribute(node, "id").filter(|i| !i.is_empty()) {
                let _ = write!(s, "#{id}");
            }
            if let Some(class) = dom.get_attribute(node, "class") {
                for c in class.split_ascii_whitespace() {
                    let _ = write!(s, ".{c}");
                }
            }
            s
        }
        NodeData::Document(_) => "#document".into(),
        NodeData::Text(_) => "#text".into(),
        NodeData::Comment(_) => "#comment".into(),
        NodeData::DocumentFragment { .. } => "#document-fragment".into(),
        NodeData::DocumentType { name, .. } => format!("<!DOCTYPE {name}>"),
        _ => "Node".into(),
    }
}

/// `subtype`, `className` and `description` of an object.
fn describe_object(vm: &mut Vm, o: ObjRef) -> (Option<&'static str>, String, String) {
    enum K {
        Array(u32),
        Error,
        Date(f64),
        RegExp(String),
        Map(usize, &'static str),
        Set(usize, &'static str),
        Promise,
        Proxy,
        Typed(&'static str, Option<usize>),
        Buffer(usize, bool),
        DataView,
        Generator,
        Host(&'static str, Option<u64>),
        Boxed(&'static str, Value),
        Arguments,
        Other,
    }
    let k = match &vm.obj_for_kind(o).kind {
        ObjectKind::Array { length, .. } => K::Array(*length),
        ObjectKind::Error(_) => K::Error,
        ObjectKind::Date(t) => K::Date(*t),
        ObjectKind::RegExp(r) => K::RegExp(format!(
            "/{}/{}",
            r.source.to_rust_string(),
            r.flags.to_rust_string()
        )),
        ObjectKind::Map(m) => K::Map(m.size, "Map"),
        ObjectKind::WeakMap(m) => K::Map(m.size, "WeakMap"),
        ObjectKind::Set(m) => K::Set(m.size, "Set"),
        ObjectKind::WeakSet(m) => K::Set(m.size, "WeakSet"),
        ObjectKind::Promise(_) => K::Promise,
        ObjectKind::Proxy(_) => K::Proxy,
        ObjectKind::TypedArray(t) => K::Typed(t.kind.name(), t.length),
        ObjectKind::ArrayBuffer(b) => K::Buffer(b.bytes.len(), b.shared),
        ObjectKind::DataView(_) => K::DataView,
        ObjectKind::Coroutine(_) => K::Generator,
        ObjectKind::Host(h) => K::Host(h.class.name, crate::rt::wrap::external_of(h)),
        ObjectKind::Boolean(b) => K::Boxed("Boolean", Value::Bool(*b)),
        ObjectKind::Number(n) => K::Boxed("Number", Value::Number(*n)),
        ObjectKind::String(s) => K::Boxed("String", Value::String(s.clone())),
        ObjectKind::Arguments(_) => K::Arguments,
        _ => K::Other,
    };
    match k {
        K::Array(n) => (Some("array"), "Array".into(), format!("Array({n})")),
        K::Arguments => (Some("array"), "Arguments".into(), "Arguments".into()),
        K::Error => {
            let header = vm.error_header(o);
            let class = header
                .split(':')
                .next()
                .filter(|c| !c.is_empty() && !c.contains(' '))
                .unwrap_or("Error")
                .to_owned();
            let stack = vm
                .error_stack_string(o)
                .map(|s| s.to_rust_string())
                .filter(|s| !s.is_empty())
                .unwrap_or(header);
            (Some("error"), class, stack)
        }
        K::Date(t) => (Some("date"), "Date".into(), date_string(t)),
        K::RegExp(s) => (Some("regexp"), "RegExp".into(), s),
        K::Map(n, c) => (
            Some(if c == "Map" { "map" } else { "weakmap" }),
            c.into(),
            format!("{c}({n})"),
        ),
        K::Set(n, c) => (
            Some(if c == "Set" { "set" } else { "weakset" }),
            c.into(),
            format!("{c}({n})"),
        ),
        K::Promise => (Some("promise"), "Promise".into(), "Promise".into()),
        K::Proxy => (Some("proxy"), "Object".into(), "Proxy(Object)".into()),
        K::Typed(name, len) => (
            Some("typedarray"),
            name.into(),
            match len {
                Some(n) => format!("{name}({n})"),
                None => name.into(),
            },
        ),
        K::Buffer(n, shared) => {
            let c = if shared {
                "SharedArrayBuffer"
            } else {
                "ArrayBuffer"
            };
            (Some("arraybuffer"), c.into(), format!("{c}({n})"))
        }
        K::DataView => (Some("dataview"), "DataView".into(), "DataView".into()),
        K::Generator => (Some("generator"), "Generator".into(), "Generator".into()),
        K::Host(class, external) => {
            let is_node = crate::rt::wrap::node_of_value(vm, &Value::Object(o)).is_some();
            match (is_node, external) {
                (true, Some(bits)) => (
                    Some("node"),
                    class.into(),
                    node_description(vm, rustomium_dom::NodeId::from_bits(bits)),
                ),
                _ => (None, class.into(), class.into()),
            }
        }
        K::Boxed(class, prim) => {
            let s = js_string(vm, &prim);
            (None, class.into(), format!("{class}({s})"))
        }
        K::Other => {
            let class = constructor_name(vm, o).unwrap_or_else(|| "Object".into());
            (None, class.clone(), class)
        }
    }
}

/// A date as an ISO string (no page code; `Invalid Date` for NaN).
fn date_string(t: f64) -> String {
    if !t.is_finite() {
        return "Invalid Date".into();
    }
    let ms = t as i64;
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    // Civil from days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600_000,
        rem / 60_000 % 60,
        rem / 1000 % 60,
        rem % 1000
    )
}

fn function_description(vm: &Vm, f: ObjRef) -> String {
    match &vm.obj_for_kind(f).kind {
        ObjectKind::Function(d) => d.code.source_text().to_owned(),
        _ => {
            let n = function_name(vm, f);
            let n = if n
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
            {
                n
            } else {
                String::new()
            };
            format!("function {n}() {{ [native code] }}")
        }
    }
}

/// A finite number as JSON: integers without a fraction (`3`, not `3.0`),
/// as V8's inspector writes them.
fn number(n: f64) -> Json {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 && !(n == 0.0 && n.is_sign_negative())
    {
        json!(n as i64)
    } else {
        json!(n)
    }
}

fn number_json(vm: &mut Vm, n: f64) -> Json {
    let description = js_string(vm, &Value::Number(n));
    if n.is_finite() && !(n == 0.0 && n.is_sign_negative()) {
        json!({ "type": "number", "value": number(n), "description": description })
    } else {
        let u = if n.is_nan() {
            "NaN"
        } else if n == 0.0 {
            "-0"
        } else if n > 0.0 {
            "Infinity"
        } else {
            "-Infinity"
        };
        json!({ "type": "number", "unserializableValue": u, "description": u })
    }
}

fn symbol_description(s: &oxide_js::vm::value::Symbol) -> String {
    format!(
        "Symbol({})",
        s.description()
            .map(|d| d.to_rust_string())
            .unwrap_or_default()
    )
}

/// How to convert a value.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options<'a> {
    /// `returnByValue`: a JSON copy instead of a handle.
    pub by_value: bool,
    /// `generatePreview`.
    pub preview: bool,
    /// The object group handles join.
    pub group: Option<&'a str>,
}

/// A `Runtime.RemoteObject` for `v`.
pub fn remote_object(vm: &mut Vm, v: &Value, o: Options<'_>) -> Json {
    match v {
        Value::Undefined | Value::Empty => json!({ "type": "undefined" }),
        Value::Null => json!({ "type": "object", "subtype": "null", "value": null }),
        Value::Bool(b) => json!({ "type": "boolean", "value": b }),
        Value::Number(n) => number_json(vm, *n),
        Value::String(s) => json!({ "type": "string", "value": s.to_rust_string() }),
        Value::BigInt(b) => {
            let s = format!("{}n", b.to_string_radix(10));
            json!({ "type": "bigint", "unserializableValue": s, "description": s })
        }
        Value::Symbol(s) => {
            let mut r = json!({ "type": "symbol", "description": symbol_description(s) });
            if !o.by_value {
                r["objectId"] = Json::String(register(vm, v, o.group));
            }
            r
        }
        Value::Object(obj) => {
            if o.by_value {
                let mut seen = Vec::new();
                return match by_value(vm, v, 0, &mut seen) {
                    Some(value) => {
                        let ty = if vm.is_callable(v) {
                            "function"
                        } else {
                            "object"
                        };
                        let mut r = json!({ "type": ty, "value": value });
                        if matches!(vm.obj_for_kind(*obj).kind, ObjectKind::Array { .. }) {
                            r["subtype"] = json!("array");
                        }
                        r
                    }
                    None => json!({ "type": "object", "value": {} }),
                };
            }
            let id = register(vm, v, o.group);
            if vm.is_callable(v) {
                return json!({
                    "type": "function",
                    "className": "Function",
                    "description": function_description(vm, *obj),
                    "objectId": id,
                });
            }
            let (subtype, class, description) = describe_object(vm, *obj);
            let mut r = json!({
                "type": "object",
                "className": class,
                "description": description,
                "objectId": id,
            });
            if let Some(s) = subtype {
                r["subtype"] = json!(s);
            }
            if o.preview && subtype != Some("node") {
                r["preview"] = preview(vm, *obj, 0);
            }
            r
        }
    }
}

/// A JSON copy of a value (`returnByValue`): own enumerable data
/// properties, no getters run; `None` for cycles or too deep values.
fn by_value(vm: &mut Vm, v: &Value, depth: u32, seen: &mut Vec<ObjRef>) -> Option<Json> {
    Some(match v {
        Value::Undefined | Value::Empty | Value::Symbol(_) => Json::Null,
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Number(n) => {
            if n.is_finite() {
                number(*n)
            } else {
                Json::Null
            }
        }
        Value::String(s) => Json::String(s.to_rust_string()),
        Value::BigInt(b) => Json::String(b.to_string_radix(10)),
        Value::Object(o) => {
            if depth > MAX_BY_VALUE_DEPTH || seen.contains(o) {
                return None;
            }
            if vm.is_callable(v) {
                return Some(json!({}));
            }
            seen.push(*o);
            let r = match &vm.obj_for_kind(*o).kind {
                ObjectKind::Array { length, .. } => {
                    let length = *length;
                    let mut out = Vec::new();
                    for i in 0..length.min(1_000_000) {
                        let item = vm
                            .ordinary_get_own(*o, &PropertyKey::Index(i))
                            .and_then(|d| d.value)
                            .unwrap_or(Value::Undefined);
                        out.push(by_value(vm, &item, depth + 1, seen)?);
                    }
                    Json::Array(out)
                }
                ObjectKind::Date(t) => Json::String(date_string(*t)),
                _ => {
                    let mut map = Map::new();
                    for key in vm.ordinary_own_keys(*o) {
                        let (PropertyKey::String(_) | PropertyKey::Index(_)) = key else {
                            continue;
                        };
                        let Some(d) = vm.ordinary_get_own(*o, &key) else {
                            continue;
                        };
                        if d.enumerable != Some(true) {
                            continue;
                        }
                        let Some(value) = d.value else { continue };
                        if matches!(value, Value::Undefined) || vm.is_callable(&value) {
                            continue;
                        }
                        let j = by_value(vm, &value, depth + 1, seen)?;
                        map.insert(key.to_js_string().to_rust_string(), j);
                    }
                    Json::Object(map)
                }
            };
            seen.pop();
            r
        }
    })
}

/// The `type` of a value (`typeof`, with `function` for callables).
fn type_of(vm: &Vm, v: &Value) -> &'static str {
    match v {
        Value::Undefined | Value::Empty => "undefined",
        Value::Null => "object",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Symbol(_) => "symbol",
        Value::BigInt(_) => "bigint",
        Value::Object(_) if vm.is_callable(v) => "function",
        Value::Object(_) => "object",
    }
}

/// A `PropertyPreview` value: short text and subtype.
fn short_value(vm: &mut Vm, v: &Value) -> (String, Option<&'static str>) {
    match v {
        Value::Null => ("null".into(), Some("null")),
        Value::Undefined | Value::Empty => ("undefined".into(), None),
        Value::String(s) => {
            let s = s.to_rust_string();
            let short: String = s.chars().take(100).collect();
            (
                if short.len() < s.len() {
                    short + "…"
                } else {
                    short
                },
                None,
            )
        }
        Value::Symbol(s) => (symbol_description(s), None),
        Value::BigInt(b) => (format!("{}n", b.to_string_radix(10)), None),
        Value::Object(o) => {
            if vm.is_callable(v) {
                return (String::new(), None);
            }
            let (sub, _, d) = describe_object(vm, *o);
            (d.chars().take(100).collect(), sub)
        }
        other => (js_string(vm, other), None),
    }
}

/// The text of a logged object in a console message's plain text (what
/// `--enable-logging` prints and DevTools replays for messages logged
/// before it connected), as Chrome writes it: `{a: 1, b: Array(2)}`,
/// `(3) [1, 2, 3]`, `div#id.cls`. Built from the preview: no getters run.
pub fn console_object_text(vm: &mut Vm, o: ObjRef) -> String {
    if vm.is_callable(&Value::Object(o)) {
        let d = function_description(vm, o);
        return d.lines().next().unwrap_or("").chars().take(200).collect();
    }
    let (subtype, _, description) = describe_object(vm, o);
    let array = matches!(subtype, Some("array" | "typedarray"));
    if subtype.is_some() && !array && !matches!(subtype, Some("map" | "set")) {
        return description;
    }
    let p = preview(vm, o, 0);
    let mut parts: Vec<String> = Vec::new();
    for e in p["entries"].as_array().into_iter().flatten() {
        let v = e["value"]["description"].as_str().unwrap_or("");
        parts.push(match e["key"]["description"].as_str() {
            Some(k) => format!("{k} => {v}"),
            None => v.to_owned(),
        });
    }
    for prop in p["properties"].as_array().into_iter().flatten() {
        let name = prop["name"].as_str().unwrap_or("");
        let value = match (prop["type"].as_str(), prop["value"].as_str()) {
            (Some("string"), Some(s)) => format!("'{s}'"),
            (Some("function"), _) => "\u{192}".to_owned(),
            (Some("accessor"), _) => "(...)".to_owned(),
            (_, Some(s)) => s.to_owned(),
            _ => String::new(),
        };
        parts.push(if array {
            value
        } else {
            format!("{name}: {value}")
        });
    }
    if p["overflow"] == true {
        parts.push("\u{2026}".into());
    }
    let body = parts.join(", ");
    if array {
        let n = description
            .split_once('(')
            .map_or("", |(_, r)| r.trim_end_matches(')'));
        return format!("({n}) [{body}]");
    }
    let prefix = if description == "Object" {
        String::new()
    } else {
        format!("{description} ")
    };
    format!("{prefix}{{{body}}}")
}

/// An `ObjectPreview` of an object (`depth` 1 previews have no properties).
fn preview(vm: &mut Vm, o: ObjRef, depth: u32) -> Json {
    let (subtype, _, description) = describe_object(vm, o);
    let mut properties = Vec::new();
    let mut overflow = false;
    let mut entries = None;
    if depth == 0 {
        let is_array = matches!(subtype, Some("array" | "typedarray"));
        let limit = if is_array {
            PREVIEW_INDEXES
        } else {
            PREVIEW_PROPERTIES
        };
        for key in vm.ordinary_own_keys(o) {
            let name = match &key {
                PropertyKey::Index(i) => i.to_string(),
                PropertyKey::String(s) => s.to_rust_string(),
                PropertyKey::Symbol(_) => continue,
            };
            if is_array && name == "length" {
                continue;
            }
            let Some(d) = vm.ordinary_get_own(o, &key) else {
                continue;
            };
            if d.enumerable != Some(true) {
                continue;
            }
            if properties.len() >= limit {
                overflow = true;
                break;
            }
            match d.value {
                Some(value) => {
                    let (text, sub) = short_value(vm, &value);
                    let mut p = json!({ "name": name, "type": type_of(vm, &value), "value": text });
                    if let Some(s) = sub {
                        p["subtype"] = json!(s);
                    }
                    properties.push(p);
                }
                None => properties.push(json!({ "name": name, "type": "accessor" })),
            }
        }
        // Map and Set entries.
        let list: Option<Vec<(Option<Value>, Value)>> = match &vm.obj_for_kind(o).kind {
            ObjectKind::Map(m) => Some(
                m.entries
                    .iter()
                    .flatten()
                    .take(PREVIEW_PROPERTIES + 1)
                    .map(|(k, v)| (Some(k.clone()), v.clone()))
                    .collect(),
            ),
            ObjectKind::Set(m) => Some(
                m.entries
                    .iter()
                    .flatten()
                    .take(PREVIEW_PROPERTIES + 1)
                    .map(|(k, _)| (None, k.clone()))
                    .collect(),
            ),
            _ => None,
        };
        if let Some(list) = list {
            if list.len() > PREVIEW_PROPERTIES {
                overflow = true;
            }
            let mut out = Vec::new();
            for (k, v) in list.into_iter().take(PREVIEW_PROPERTIES) {
                let mut e = json!({ "value": value_preview(vm, &v) });
                if let Some(k) = k {
                    e["key"] = value_preview(vm, &k);
                }
                out.push(e);
            }
            entries = Some(out);
        }
    }
    let ty = if vm.is_callable(&Value::Object(o)) {
        "function"
    } else {
        "object"
    };
    let mut p = json!({
        "type": ty,
        "description": description,
        "overflow": overflow,
        "properties": properties,
    });
    if let Some(s) = subtype {
        p["subtype"] = json!(s);
    }
    if let Some(e) = entries {
        p["entries"] = Json::Array(e);
    }
    p
}

/// An `ObjectPreview` of any value (Map/Set entries).
fn value_preview(vm: &mut Vm, v: &Value) -> Json {
    match v {
        Value::Object(o) if !vm.is_callable(v) => preview(vm, *o, 1),
        _ => {
            let ty = type_of(vm, v);
            let description = match v {
                Value::String(s) => s.to_rust_string(),
                Value::Object(o) => function_description(vm, *o),
                other => short_value(vm, other).0,
            };
            json!({ "type": ty, "description": description, "overflow": false, "properties": [] })
        }
    }
}

// ------------------------------------------------------------ stacks

fn frames_json(stack: &oxide_js::vm::stack::ErrorStack) -> Vec<Json> {
    stack
        .frames
        .iter()
        .map(|f| {
            let (line, col) = f.line_col();
            json!({
                "functionName": f.name.to_rust_string(),
                "scriptId": "0",
                "url": f.path.as_deref().unwrap_or(""),
                "lineNumber": line.saturating_sub(1),
                "columnNumber": col.saturating_sub(1),
            })
        })
        .collect()
}

/// The current stack as a `Runtime.StackTrace`.
fn current_stack(vm: &Vm) -> Option<Json> {
    let stack = vm.capture_stack(None)?;
    if stack.frames.is_empty() {
        return None;
    }
    Some(json!({ "callFrames": frames_json(&stack) }))
}

/// The stack of a thrown value (error objects), else the last throw's.
fn thrown_stack(vm: &Vm, v: &Value) -> Option<Json> {
    let stack = match v {
        Value::Object(o) if matches!(vm.obj_for_kind(*o).kind, ObjectKind::Error(_)) => {
            vm.error_stack_frames(*o)
        }
        _ => vm.last_throw_stack.as_deref(),
    }?;
    if stack.frames.is_empty() {
        return None;
    }
    Some(json!({ "callFrames": frames_json(stack) }))
}

/// `Runtime.ExceptionDetails` for a thrown value.
fn exception_details(vm: &mut Vm, v: &Value, text: &str, group: Option<&str>) -> Json {
    let exception = remote_object(
        vm,
        v,
        Options {
            preview: true,
            group,
            ..Options::default()
        },
    );
    let stack = thrown_stack(vm, v);
    let (url, line, col) = stack
        .as_ref()
        .and_then(|s| s["callFrames"].get(0).cloned())
        .map_or((Json::Null, 0, 0), |f| {
            (
                f["url"].clone(),
                f["lineNumber"].as_u64().unwrap_or(0),
                f["columnNumber"].as_u64().unwrap_or(0),
            )
        });
    let id = {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        st.inspector.next_exception += 1;
        st.inspector.next_exception
    };
    let mut d = json!({
        "exceptionId": id,
        "text": text,
        "lineNumber": line,
        "columnNumber": col,
        "exception": exception,
        "executionContextId": context(vm),
    });
    if let Some(u) = url.as_str().filter(|u| !u.is_empty()) {
        d["url"] = json!(u);
    }
    if let Some(s) = stack {
        d["stackTrace"] = s;
    }
    d
}

/// Details of a syntax error (no value was thrown).
fn syntax_error_details(vm: &mut Vm, message: &str) -> Json {
    let error = vm.make_error(oxide_js::vm::ErrorType::Syntax, message);
    exception_details(vm, &error, "Uncaught", None)
}

// ------------------------------------------------------------ events

/// Reports a `console.*` call (`kind` is the CDP type: `log`, `warning`,
/// `startGroup`, …).
pub fn console_called(vm: &mut Vm, kind: &str, args: &[Value]) {
    if !enabled(vm) {
        return;
    }
    let args: Vec<Json> = args
        .iter()
        .map(|a| {
            remote_object(
                vm,
                a,
                Options {
                    preview: true,
                    group: Some("console"),
                    ..Options::default()
                },
            )
        })
        .collect();
    let mut params = json!({
        "type": kind,
        "args": args,
        "executionContextId": context(vm),
        "timestamp": wall_ms(),
    });
    if let Some(s) = current_stack(vm) {
        params["stackTrace"] = s;
    }
    push_event(vm, "Runtime.consoleAPICalled", params);
}

/// Runs `f` (which records the console message of a console call) without
/// also reporting it as a `Log` entry.
pub fn in_console_call(vm: &Vm, f: impl FnOnce()) {
    let env = env(vm);
    env.state.borrow_mut().inspector.in_console_call = true;
    f();
    env.state.borrow_mut().inspector.in_console_call = false;
}

/// Reports an uncaught exception (`text`: `Uncaught` or `Uncaught (in
/// promise)`).
pub fn exception_thrown(vm: &mut Vm, v: &Value, text: &str) {
    if !enabled(vm) {
        return;
    }
    let details = exception_details(vm, v, text, Some("console"));
    push_event(
        vm,
        "Runtime.exceptionThrown",
        json!({ "timestamp": wall_ms(), "exceptionDetails": details }),
    );
}

/// Reports a browser message about the page (`Log.entryAdded`), unless it
/// is the text of a console call or exception already reported.
pub fn log_entry(env: &Env, level: &str, text: &str) {
    let suppressed = {
        let st = env.state.borrow();
        !st.inspector.enabled || st.inspector.in_console_call
    };
    if suppressed {
        return;
    }
    let level = match level {
        "error" => "error",
        "warn" | "warning" => "warning",
        "debug" => "verbose",
        _ => "info",
    };
    let url = env.url.borrow().clone();
    push_event_of(
        env,
        "Log.entryAdded",
        json!({ "entry": {
            "source": "javascript",
            "level": level,
            "text": text,
            "timestamp": wall_ms(),
            "url": url,
        }}),
    );
}

// ------------------------------------------------------------ commands

fn str_param<'a>(p: &'a Json, name: &str) -> Option<&'a str> {
    p.get(name).and_then(Json::as_str)
}

fn bool_param(p: &Json, name: &str) -> bool {
    p.get(name).and_then(Json::as_bool).unwrap_or(false)
}

/// Whether an expression is a plain property chain (`a`, `a.b.c`): the
/// only ones evaluated for `throwOnSideEffect` (console autocomplete and
/// eager previews must not run arbitrary code while the user types).
fn side_effect_free(expression: &str) -> bool {
    let e = expression.trim();
    let e = e
        .strip_prefix('(')
        .and_then(|e| e.strip_suffix(')'))
        .unwrap_or(e)
        .trim();
    !e.is_empty()
        && e.split('.').all(|part| {
            let part = part.trim();
            !part.is_empty()
                && !part.starts_with(|c: char| c.is_ascii_digit())
                && part
                    .chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
        })
}

/// A value from a `Runtime.CallArgument`.
fn call_argument(vm: &mut Vm, a: &Json) -> Result<Value, RpcError> {
    if let Some(id) = a.get("objectId").and_then(Json::as_str) {
        return lookup(vm, id).ok_or_else(not_found);
    }
    if let Some(u) = a.get("unserializableValue").and_then(Json::as_str) {
        return Ok(match u {
            "NaN" => Value::Number(f64::NAN),
            "Infinity" => Value::Number(f64::INFINITY),
            "-Infinity" => Value::Number(f64::NEG_INFINITY),
            "-0" => Value::Number(-0.0),
            big if big.ends_with('n') => {
                let src = big.to_owned();
                vm.eval_script_in(&src, vm.realm)
                    .map_err(|_| (-32602, "Invalid unserializable value".to_owned()))?
            }
            _ => return Err((-32602, "Invalid unserializable value".into())),
        });
    }
    match a.get("value") {
        None => Ok(Value::Undefined),
        Some(v) => Ok(json_to_js(vm, v, 0)),
    }
}

pub(crate) fn json_to_js(vm: &mut Vm, v: &Json, depth: u32) -> Value {
    match v {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::Bool(*b),
        Json::Number(n) => Value::Number(n.as_f64().unwrap_or(0.0)),
        Json::String(s) => Value::str(s),
        Json::Array(items) if depth < 64 => {
            let values = items.iter().map(|i| json_to_js(vm, i, depth + 1)).collect();
            Value::Object(vm.new_array(values))
        }
        Json::Object(map) if depth < 64 => {
            let o = vm.new_object();
            for (k, item) in map {
                let value = json_to_js(vm, item, depth + 1);
                crate::rt::define_data(vm, o, k, value);
            }
            Value::Object(o)
        }
        _ => Value::Undefined,
    }
}

/// The reply of a command that produced `v` (or threw).
fn result_reply(vm: &mut Vm, r: Result<Value, Value>, params: &Json) -> Json {
    let group = str_param(params, "objectGroup");
    let o = Options {
        by_value: bool_param(params, "returnByValue"),
        preview: bool_param(params, "generatePreview"),
        group,
    };
    match r {
        Ok(v) => json!({ "result": remote_object(vm, &v, o) }),
        Err(e) => {
            let details = exception_details(vm, &e, "Uncaught", group);
            json!({
                "result": remote_object(vm, &e, Options { preview: true, group, ..Options::default() }),
                "exceptionDetails": details,
            })
        }
    }
}

/// The native reactions of an awaited promise: slot 0 is the request id,
/// slot 1 the options (bit 0 by value, bit 1 preview).
fn awaited(vm: &mut Vm, c: &CallCtx<'_>, fulfilled: bool) -> JsResult<Value> {
    let slots = vm.native_slots(c.callee).to_vec();
    let request = match slots.first() {
        Some(Value::Number(n)) => *n as u64,
        _ => return Ok(Value::Undefined),
    };
    let flags = match slots.get(1) {
        Some(Value::Number(n)) => *n as u32,
        _ => 0,
    };
    let v = c.args.first().cloned().unwrap_or(Value::Undefined);
    let params = json!({
        "returnByValue": flags & 1 != 0,
        "generatePreview": flags & 2 != 0,
    });
    let reply = if fulfilled {
        result_reply(vm, Ok(v), &params)
    } else {
        let mut r = result_reply(vm, Err(v), &params);
        r["exceptionDetails"]["text"] = json!("Uncaught (in promise)");
        r
    };
    env(vm)
        .state
        .borrow_mut()
        .inspector
        .replies
        .push((request, Ok(reply)));
    Ok(Value::Undefined)
}

fn awaited_fulfilled(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    awaited(vm, c, true)
}

fn awaited_rejected(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    awaited(vm, c, false)
}

/// Waits for `v` if it is a promise and `awaitPromise` is set: `None`
/// means the reply comes later (see [`take_out`]).
fn maybe_await(
    vm: &mut Vm,
    request: u64,
    r: Result<Value, Value>,
    params: &Json,
) -> Option<Result<Json, RpcError>> {
    if bool_param(params, "awaitPromise")
        && let Ok(Value::Object(p)) = &r
        && vm.is_promise(&Value::Object(*p))
    {
        let flags = u32::from(bool_param(params, "returnByValue"))
            | (u32::from(bool_param(params, "generatePreview")) << 1);
        let slots = vec![
            Value::Number(request as f64),
            Value::Number(f64::from(flags)),
        ];
        let ok = vm.new_native_closure(awaited_fulfilled, slots.clone(), 1);
        let err = vm.new_native_closure(awaited_rejected, slots, 1);
        vm.perform_promise_then(*p, Value::Object(ok), Value::Object(err), None);
        return None;
    }
    Some(Ok(result_reply(vm, r, params)))
}

/// Runs a `Runtime` command in the page's realm. `Ok(None)`: the reply
/// comes later ([`take_out`]). Halts (step limit, interrupt) propagate.
pub fn command(
    vm: &mut Vm,
    request: u64,
    method: &str,
    params: &Json,
) -> JsResult<Option<Result<Json, RpcError>>> {
    Ok(match method {
        "Runtime.evaluate" => {
            let Some(expression) = str_param(params, "expression") else {
                return Ok(Some(Err((-32602, "Invalid parameters: expression".into()))));
            };
            if let Some(c) = params.get("contextId").and_then(Json::as_u64)
                && c != context(vm)
            {
                return Ok(Some(Err((
                    -32000,
                    "Cannot find context with specified id".into(),
                ))));
            }
            if bool_param(params, "throwOnSideEffect") && !side_effect_free(expression) {
                let e = vm.make_error(
                    oxide_js::vm::ErrorType::Eval,
                    "Possible side-effect in debugger-evaluate",
                );
                return Ok(Some(Ok(result_reply(vm, Err(e), params))));
            }
            // Console input may be an object literal: `{a: 1}` is a block
            // as a script, so try it as an expression first (as Chrome does).
            let trimmed = expression.trim();
            let source = if trimmed.starts_with('{') && trimmed.ends_with('}') {
                format!("({trimmed})")
            } else {
                expression.to_owned()
            };
            vm.script_path = String::new();
            let realm = vm.realm;
            let mut r = vm.eval_script_in(&source, realm);
            if matches!(r, Err(ScriptError::Syntax(_))) && source != expression {
                r = vm.eval_script_in(expression, realm);
            }
            match r {
                Ok(v) => maybe_await(vm, request, Ok(v), params),
                Err(ScriptError::Throw(Throw::Value(e))) => {
                    maybe_await(vm, request, Err(e), params)
                }
                Err(ScriptError::Throw(halt)) => return Err(halt),
                Err(ScriptError::Syntax(m)) => {
                    let details = syntax_error_details(vm, &m);
                    Some(Ok(json!({
                        "result": details["exception"].clone(),
                        "exceptionDetails": details,
                    })))
                }
            }
        }
        "Runtime.callFunctionOn" => {
            let Some(decl) = str_param(params, "functionDeclaration") else {
                return Ok(Some(Err((
                    -32602,
                    "Invalid parameters: functionDeclaration".into(),
                ))));
            };
            let this = match str_param(params, "objectId") {
                Some(id) => match lookup(vm, id) {
                    Some(v) => v,
                    None => return Ok(Some(Err(not_found()))),
                },
                None => match params.get("executionContextId").and_then(Json::as_u64) {
                    Some(c) if c == context(vm) => {
                        env(vm).global.get().map_or(Value::Undefined, Value::Object)
                    }
                    _ => {
                        return Ok(Some(Err((
                            -32000,
                            "Either ObjectId or executionContextId must be specified".into(),
                        ))));
                    }
                },
            };
            let mut args = Vec::new();
            for a in params
                .get("arguments")
                .and_then(Json::as_array)
                .map_or(&[][..], Vec::as_slice)
            {
                match call_argument(vm, a) {
                    Ok(v) => args.push(v),
                    Err(e) => return Ok(Some(Err(e))),
                }
            }
            let realm = vm.realm;
            let f = match vm.eval_script_in(&format!("({decl}\n)"), realm) {
                Ok(f) if vm.is_callable(&f) => f,
                Ok(_) => {
                    return Ok(Some(Err((
                        -32000,
                        "Given expression does not evaluate to a function".into(),
                    ))));
                }
                Err(ScriptError::Throw(Throw::Halt(h))) => return Err(Throw::Halt(h)),
                Err(ScriptError::Throw(Throw::Value(e))) => {
                    return Ok(maybe_await(vm, request, Err(e), params));
                }
                Err(ScriptError::Syntax(m)) => {
                    let details = syntax_error_details(vm, &m);
                    return Ok(Some(Ok(json!({
                        "result": details["exception"].clone(),
                        "exceptionDetails": details,
                    }))));
                }
            };
            vm.root(&f);
            for a in &args {
                vm.root(a);
            }
            match vm.call(&f, this, &args) {
                Ok(v) => maybe_await(vm, request, Ok(v), params),
                Err(Throw::Value(e)) => maybe_await(vm, request, Err(e), params),
                Err(halt) => return Err(halt),
            }
        }
        "Runtime.awaitPromise" => {
            let Some(v) = str_param(params, "promiseObjectId").and_then(|id| lookup(vm, id)) else {
                return Ok(Some(Err(not_found())));
            };
            if !vm.is_promise(&v) {
                return Ok(Some(Err((
                    -32000,
                    "Could not find promise with given id".into(),
                ))));
            }
            let mut p = params.clone();
            p["awaitPromise"] = json!(true);
            maybe_await(vm, request, Ok(v), &p)
        }
        "Runtime.getProperties" => Some(get_properties(vm, params)),
        "Runtime.releaseObject" => {
            if let Some((ctx, n)) = str_param(params, "objectId").and_then(|id| id.split_once('.'))
            {
                let env = env(vm);
                let mut st = env.state.borrow_mut();
                if ctx.parse::<u64>().ok() == Some(st.inspector.context)
                    && let Ok(n) = n.parse::<u64>()
                {
                    st.inspector.objects.remove(&n);
                }
            }
            Some(Ok(json!({})))
        }
        "Runtime.releaseObjectGroup" => {
            let group = str_param(params, "objectGroup").unwrap_or("").to_owned();
            let env = env(vm);
            env.state
                .borrow_mut()
                .inspector
                .objects
                .retain(|_, (_, g)| g.as_deref() != Some(group.as_str()));
            Some(Ok(json!({})))
        }
        "Runtime.globalLexicalScopeNames" => Some(Ok(json!({ "names": [] }))),
        "Runtime.getIsolateId" => Some(Ok(json!({ "id": format!("{}", std::process::id()) }))),
        "Runtime.getHeapUsage" => {
            let used = vm.heap_live() as f64 * 48.0;
            Some(Ok(json!({ "usedSize": used, "totalSize": used })))
        }
        "Runtime.discardConsoleEntries" => Some(Ok(json!({}))),
        _ => Some(Err((-32601, format!("'{method}' wasn't found")))),
    })
}

fn get_properties(vm: &mut Vm, params: &Json) -> Result<Json, RpcError> {
    let Some(v) = str_param(params, "objectId").and_then(|id| lookup(vm, id)) else {
        return Err(not_found());
    };
    let Value::Object(target) = v else {
        // Symbols have no properties.
        return Ok(json!({ "result": [] }));
    };
    let own = bool_param(params, "ownProperties");
    let accessors_only = bool_param(params, "accessorPropertiesOnly");
    let non_indexed = bool_param(params, "nonIndexedPropertiesOnly");
    let o = Options {
        by_value: false,
        preview: bool_param(params, "generatePreview"),
        group: str_param(params, "objectGroup"),
    };
    let mut result = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut cur = Some(target);
    let mut is_own = true;
    'chain: while let Some(obj) = cur {
        // Proxies are not looked through (no traps run).
        if matches!(vm.obj_for_kind(obj).kind, ObjectKind::Proxy(_)) {
            break;
        }
        for key in vm.ordinary_own_keys(obj) {
            if result.len() >= MAX_PROPERTIES {
                break 'chain;
            }
            if non_indexed && matches!(key, PropertyKey::Index(_)) {
                continue;
            }
            let Some(d) = vm.ordinary_get_own(obj, &key) else {
                continue;
            };
            let is_accessor = d.get.is_some() || d.set.is_some();
            if accessors_only && !is_accessor {
                continue;
            }
            let (name, symbol) = match &key {
                PropertyKey::Index(i) => (i.to_string(), None),
                PropertyKey::String(s) => (s.to_rust_string(), None),
                PropertyKey::Symbol(s) => {
                    if s.0.private {
                        continue;
                    }
                    (symbol_description(s), Some(Value::Symbol(s.clone())))
                }
            };
            if !is_own && !seen.insert(name.clone()) {
                continue;
            }
            if is_own {
                seen.insert(name.clone());
            }
            let mut p = json!({
                "name": name,
                "configurable": d.configurable.unwrap_or(false),
                "enumerable": d.enumerable.unwrap_or(false),
                "isOwn": is_own,
            });
            if let Some(value) = &d.value {
                p["value"] = remote_object(vm, value, o);
                p["writable"] = json!(d.writable.unwrap_or(false));
            }
            if let Some(g) = &d.get {
                p["get"] = remote_object(vm, g, o);
            }
            if let Some(s) = &d.set {
                p["set"] = remote_object(vm, s, o);
            }
            if let Some(s) = symbol {
                p["symbol"] = remote_object(vm, &s, o);
            }
            result.push(p);
        }
        if own && !accessors_only {
            break;
        }
        cur = vm.obj(obj).proto();
        is_own = false;
        if own && accessors_only {
            // Accessors of the prototype chain (getters such as `length`).
            continue;
        }
    }
    let mut internal = Vec::new();
    if own && !accessors_only {
        internal = internal_properties(vm, target, o);
    }
    let mut reply = json!({ "result": result });
    if !internal.is_empty() {
        reply["internalProperties"] = Json::Array(internal);
    }
    Ok(reply)
}

/// `[[Prototype]]`, `[[PromiseState]]`, `[[Entries]]`, … of an object.
fn internal_properties(vm: &mut Vm, o: ObjRef, opts: Options<'_>) -> Vec<Json> {
    let mut out = Vec::new();
    let mut add = |vm: &mut Vm, name: &str, v: Value| {
        let value = remote_object(vm, &v, opts);
        out.push(json!({ "name": name, "value": value }));
    };
    enum Extra {
        Promise(&'static str, Option<Value>),
        Primitive(Value),
        Entries(Vec<Value>),
        Target(Option<ObjRef>, Option<ObjRef>),
        None,
    }
    let extra = match &vm.obj_for_kind(o).kind {
        ObjectKind::Promise(p) => match &p.state {
            PromiseState::Pending => Extra::Promise("pending", None),
            PromiseState::Fulfilled(v) => Extra::Promise("fulfilled", Some(v.clone())),
            PromiseState::Rejected(v) => Extra::Promise("rejected", Some(v.clone())),
        },
        ObjectKind::Boolean(b) => Extra::Primitive(Value::Bool(*b)),
        ObjectKind::Number(n) => Extra::Primitive(Value::Number(*n)),
        ObjectKind::String(s) => Extra::Primitive(Value::String(s.clone())),
        ObjectKind::Map(m) => Extra::Entries(
            m.entries
                .iter()
                .flatten()
                .flat_map(|(k, v)| [k.clone(), v.clone()])
                .collect(),
        ),
        ObjectKind::Set(m) => {
            Extra::Entries(m.entries.iter().flatten().map(|(k, _)| k.clone()).collect())
        }
        ObjectKind::Proxy(p) => Extra::Target(p.target, p.handler),
        _ => Extra::None,
    };
    match extra {
        Extra::Promise(state, result) => {
            add(vm, "[[PromiseState]]", Value::str(state));
            if let Some(r) = result {
                add(vm, "[[PromiseResult]]", r);
            }
        }
        Extra::Primitive(v) => add(vm, "[[PrimitiveValue]]", v),
        Extra::Entries(values) => {
            // Map entries come as key/value pairs: an array of `{key, value}`.
            let is_map = matches!(vm.obj_for_kind(o).kind, ObjectKind::Map(_));
            let items: Vec<Value> = if is_map {
                values
                    .chunks(2)
                    .map(|kv| {
                        let e = vm.new_object();
                        crate::rt::define_data(vm, e, "key", kv[0].clone());
                        crate::rt::define_data(
                            vm,
                            e,
                            "value",
                            kv.get(1).cloned().unwrap_or_default(),
                        );
                        Value::Object(e)
                    })
                    .collect()
            } else {
                values
            };
            let list = Value::Object(vm.new_array(items));
            let mut r = remote_object(vm, &list, opts);
            r["subtype"] = json!("internal#entryList");
            out.push(json!({ "name": "[[Entries]]", "value": r }));
        }
        Extra::Target(target, handler) => {
            add(
                vm,
                "[[Handler]]",
                handler.map_or(Value::Null, Value::Object),
            );
            add(vm, "[[Target]]", target.map_or(Value::Null, Value::Object));
        }
        Extra::None => {}
    }
    let mut add = |vm: &mut Vm, name: &str, v: Value| {
        let value = remote_object(vm, &v, opts);
        out.push(json!({ "name": name, "value": value }));
    };
    if let Some(proto) = vm.obj(o).proto() {
        add(vm, "[[Prototype]]", Value::Object(proto));
    }
    out
}

/// The CDP console type of a `console` method.
pub fn console_type(method: &str) -> &'static str {
    match method {
        "warn" => "warning",
        "error" => "error",
        "info" => "info",
        "debug" => "debug",
        "trace" => "trace",
        "dir" => "dir",
        "dirxml" => "dirxml",
        "table" => "table",
        "group" => "startGroup",
        "groupCollapsed" => "startGroupCollapsed",
        "groupEnd" => "endGroup",
        "clear" => "clear",
        "assert" => "assert",
        "count" => "count",
        "timeEnd" => "timeEnd",
        _ => "log",
    }
}

// ------------------------------------------------------------ DOM helpers

/// A `RemoteObject` for the wrapper of DOM node `node` (`DOM.resolveNode`).
pub fn node_object(vm: &mut Vm, node: u64, group: Option<&str>) -> Option<Json> {
    let id = rustomium_dom::NodeId::from_bits(node);
    if !env(vm).dom.borrow().contains(id) {
        return None;
    }
    let o = crate::rt::wrap_node(vm, id);
    Some(remote_object(
        vm,
        &Value::Object(o),
        Options {
            group,
            ..Options::default()
        },
    ))
}

/// The DOM node behind a remote object (`DOM.requestNode`).
pub fn object_node(vm: &Vm, object_id: &str) -> Option<u64> {
    let v = lookup(vm, object_id)?;
    crate::rt::wrap::node_of_value(vm, &v).map(rustomium_dom::NodeId::to_bits)
}

fn call_method(vm: &mut Vm, this: &Value, name: &str, args: &[Value]) -> JsResult<Value> {
    let f = vm.get_v(this, &PropertyKey::from_str_value(name.into()))?;
    vm.call(&f, this.clone(), args)
}

fn thrown_text(vm: &mut Vm, t: Throw) -> Result<Throw, String> {
    match t {
        Throw::Value(v) => Err(crate::dom::events::describe(vm, &v)),
        halt => Ok(halt),
    }
}

/// `querySelectorAll(selector)` (or the first match) on node `node`.
/// `Err(Ok(halt))` when the script engine stopped.
pub fn query_selector(
    vm: &mut Vm,
    node: u64,
    selector: &str,
    all: bool,
) -> Result<Vec<u64>, Result<Throw, String>> {
    let id = rustomium_dom::NodeId::from_bits(node);
    let el = Value::Object(crate::rt::wrap_node(vm, id));
    let list = call_method(vm, &el, "querySelectorAll", &[Value::str(selector)])
        .map_err(|t| thrown_text(vm, t))?;
    vm.root(&list);
    let len = vm
        .get_v(&list, &PropertyKey::from_static("length"))
        .map_err(|t| thrown_text(vm, t))?;
    let len = match len {
        Value::Number(n) => n as u32,
        _ => 0,
    };
    let mut out = Vec::new();
    for i in 0..len.min(if all { 100_000 } else { 1 }) {
        let item = vm
            .get_v(&list, &PropertyKey::Index(i))
            .map_err(|t| thrown_text(vm, t))?;
        if let Some(n) = crate::rt::wrap::node_of_value(vm, &item) {
            out.push(n.to_bits());
        }
    }
    Ok(out)
}

/// The computed style of element `node` (`getComputedStyle`): property
/// names and values.
pub fn computed_style(
    vm: &mut Vm,
    node: u64,
) -> Result<Vec<(String, String)>, Result<Throw, String>> {
    let id = rustomium_dom::NodeId::from_bits(node);
    let el = Value::Object(crate::rt::wrap_node(vm, id));
    let Some(global) = env(vm).global.get() else {
        return Ok(Vec::new());
    };
    let global = Value::Object(global);
    let style =
        call_method(vm, &global, "getComputedStyle", &[el]).map_err(|t| thrown_text(vm, t))?;
    vm.root(&style);
    let len = match vm
        .get_v(&style, &PropertyKey::from_static("length"))
        .map_err(|t| thrown_text(vm, t))?
    {
        Value::Number(n) => n as u32,
        _ => 0,
    };
    let mut out = Vec::new();
    for i in 0..len.min(2000) {
        let name = call_method(vm, &style, "item", &[Value::Number(f64::from(i))])
            .map_err(|t| thrown_text(vm, t))?;
        let value = call_method(vm, &style, "getPropertyValue", std::slice::from_ref(&name))
            .map_err(|t| thrown_text(vm, t))?;
        out.push((js_string(vm, &name), js_string(vm, &value)));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(date_string(0.0), "1970-01-01T00:00:00.000Z");
        assert_eq!(date_string(1_700_000_000_123.0), "2023-11-14T22:13:20.123Z");
        assert_eq!(date_string(-1.0), "1969-12-31T23:59:59.999Z");
        assert_eq!(date_string(f64::NAN), "Invalid Date");
    }

    #[test]
    fn side_effect_free_expressions() {
        for ok in ["document", "a.b.c", " (window.location) ", "$0", "_x.y$"] {
            assert!(side_effect_free(ok), "{ok}");
        }
        for bad in [
            "a()",
            "a.b = 1",
            "location.reload()",
            "a[0]",
            "1",
            "",
            "a..b",
            "x++",
        ] {
            assert!(!side_effect_free(bad), "{bad}");
        }
    }

    #[test]
    fn console_types() {
        assert_eq!(console_type("warn"), "warning");
        assert_eq!(console_type("groupCollapsed"), "startGroupCollapsed");
        assert_eq!(console_type("log"), "log");
    }
}
