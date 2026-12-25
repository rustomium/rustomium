//! Geometry Interfaces (<https://drafts.csswg.org/geometry-1/>): points,
//! matrices and quads are in `geometry.js`, loaded at the first use
//! (`DOMRect`, which layout answers with, is in `prelude.js`). The native
//! here parses the transform lists of `new DOMMatrix(text)`.

use oxide_js::vm::{CallCtx, JsResult, Value, Vm};
use rustomium_style::computed::TransformFunction;

pub(crate) const GEOMETRY_PRELUDE: &str = include_str!("geometry.js");

/// The globals it defines (the aliases in windows only).
pub(crate) const GLOBALS: &[&str] = &[
    "DOMPointReadOnly",
    "DOMPoint",
    "DOMMatrixReadOnly",
    "DOMMatrix",
    "DOMQuad",
    "SVGPoint",
    "SVGMatrix",
    "WebKitCSSMatrix",
];

/// `N.parseTransform(text)`: a CSS `<transform-list>` (or `none`) as an
/// array of `[function, argument…]` (lengths in px, angles in degrees), or
/// `null` if it is not valid. Relative lengths are computed against
/// nothing in particular: `geometry.js` refuses them.
fn n_parse_transform(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    use TransformFunction as T;
    let text = vm.to_string(&c.arg(0))?.to_rust_string();
    let Some(list) = rustomium_style::transform::parse_transform_text(&text) else {
        return Ok(Value::Null);
    };
    let mut out = Vec::with_capacity(list.len());
    for f in &list {
        let (name, args): (&str, Vec<f32>) = match f {
            T::Matrix(m) => ("matrix", m.to_vec()),
            T::Matrix3d(m) => ("matrix3d", m.to_vec()),
            T::Translate(x, y, z) => ("translate", vec![x.px, y.px, z.px]),
            T::Scale(x, y, z) => ("scale", vec![*x, *y, *z]),
            T::Rotate(a) => ("rotate", vec![*a]),
            T::Rotate3d(x, y, z, a) => ("rotate3d", vec![*x, *y, *z, *a]),
            T::Skew(a, b) => ("skew", vec![*a, *b]),
            T::Perspective(d) => ("perspective", d.iter().map(|d| d.px).collect()),
        };
        let mut item = vec![Value::str(name)];
        item.extend(args.into_iter().map(|v| Value::Number(f64::from(v))));
        out.push(Value::Object(vm.new_array(item)));
    }
    Ok(Value::Object(vm.new_array(out)))
}

/// Runs [`GEOMETRY_PRELUDE`] in the current realm.
pub(crate) fn install_geometry_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(
        vm,
        "rustomium:geometry",
        GEOMETRY_PRELUDE,
        &[("parseTransform", 1, n_parse_transform)],
    );
}
