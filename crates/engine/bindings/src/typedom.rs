//! CSS Typed OM (<https://drafts.css-houdini.org/css-typed-om-1/>): all of
//! it is in `typedom.js`, loaded at the first use, over the natives of
//! `getComputedStyle()`.

use oxide_js::vm::Vm;

pub(crate) const TYPEDOM_PRELUDE: &str = include_str!("typedom.js");

/// The globals it defines.
pub(crate) const GLOBALS: &[&str] = &[
    "CSSStyleValue",
    "CSSImageValue",
    "CSSKeywordValue",
    "CSSVariableReferenceValue",
    "CSSUnparsedValue",
    "CSSNumericValue",
    "CSSUnitValue",
    "CSSMathValue",
    "CSSNumericArray",
    "CSSMathSum",
    "CSSMathProduct",
    "CSSMathMin",
    "CSSMathMax",
    "CSSMathNegate",
    "CSSMathInvert",
    "CSSMathClamp",
    "CSSTransformComponent",
    "CSSTranslate",
    "CSSRotate",
    "CSSScale",
    "CSSSkew",
    "CSSSkewX",
    "CSSSkewY",
    "CSSPerspective",
    "CSSMatrixComponent",
    "CSSTransformValue",
    "StylePropertyMapReadOnly",
    "StylePropertyMap",
];

/// Runs [`TYPEDOM_PRELUDE`] in the current realm.
pub(crate) fn install_typedom_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(
        vm,
        "rustomium:typedom",
        TYPEDOM_PRELUDE,
        crate::view::STYLE_NATIVES,
    );
}
