//! The natives behind `URLPattern` (the class is in `prelude.js`): the
//! pattern lives in a host object holding a [`rustomium_url::pattern::UrlPattern`].
//!
//! The script side converts a `URLPatternInput` (WebIDL union of
//! `USVString` and `URLPatternInit`) to either a string or an array of the
//! nine init members (`protocol` ... `hash`, then `baseURL`), `undefined`
//! for absent members.

use oxide_js::vm::object::{HostClass, HostData, HostPayload, ObjectKind};
use oxide_js::vm::{CallCtx, JsResult, PropertyKey, Value, Vm};
use rustomium_url::pattern::{COMPONENTS, Init, Input, UrlPattern};

static PATTERN_CLASS: HostClass = HostClass {
    name: "URLPatternData",
    parent: None,
    exotic: None,
};

#[derive(Debug)]
struct PatternPayload(UrlPattern);
impl HostPayload for PatternPayload {}

fn pattern_of<'a>(vm: &'a mut Vm, v: &Value) -> Option<&'a UrlPattern> {
    let Value::Object(o) = v else { return None };
    vm.host_data_mut(*o)?
        .payload_mut::<PatternPayload>()
        .map(|p| &p.0)
}

fn string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

fn opt_string(vm: &mut Vm, v: &Value) -> JsResult<Option<String>> {
    match v {
        Value::Undefined => Ok(None),
        v => string(vm, v).map(Some),
    }
}

/// A string, or an array of the init members.
fn input_of(vm: &mut Vm, v: &Value) -> JsResult<Input> {
    let Value::Object(o) = v else {
        return Ok(Input::String(string(vm, v)?));
    };
    let o = *o;
    let mut init = Init::default();
    for i in 0..9u32 {
        let m = vm.get(o, &PropertyKey::from(i), v)?;
        let m = opt_string(vm, &m)?;
        if i < 8 {
            init.components[i as usize] = m;
        } else {
            init.base_url = m;
        }
    }
    Ok(Input::Init(init))
}

/// `N.upNew(input, baseURL, ignoreCase)`: the pattern handle; throws a
/// `TypeError` for invalid patterns.
fn n_new(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let input = input_of(vm, &c.arg(0))?;
    let base = opt_string(vm, &c.arg(1))?;
    let ignore_case = c.arg(2).to_boolean();
    let pattern = UrlPattern::new(&input, base.as_deref(), ignore_case)
        .map_err(|e| vm.type_error(&format!("Failed to construct 'URLPattern': {e}")))?;
    let mut hd = HostData::new(&PATTERN_CLASS);
    hd.payload = Some(Box::new(PatternPayload(pattern)));
    let proto = vm.current_realm().intrinsics.object_prototype;
    Ok(Value::Object(vm.new_object_with(
        Some(proto),
        ObjectKind::Host(Box::new(hd)),
    )))
}

/// `N.upGet(handle)`: the eight component pattern strings and
/// `hasRegExpGroups`.
fn n_get(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(p) = pattern_of(vm, &c.arg(0)) else {
        return Err(vm.type_error("Illegal invocation"));
    };
    let strings: Vec<String> = (0..COMPONENTS.len())
        .map(|i| p.component(i).to_owned())
        .collect();
    let groups = p.has_regexp_groups();
    let mut values: Vec<Value> = strings.iter().map(|s| Value::str(s)).collect();
    values.push(Value::Bool(groups));
    Ok(Value::Object(vm.new_array(values)))
}

/// `N.upExec(handle, input, baseURL)`: null when there is no match,
/// otherwise per component `[input, name, value, name, value...]`
/// (`undefined` values for groups that did not participate).
fn n_exec(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let input = input_of(vm, &c.arg(1))?;
    let base = opt_string(vm, &c.arg(2))?;
    let Some(p) = pattern_of(vm, &c.arg(0)) else {
        return Err(vm.type_error("Illegal invocation"));
    };
    let result = p.exec(&input, base.as_deref());
    let result = match result {
        Ok(r) => r,
        Err(e) => return Err(vm.type_error(&e.0)),
    };
    let Some(components) = result else {
        return Ok(Value::Null);
    };
    let mut out = Vec::with_capacity(8);
    for r in components {
        let mut flat = vec![Value::str(&r.input)];
        for (name, value) in r.groups {
            flat.push(Value::str(&name));
            flat.push(match value {
                Some(v) => Value::str(&v),
                None => Value::Undefined,
            });
        }
        out.push(Value::Object(vm.new_array(flat)));
    }
    Ok(Value::Object(vm.new_array(out)))
}

/// `N.upCompare(component, left, right)`: -1, 0 or 1.
fn n_compare(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let component = string(vm, &c.arg(0))?;
    let Some(i) = COMPONENTS.iter().position(|&n| n == component) else {
        return Err(vm.type_error(&format!("Invalid component '{component}'")));
    };
    let Some(left) = pattern_of(vm, &c.arg(1)).cloned() else {
        return Err(vm.type_error("Illegal invocation"));
    };
    let Some(right) = pattern_of(vm, &c.arg(2)) else {
        return Err(vm.type_error("Illegal invocation"));
    };
    Ok(Value::Number(
        match UrlPattern::compare_component(i, &left, right) {
            std::cmp::Ordering::Less => -1.0,
            std::cmp::Ordering::Equal => 0.0,
            std::cmp::Ordering::Greater => 1.0,
        },
    ))
}

/// `N.upGenerate(handle, component, flatGroups)`: the generated component
/// value; throws a `TypeError` when it cannot be generated.
fn n_generate(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let component = string(vm, &c.arg(1))?;
    let Some(i) = COMPONENTS.iter().position(|&n| n == component) else {
        return Err(vm.type_error(&format!("Invalid component '{component}'")));
    };
    let mut groups = Vec::new();
    if let Value::Object(o) = c.arg(2) {
        let arr = c.arg(2);
        let len = vm.get(o, &PropertyKey::from_static("length"), &arr)?;
        let len = vm.to_number(&len)? as u32;
        let mut j = 0;
        while j + 1 < len {
            let k = vm.get(o, &PropertyKey::from(j), &arr)?;
            let v = vm.get(o, &PropertyKey::from(j + 1), &arr)?;
            groups.push((string(vm, &k)?, string(vm, &v)?));
            j += 2;
        }
    }
    let Some(p) = pattern_of(vm, &c.arg(0)) else {
        return Err(vm.type_error("Illegal invocation"));
    };
    match p.generate(i, &groups) {
        Ok(s) => Ok(Value::str(&s)),
        Err(e) => Err(vm.type_error(&e.0)),
    }
}

/// The natives `prelude.js` receives.
pub(crate) const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("upNew", 3, n_new),
    ("upGet", 1, n_get),
    ("upExec", 3, n_exec),
    ("upCompare", 3, n_compare),
    ("upGenerate", 3, n_generate),
];
