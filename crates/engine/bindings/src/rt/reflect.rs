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

/// The rules for parsing non-negative integers.
///
/// <https://html.spec.whatwg.org/multipage/common-microsyntaxes.html#rules-for-parsing-non-negative-integers>
pub fn parse_non_negative_integer(s: &str) -> Option<i64> {
    parse_integer(s).filter(|v| *v >= 0)
}

/// Largest value reflected by `long` and `unsigned long` attributes.
const MAX_REFLECTED: i64 = 2_147_483_647;

/// `long` reflection limited to only non-negative numbers (`maxLength`):
/// -1 (or the default) when the attribute is missing or out of range.
pub fn get_long_non_negative(vm: &mut Vm, el: NodeId, name: &str, default: i32) -> i32 {
    match get_attr(vm, el, name).and_then(|v| parse_non_negative_integer(&v)) {
        Some(v) if v <= MAX_REFLECTED => v as i32,
        _ => default,
    }
}

/// Sets a `long` reflected attribute limited to only non-negative numbers:
/// negative values throw an `IndexSizeError`.
pub fn set_long_non_negative(vm: &mut Vm, el: NodeId, name: &str, value: i32) -> JsResult<()> {
    if value < 0 {
        return Err(super::dom_exception(
            vm,
            "IndexSizeError",
            &format!("The value provided ({value}) is negative."),
        ));
    }
    set_long(vm, el, name, value)
}

/// `unsigned long` reflection.
pub fn get_unsigned_long(vm: &mut Vm, el: NodeId, name: &str, default: u32) -> u32 {
    get_unsigned_long_limited(vm, el, name, 0, u32::MAX, Some(default), false)
}

/// `unsigned long` reflection, optionally limited to only positive numbers
/// (`minimum` 1) or clamped to the range \[`minimum`, `maximum`\]
/// (`clamped`); `maximum` is capped at 2147483647.
pub fn get_unsigned_long_limited(
    vm: &mut Vm,
    el: NodeId,
    name: &str,
    minimum: u32,
    maximum: u32,
    default: Option<u32>,
    clamped: bool,
) -> u32 {
    let (min, max) = (i64::from(minimum), i64::from(maximum).min(MAX_REFLECTED));
    if let Some(v) = get_attr(vm, el, name).and_then(|v| parse_non_negative_integer(&v)) {
        if (min..=max).contains(&v) {
            return v as u32;
        }
        if clamped {
            return if v < min { minimum } else { max as u32 };
        }
    }
    default.unwrap_or(minimum)
}

/// Sets an `unsigned long` reflected attribute.
pub fn set_unsigned_long(vm: &mut Vm, el: NodeId, name: &str, value: u32) -> JsResult<()> {
    set_unsigned_long_limited(vm, el, name, value, 0, None, false)
}

/// Sets an `unsigned long` reflected attribute with the given `minimum` (1
/// when limited to only positive numbers, with or without fallback) and
/// default: out-of-range values store the default (or the minimum);
/// `throw_on_zero` (limited to only positive numbers) makes 0 throw an
/// `IndexSizeError`.
pub fn set_unsigned_long_limited(
    vm: &mut Vm,
    el: NodeId,
    name: &str,
    value: u32,
    minimum: u32,
    default: Option<u32>,
    throw_on_zero: bool,
) -> JsResult<()> {
    if throw_on_zero && value == 0 {
        return Err(super::dom_exception(
            vm,
            "IndexSizeError",
            "The value provided is 0, which is an invalid size.",
        ));
    }
    let v = if (i64::from(minimum)..=MAX_REFLECTED).contains(&i64::from(value)) {
        value
    } else {
        default.unwrap_or(minimum)
    };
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

/// `double` reflection limited to only positive numbers.
pub fn get_double_positive(vm: &mut Vm, el: NodeId, name: &str, default: f64) -> f64 {
    get_attr(vm, el, name)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(default)
}

/// Sets a `double` reflected attribute limited to only positive numbers:
/// values that are not greater than zero are ignored.
pub fn set_double_positive(vm: &mut Vm, el: NodeId, name: &str, value: f64) -> JsResult<()> {
    if value > 0.0 {
        set_double(vm, el, name, value)?;
    }
    Ok(())
}

/// Enumerated attribute reflection limited to only known values: the
/// canonical keyword (`keywords` are lowercase) of the attribute's state,
/// matched ASCII case-insensitively; `missing` and `invalid` are the
/// keywords of its missing value default and invalid value default ("" for
/// no state).
///
/// <https://html.spec.whatwg.org/multipage/common-dom-interfaces.html#limited-to-only-known-values>
pub fn get_enumerated(
    vm: &mut Vm,
    el: NodeId,
    name: &str,
    keywords: &[&str],
    missing: &str,
    invalid: &str,
) -> String {
    match get_attr(vm, el, name) {
        None => missing.to_owned(),
        Some(v) => keywords
            .iter()
            .find(|k| k.eq_ignore_ascii_case(&v))
            .map_or(invalid, |k| k)
            .to_owned(),
    }
}

/// The keywords of the `referrerpolicy` attribute (its empty-string
/// keyword included).
///
/// <https://w3c.github.io/webappsec-referrer-policy/#referrer-policies>
pub const REFERRER_POLICIES: &[&str] = &[
    "",
    "no-referrer",
    "no-referrer-when-downgrade",
    "same-origin",
    "origin",
    "strict-origin",
    "origin-when-cross-origin",
    "strict-origin-when-cross-origin",
    "unsafe-url",
];

/// `referrerPolicy` (`img`, `iframe`, `a`, `area`, `link`, `script`).
pub fn get_referrer_policy(vm: &mut Vm, el: NodeId) -> String {
    get_enumerated(vm, el, "referrerpolicy", REFERRER_POLICIES, "", "")
}

/// `fetchPriority` (`img`, `link`, `script`).
pub fn get_fetch_priority(vm: &mut Vm, el: NodeId) -> String {
    get_enumerated(
        vm,
        el,
        "fetchpriority",
        &["high", "low", "auto"],
        "auto",
        "auto",
    )
}

/// `loading` (`img`, `iframe`): the lazy loading attribute.
pub fn get_loading(vm: &mut Vm, el: NodeId) -> String {
    get_enumerated(vm, el, "loading", &["lazy", "eager"], "eager", "eager")
}

/// A `DOMTokenList` reflecting the attribute (`[SameObject]`).
pub fn token_list(vm: &mut Vm, el: NodeId, name: &'static str) -> JsResult<ObjRef> {
    crate::dom::collections::token_list_for(vm, el, name)
}
