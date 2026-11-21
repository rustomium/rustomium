//! Reflection of content attributes by IDL attributes (`[Reflect]`).
//!
//! <https://html.spec.whatwg.org/multipage/common-dom-interfaces.html#reflecting-content-attributes-in-idl-attributes>

use super::{JsResult, NodeId, ObjRef, Vm};
use crate::dom::attrs;
use crate::state::env;

/// The attribute value, if present.
pub fn get_attr(vm: &Vm, el: NodeId, name: &str) -> Option<String> {
    env(vm)
        .dom
        .borrow()
        .get_attribute(el, name)
        .map(str::to_owned)
}

/// `DOMString` / `USVString` reflection: the value or "".
pub fn get_string(vm: &mut Vm, el: NodeId, name: &str) -> String {
    get_attr(vm, el, name).unwrap_or_default()
}

/// Sets the content attribute.
pub fn set_string(vm: &mut Vm, el: NodeId, name: &str, value: &str) -> JsResult<()> {
    attrs::set_attribute_value(vm, el, name, value);
    Ok(())
}

/// URL reflection: the attribute resolved against the document base URL.
pub fn get_url(vm: &mut Vm, el: NodeId, name: &str) -> String {
    match get_attr(vm, el, name) {
        Some(v) => crate::dom::html::resolve_url(vm, el, &v),
        None => String::new(),
    }
}

/// Nullable `DOMString` reflection.
pub fn get_nullable_string(vm: &mut Vm, el: NodeId, name: &str) -> Option<String> {
    get_attr(vm, el, name)
}

/// Sets or removes the content attribute.
pub fn set_nullable_string(
    vm: &mut Vm,
    el: NodeId,
    name: &str,
    value: Option<&str>,
) -> JsResult<()> {
    match value {
        Some(v) => attrs::set_attribute_value(vm, el, name, v),
        None => attrs::remove_attribute_by_name(vm, el, name),
    }
    Ok(())
}

/// `boolean` reflection: presence of the attribute.
pub fn get_bool(vm: &mut Vm, el: NodeId, name: &str) -> bool {
    get_attr(vm, el, name).is_some()
}

/// Adds (empty) or removes the attribute.
pub fn set_bool(vm: &mut Vm, el: NodeId, name: &str, value: bool) -> JsResult<()> {
    if value {
        attrs::set_attribute_value(vm, el, name, "");
    } else {
        attrs::remove_attribute_by_name(vm, el, name);
    }
    Ok(())
}

/// The rules for parsing integers.
///
/// <https://html.spec.whatwg.org/multipage/common-microsyntaxes.html#rules-for-parsing-integers>
pub fn parse_integer(s: &str) -> Option<i64> {
    let s = s.trim_start_matches(['\t', '\n', '\x0C', '\r', ' ']);
    let (neg, rest) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    let v: i64 = digits.parse().unwrap_or(i64::MAX);
    Some(if neg { -v } else { v })
}

/// `long` reflection.
pub fn get_long(vm: &mut Vm, el: NodeId, name: &str, default: i32) -> i32 {
    match get_attr(vm, el, name).and_then(|v| parse_integer(&v)) {
        Some(v) if (i64::from(i32::MIN)..=i64::from(i32::MAX)).contains(&v) => v as i32,
        _ => default,
    }
}

/// Sets a `long` reflected attribute.
pub fn set_long(vm: &mut Vm, el: NodeId, name: &str, value: i32) -> JsResult<()> {
    attrs::set_attribute_value(vm, el, name, &value.to_string());
    Ok(())
}

/// `unsigned long` reflection.
pub fn get_unsigned_long(vm: &mut Vm, el: NodeId, name: &str, default: u32) -> u32 {
    match get_attr(vm, el, name).and_then(|v| parse_integer(&v)) {
        Some(v) if (0..=2_147_483_647).contains(&v) => v as u32,
        _ => default,
    }
}

/// Sets an `unsigned long` reflected attribute.
pub fn set_unsigned_long(vm: &mut Vm, el: NodeId, name: &str, value: u32) -> JsResult<()> {
    let v = if value > 2_147_483_647 { 0 } else { value };
    attrs::set_attribute_value(vm, el, name, &v.to_string());
    Ok(())
}

/// `double` reflection.
pub fn get_double(vm: &mut Vm, el: NodeId, name: &str, default: f64) -> f64 {
    get_attr(vm, el, name)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(default)
}

/// Sets a `double` reflected attribute.
pub fn set_double(vm: &mut Vm, el: NodeId, name: &str, value: f64) -> JsResult<()> {
    let s = oxide_js::vm::conv::number_to_jsstr(value).to_rust_string();
    attrs::set_attribute_value(vm, el, name, &s);
    Ok(())
}

/// A `DOMTokenList` reflecting the attribute (`[SameObject]`).
pub fn token_list(vm: &mut Vm, el: NodeId, name: &'static str) -> JsResult<ObjRef> {
    crate::dom::collections::token_list_for(vm, el, name)
}
