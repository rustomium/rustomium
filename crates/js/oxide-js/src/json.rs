//! Conversions between [`Value`] and `serde_json::Value` (Cargo feature
//! `serde_json`).

use crate::context::Context;
use crate::error::JsError;
use crate::object::{Array, Object};
use crate::value::Value;

/// Maximum nesting depth converted (deeper structures are an error).
const MAX_DEPTH: usize = 512;

impl Value {
    /// Converts JSON data to a JavaScript value (objects and arrays are
    /// created in `cx`'s runtime).
    ///
    /// ```
    /// let mut rt = oxide_js::Runtime::new();
    /// let v = oxide_js::Value::from_json(&mut rt, &serde_json::json!({"a": [1, true, null]}));
    /// rt.set_global("data", v).unwrap();
    /// assert_eq!(rt.eval_as::<String>("JSON.stringify(data)").unwrap(), r#"{"a":[1,true,null]}"#);
    /// ```
    pub fn from_json(cx: &mut impl Context, json: &serde_json::Value) -> Value {
        match json {
            serde_json::Value::Null => Value::Null,
            serde_json::Value::Bool(b) => Value::Bool(*b),
            serde_json::Value::Number(n) => Value::Number(n.as_f64().unwrap_or(f64::NAN)),
            serde_json::Value::String(s) => Value::from(s.as_str()),
            serde_json::Value::Array(items) => {
                let values: Vec<Value> = items.iter().map(|v| Value::from_json(cx, v)).collect();
                Array::from_values(cx, values).into()
            }
            serde_json::Value::Object(map) => {
                let o = Object::new(cx);
                for (k, v) in map {
                    let v = Value::from_json(cx, v);
                    // A fresh ordinary object accepts every data property.
                    let _ = o.set(cx, k.as_str(), v);
                }
                o.into()
            }
        }
    }

    /// Converts the value to JSON data like `JSON.stringify` would see it:
    /// own enumerable string-keyed properties, `undefined` / functions /
    /// symbols omitted in objects and `null` in arrays, non-finite numbers
    /// as `null`. Fails for BigInts, cycles and nesting deeper than 512.
    /// `toJSON` methods are not called.
    pub fn to_json(&self, cx: &mut impl Context) -> Result<serde_json::Value, JsError> {
        let mut stack = Vec::new();
        to_json_inner(cx, self, &mut stack)?
            .ok_or_else(|| JsError::type_error("value is not representable as JSON"))
    }
}

fn to_json_inner(
    cx: &mut impl Context,
    v: &Value,
    stack: &mut Vec<Object>,
) -> Result<Option<serde_json::Value>, JsError> {
    Ok(Some(match v {
        Value::Undefined | Value::Symbol(_) => return Ok(None),
        Value::Null => serde_json::Value::Null,
        Value::Bool(b) => serde_json::Value::Bool(*b),
        // Integral values print without a fraction, as in JS.
        Value::Number(n) if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 => {
            serde_json::Value::from(*n as i64)
        }
        Value::Number(n) => serde_json::Number::from_f64(*n)
            .map_or(serde_json::Value::Null, serde_json::Value::Number),
        Value::String(s) => serde_json::Value::String(s.to_string_lossy()),
        Value::BigInt(_) => {
            return Err(JsError::type_error(
                "BigInt value can't be serialized in JSON",
            ));
        }
        Value::Object(o) => {
            if o.is_function() {
                return Ok(None);
            }
            if stack.contains(o) {
                return Err(JsError::type_error("Converting circular structure to JSON"));
            }
            if stack.len() >= MAX_DEPTH {
                return Err(JsError::range_error("JSON nesting too deep"));
            }
            stack.push(o.clone());
            let out = if o.is_array() {
                let items = Array(o.clone()).to_vec(cx)?;
                let mut out = Vec::with_capacity(items.len());
                for item in &items {
                    out.push(to_json_inner(cx, item, stack)?.unwrap_or(serde_json::Value::Null));
                }
                serde_json::Value::Array(out)
            } else {
                let mut map = serde_json::Map::new();
                for k in o.keys(cx)? {
                    let item = o.get(cx, k.as_str())?;
                    if let Some(j) = to_json_inner(cx, &item, stack)? {
                        map.insert(k, j);
                    }
                }
                serde_json::Value::Object(map)
            };
            stack.pop();
            out
        }
    }))
}
