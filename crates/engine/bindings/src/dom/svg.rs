//! SVG and MathML element interfaces (`SVGElement`, the element interfaces
//! of SVG 2, <https://www.w3.org/TR/SVG2/>, and `MathMLElement`,
//! <https://w3c.github.io/mathml-core/#dom-and-javascript>).
//!
//! These interfaces are described by hand: elements in the SVG namespace
//! get the right prototype chain (`el instanceof SVGElement`,
//! `SVGSVGElement.prototype` patching, which frameworks such as React and
//! many analytics scripts depend on). Constants, and the members of
//! `HTMLOrSVGElement` and `GlobalEventHandlers`, are native
//! ([`install_shared_members`]); the rest is `svg.js`, loaded on first use
//! (`workers/lazy.rs`).

use oxide_js::vm::{CallCtx, JsResult, ObjRef, PropertyKey, Value, Vm};

use crate::generated as g;
use crate::rt::{AttrSpec, HostClass, InterfaceSpec, Iterable, SpecKind, attrs, wrap};

/// The constants `$prefix` + each of `$name`, numbered from 0.
macro_rules! constants {
    ($($prefix:literal: $($name:literal)+;)+) => {{
        const N: usize = 0 $($(+ { let _ = $name; 1 })+)+;
        const LIST: [(&str, f64); N] = {
            let mut list = [("", 0.0); N];
            let mut at = 0;
            $({
                let mut value = 0.0;
                $(
                    list[at] = (concat!($prefix, $name), value);
                    at += 1;
                    value += 1.0;
                )+
                let _ = value;
            })+
            assert!(at == N);
            list
        };
        &LIST
    }};
}

macro_rules! svg_interfaces {
    (@consts) => { &[] };
    (@consts $consts:expr) => { $consts };
    ($( $class:ident, $spec:ident = $name:literal : $pclass:expr, $pspec:expr $(, $consts:expr)?; )*) => {
        $(
            #[doc = concat!("Host class of `", $name, "` objects.")]
            pub static $class: HostClass = HostClass {
                name: $name,
                parent: Some($pclass),
                exotic: None,
            };
            #[doc = concat!("Interface description of `", $name, "`.")]
            pub static $spec: InterfaceSpec = InterfaceSpec {
                name: $name,
                kind: SpecKind::Interface,
                class: &$class,
                parent: Some($pspec),
                proto_key: concat!("%", $name, ".prototype%"),
                ctor_key: concat!("%", $name, "%"),
                constructor: None,
                ctor_length: 0,
                constants: svg_interfaces!(@consts $($consts)?),
                attributes: &[],
                operations: &[],
                static_attributes: &[],
                static_operations: &[],
                iterable: Iterable::None,
                global: false,
                no_interface_object: false,
                aliases: &[],
                unscopables: &[],
            };
        )*

        /// The SVG and MathML interfaces, parents first (for [`crate::rt::install::install_all`]).
        pub static INTERFACES: &[&InterfaceSpec] = &[$(&$spec,)*];
    };
}

svg_interfaces! {
    SVG_ELEMENT_CLASS, SVG_ELEMENT_SPEC = "SVGElement": &g::ELEMENT_CLASS, &g::ELEMENT_SPEC;
    SVG_GRAPHICS_ELEMENT_CLASS, SVG_GRAPHICS_ELEMENT_SPEC = "SVGGraphicsElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_GEOMETRY_ELEMENT_CLASS, SVG_GEOMETRY_ELEMENT_SPEC = "SVGGeometryElement": &SVG_GRAPHICS_ELEMENT_CLASS, &SVG_GRAPHICS_ELEMENT_SPEC;
    SVGSVG_ELEMENT_CLASS, SVGSVG_ELEMENT_SPEC = "SVGSVGElement": &SVG_GRAPHICS_ELEMENT_CLASS, &SVG_GRAPHICS_ELEMENT_SPEC;
    SVGG_ELEMENT_CLASS, SVGG_ELEMENT_SPEC = "SVGGElement": &SVG_GRAPHICS_ELEMENT_CLASS, &SVG_GRAPHICS_ELEMENT_SPEC;
    SVG_DEFS_ELEMENT_CLASS, SVG_DEFS_ELEMENT_SPEC = "SVGDefsElement": &SVG_GRAPHICS_ELEMENT_CLASS, &SVG_GRAPHICS_ELEMENT_SPEC;
    SVG_USE_ELEMENT_CLASS, SVG_USE_ELEMENT_SPEC = "SVGUseElement": &SVG_GRAPHICS_ELEMENT_CLASS, &SVG_GRAPHICS_ELEMENT_SPEC;
    SVG_IMAGE_ELEMENT_CLASS, SVG_IMAGE_ELEMENT_SPEC = "SVGImageElement": &SVG_GRAPHICS_ELEMENT_CLASS, &SVG_GRAPHICS_ELEMENT_SPEC;
    SVGA_ELEMENT_CLASS, SVGA_ELEMENT_SPEC = "SVGAElement": &SVG_GRAPHICS_ELEMENT_CLASS, &SVG_GRAPHICS_ELEMENT_SPEC;
    SVG_SWITCH_ELEMENT_CLASS, SVG_SWITCH_ELEMENT_SPEC = "SVGSwitchElement": &SVG_GRAPHICS_ELEMENT_CLASS, &SVG_GRAPHICS_ELEMENT_SPEC;
    SVG_FOREIGN_OBJECT_ELEMENT_CLASS, SVG_FOREIGN_OBJECT_ELEMENT_SPEC = "SVGForeignObjectElement": &SVG_GRAPHICS_ELEMENT_CLASS, &SVG_GRAPHICS_ELEMENT_SPEC;
    SVG_TEXT_CONTENT_ELEMENT_CLASS, SVG_TEXT_CONTENT_ELEMENT_SPEC = "SVGTextContentElement": &SVG_GRAPHICS_ELEMENT_CLASS, &SVG_GRAPHICS_ELEMENT_SPEC, constants! { "LENGTHADJUST_": "UNKNOWN" "SPACING" "SPACINGANDGLYPHS"; };
    SVG_TEXT_POSITIONING_ELEMENT_CLASS, SVG_TEXT_POSITIONING_ELEMENT_SPEC = "SVGTextPositioningElement": &SVG_TEXT_CONTENT_ELEMENT_CLASS, &SVG_TEXT_CONTENT_ELEMENT_SPEC;
    SVG_TEXT_ELEMENT_CLASS, SVG_TEXT_ELEMENT_SPEC = "SVGTextElement": &SVG_TEXT_POSITIONING_ELEMENT_CLASS, &SVG_TEXT_POSITIONING_ELEMENT_SPEC;
    SVGT_SPAN_ELEMENT_CLASS, SVGT_SPAN_ELEMENT_SPEC = "SVGTSpanElement": &SVG_TEXT_POSITIONING_ELEMENT_CLASS, &SVG_TEXT_POSITIONING_ELEMENT_SPEC;
    SVG_TEXT_PATH_ELEMENT_CLASS, SVG_TEXT_PATH_ELEMENT_SPEC = "SVGTextPathElement": &SVG_TEXT_CONTENT_ELEMENT_CLASS, &SVG_TEXT_CONTENT_ELEMENT_SPEC, constants! { "TEXTPATH_METHODTYPE_": "UNKNOWN" "ALIGN" "STRETCH"; "TEXTPATH_SPACINGTYPE_": "UNKNOWN" "AUTO" "EXACT"; "TEXTPATH_SIDETYPE_": "UNKNOWN" "LEFT" "RIGHT"; };
    SVG_PATH_ELEMENT_CLASS, SVG_PATH_ELEMENT_SPEC = "SVGPathElement": &SVG_GEOMETRY_ELEMENT_CLASS, &SVG_GEOMETRY_ELEMENT_SPEC;
    SVG_RECT_ELEMENT_CLASS, SVG_RECT_ELEMENT_SPEC = "SVGRectElement": &SVG_GEOMETRY_ELEMENT_CLASS, &SVG_GEOMETRY_ELEMENT_SPEC;
    SVG_CIRCLE_ELEMENT_CLASS, SVG_CIRCLE_ELEMENT_SPEC = "SVGCircleElement": &SVG_GEOMETRY_ELEMENT_CLASS, &SVG_GEOMETRY_ELEMENT_SPEC;
    SVG_ELLIPSE_ELEMENT_CLASS, SVG_ELLIPSE_ELEMENT_SPEC = "SVGEllipseElement": &SVG_GEOMETRY_ELEMENT_CLASS, &SVG_GEOMETRY_ELEMENT_SPEC;
    SVG_LINE_ELEMENT_CLASS, SVG_LINE_ELEMENT_SPEC = "SVGLineElement": &SVG_GEOMETRY_ELEMENT_CLASS, &SVG_GEOMETRY_ELEMENT_SPEC;
    SVG_POLYLINE_ELEMENT_CLASS, SVG_POLYLINE_ELEMENT_SPEC = "SVGPolylineElement": &SVG_GEOMETRY_ELEMENT_CLASS, &SVG_GEOMETRY_ELEMENT_SPEC;
    SVG_POLYGON_ELEMENT_CLASS, SVG_POLYGON_ELEMENT_SPEC = "SVGPolygonElement": &SVG_GEOMETRY_ELEMENT_CLASS, &SVG_GEOMETRY_ELEMENT_SPEC;
    SVG_SYMBOL_ELEMENT_CLASS, SVG_SYMBOL_ELEMENT_SPEC = "SVGSymbolElement": &SVG_GRAPHICS_ELEMENT_CLASS, &SVG_GRAPHICS_ELEMENT_SPEC;
    SVG_TITLE_ELEMENT_CLASS, SVG_TITLE_ELEMENT_SPEC = "SVGTitleElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_DESC_ELEMENT_CLASS, SVG_DESC_ELEMENT_SPEC = "SVGDescElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_METADATA_ELEMENT_CLASS, SVG_METADATA_ELEMENT_SPEC = "SVGMetadataElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_STYLE_ELEMENT_CLASS, SVG_STYLE_ELEMENT_SPEC = "SVGStyleElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_SCRIPT_ELEMENT_CLASS, SVG_SCRIPT_ELEMENT_SPEC = "SVGScriptElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_GRADIENT_ELEMENT_CLASS, SVG_GRADIENT_ELEMENT_SPEC = "SVGGradientElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC, constants! { "SVG_SPREADMETHOD_": "UNKNOWN" "PAD" "REFLECT" "REPEAT"; };
    SVG_LINEAR_GRADIENT_ELEMENT_CLASS, SVG_LINEAR_GRADIENT_ELEMENT_SPEC = "SVGLinearGradientElement": &SVG_GRADIENT_ELEMENT_CLASS, &SVG_GRADIENT_ELEMENT_SPEC;
    SVG_RADIAL_GRADIENT_ELEMENT_CLASS, SVG_RADIAL_GRADIENT_ELEMENT_SPEC = "SVGRadialGradientElement": &SVG_GRADIENT_ELEMENT_CLASS, &SVG_GRADIENT_ELEMENT_SPEC;
    SVG_STOP_ELEMENT_CLASS, SVG_STOP_ELEMENT_SPEC = "SVGStopElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_PATTERN_ELEMENT_CLASS, SVG_PATTERN_ELEMENT_SPEC = "SVGPatternElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_CLIP_PATH_ELEMENT_CLASS, SVG_CLIP_PATH_ELEMENT_SPEC = "SVGClipPathElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_MASK_ELEMENT_CLASS, SVG_MASK_ELEMENT_SPEC = "SVGMaskElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_MARKER_ELEMENT_CLASS, SVG_MARKER_ELEMENT_SPEC = "SVGMarkerElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC, constants! { "SVG_MARKERUNITS_": "UNKNOWN" "USERSPACEONUSE" "STROKEWIDTH"; "SVG_MARKER_ORIENT_": "UNKNOWN" "AUTO" "ANGLE" "AUTO_START_REVERSE"; };
    SVG_FILTER_ELEMENT_CLASS, SVG_FILTER_ELEMENT_SPEC = "SVGFilterElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_FE_BLEND_ELEMENT_CLASS, SVG_FE_BLEND_ELEMENT_SPEC = "SVGFEBlendElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC, constants! { "SVG_FEBLEND_MODE_": "UNKNOWN" "NORMAL" "MULTIPLY" "SCREEN" "DARKEN" "LIGHTEN" "OVERLAY" "COLOR_DODGE" "COLOR_BURN" "HARD_LIGHT" "SOFT_LIGHT" "DIFFERENCE" "EXCLUSION" "HUE" "SATURATION" "COLOR" "LUMINOSITY"; };
    SVG_FE_COLOR_MATRIX_ELEMENT_CLASS, SVG_FE_COLOR_MATRIX_ELEMENT_SPEC = "SVGFEColorMatrixElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC, constants! { "SVG_FECOLORMATRIX_TYPE_": "UNKNOWN" "MATRIX" "SATURATE" "HUEROTATE" "LUMINANCETOALPHA"; };
    SVG_FE_COMPONENT_TRANSFER_ELEMENT_CLASS, SVG_FE_COMPONENT_TRANSFER_ELEMENT_SPEC = "SVGFEComponentTransferElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_FE_COMPOSITE_ELEMENT_CLASS, SVG_FE_COMPOSITE_ELEMENT_SPEC = "SVGFECompositeElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC, constants! { "SVG_FECOMPOSITE_OPERATOR_": "UNKNOWN" "OVER" "IN" "OUT" "ATOP" "XOR" "ARITHMETIC" "LIGHTER"; };
    SVG_FE_CONVOLVE_MATRIX_ELEMENT_CLASS, SVG_FE_CONVOLVE_MATRIX_ELEMENT_SPEC = "SVGFEConvolveMatrixElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC, constants! { "SVG_EDGEMODE_": "UNKNOWN" "DUPLICATE" "WRAP" "NONE"; };
    SVG_FE_DIFFUSE_LIGHTING_ELEMENT_CLASS, SVG_FE_DIFFUSE_LIGHTING_ELEMENT_SPEC = "SVGFEDiffuseLightingElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_FE_DISPLACEMENT_MAP_ELEMENT_CLASS, SVG_FE_DISPLACEMENT_MAP_ELEMENT_SPEC = "SVGFEDisplacementMapElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC, constants! { "SVG_CHANNEL_": "UNKNOWN" "R" "G" "B" "A"; };
    SVG_FE_DISTANT_LIGHT_ELEMENT_CLASS, SVG_FE_DISTANT_LIGHT_ELEMENT_SPEC = "SVGFEDistantLightElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_FE_DROP_SHADOW_ELEMENT_CLASS, SVG_FE_DROP_SHADOW_ELEMENT_SPEC = "SVGFEDropShadowElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_FE_FLOOD_ELEMENT_CLASS, SVG_FE_FLOOD_ELEMENT_SPEC = "SVGFEFloodElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_FE_GAUSSIAN_BLUR_ELEMENT_CLASS, SVG_FE_GAUSSIAN_BLUR_ELEMENT_SPEC = "SVGFEGaussianBlurElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC, constants! { "SVG_EDGEMODE_": "UNKNOWN" "DUPLICATE" "WRAP" "NONE"; };
    SVG_FE_IMAGE_ELEMENT_CLASS, SVG_FE_IMAGE_ELEMENT_SPEC = "SVGFEImageElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_FE_MERGE_ELEMENT_CLASS, SVG_FE_MERGE_ELEMENT_SPEC = "SVGFEMergeElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_FE_MERGE_NODE_ELEMENT_CLASS, SVG_FE_MERGE_NODE_ELEMENT_SPEC = "SVGFEMergeNodeElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_FE_MORPHOLOGY_ELEMENT_CLASS, SVG_FE_MORPHOLOGY_ELEMENT_SPEC = "SVGFEMorphologyElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC, constants! { "SVG_MORPHOLOGY_OPERATOR_": "UNKNOWN" "ERODE" "DILATE"; };
    SVG_FE_OFFSET_ELEMENT_CLASS, SVG_FE_OFFSET_ELEMENT_SPEC = "SVGFEOffsetElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_FE_POINT_LIGHT_ELEMENT_CLASS, SVG_FE_POINT_LIGHT_ELEMENT_SPEC = "SVGFEPointLightElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_FE_SPECULAR_LIGHTING_ELEMENT_CLASS, SVG_FE_SPECULAR_LIGHTING_ELEMENT_SPEC = "SVGFESpecularLightingElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_FE_SPOT_LIGHT_ELEMENT_CLASS, SVG_FE_SPOT_LIGHT_ELEMENT_SPEC = "SVGFESpotLightElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_FE_TILE_ELEMENT_CLASS, SVG_FE_TILE_ELEMENT_SPEC = "SVGFETileElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_FE_TURBULENCE_ELEMENT_CLASS, SVG_FE_TURBULENCE_ELEMENT_SPEC = "SVGFETurbulenceElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC, constants! { "SVG_TURBULENCE_TYPE_": "UNKNOWN" "FRACTALNOISE" "TURBULENCE"; "SVG_STITCHTYPE_": "UNKNOWN" "STITCH" "NOSTITCH"; };
    SVG_COMPONENT_TRANSFER_FUNCTION_ELEMENT_CLASS, SVG_COMPONENT_TRANSFER_FUNCTION_ELEMENT_SPEC = "SVGComponentTransferFunctionElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC, constants! { "SVG_FECOMPONENTTRANSFER_TYPE_": "UNKNOWN" "IDENTITY" "TABLE" "DISCRETE" "LINEAR" "GAMMA"; };
    SVG_FE_FUNC_R_ELEMENT_CLASS, SVG_FE_FUNC_R_ELEMENT_SPEC = "SVGFEFuncRElement": &SVG_COMPONENT_TRANSFER_FUNCTION_ELEMENT_CLASS, &SVG_COMPONENT_TRANSFER_FUNCTION_ELEMENT_SPEC;
    SVG_FE_FUNC_G_ELEMENT_CLASS, SVG_FE_FUNC_G_ELEMENT_SPEC = "SVGFEFuncGElement": &SVG_COMPONENT_TRANSFER_FUNCTION_ELEMENT_CLASS, &SVG_COMPONENT_TRANSFER_FUNCTION_ELEMENT_SPEC;
    SVG_FE_FUNC_B_ELEMENT_CLASS, SVG_FE_FUNC_B_ELEMENT_SPEC = "SVGFEFuncBElement": &SVG_COMPONENT_TRANSFER_FUNCTION_ELEMENT_CLASS, &SVG_COMPONENT_TRANSFER_FUNCTION_ELEMENT_SPEC;
    SVG_FE_FUNC_A_ELEMENT_CLASS, SVG_FE_FUNC_A_ELEMENT_SPEC = "SVGFEFuncAElement": &SVG_COMPONENT_TRANSFER_FUNCTION_ELEMENT_CLASS, &SVG_COMPONENT_TRANSFER_FUNCTION_ELEMENT_SPEC;
    SVG_VIEW_ELEMENT_CLASS, SVG_VIEW_ELEMENT_SPEC = "SVGViewElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_ANIMATION_ELEMENT_CLASS, SVG_ANIMATION_ELEMENT_SPEC = "SVGAnimationElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_ANIMATE_ELEMENT_CLASS, SVG_ANIMATE_ELEMENT_SPEC = "SVGAnimateElement": &SVG_ANIMATION_ELEMENT_CLASS, &SVG_ANIMATION_ELEMENT_SPEC;
    SVG_SET_ELEMENT_CLASS, SVG_SET_ELEMENT_SPEC = "SVGSetElement": &SVG_ANIMATION_ELEMENT_CLASS, &SVG_ANIMATION_ELEMENT_SPEC;
    SVG_ANIMATE_MOTION_ELEMENT_CLASS, SVG_ANIMATE_MOTION_ELEMENT_SPEC = "SVGAnimateMotionElement": &SVG_ANIMATION_ELEMENT_CLASS, &SVG_ANIMATION_ELEMENT_SPEC;
    SVG_ANIMATE_TRANSFORM_ELEMENT_CLASS, SVG_ANIMATE_TRANSFORM_ELEMENT_SPEC = "SVGAnimateTransformElement": &SVG_ANIMATION_ELEMENT_CLASS, &SVG_ANIMATION_ELEMENT_SPEC;
    SVG_M_PATH_ELEMENT_CLASS, SVG_M_PATH_ELEMENT_SPEC = "SVGMPathElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    MATH_ML_ELEMENT_CLASS, MATH_ML_ELEMENT_SPEC = "MathMLElement": &g::ELEMENT_CLASS, &g::ELEMENT_SPEC;
}

/// The interface of an element in the SVG namespace by local name
/// (SVG 2 element index; unknown names map to `SVGElement`).
pub fn spec_for_local_name(local: &str) -> &'static InterfaceSpec {
    match local {
        "svg" => &SVGSVG_ELEMENT_SPEC,
        "g" => &SVGG_ELEMENT_SPEC,
        "defs" => &SVG_DEFS_ELEMENT_SPEC,
        "use" => &SVG_USE_ELEMENT_SPEC,
        "image" => &SVG_IMAGE_ELEMENT_SPEC,
        "a" => &SVGA_ELEMENT_SPEC,
        "switch" => &SVG_SWITCH_ELEMENT_SPEC,
        "foreignObject" => &SVG_FOREIGN_OBJECT_ELEMENT_SPEC,
        "text" => &SVG_TEXT_ELEMENT_SPEC,
        "tspan" => &SVGT_SPAN_ELEMENT_SPEC,
        "textPath" => &SVG_TEXT_PATH_ELEMENT_SPEC,
        "path" => &SVG_PATH_ELEMENT_SPEC,
        "rect" => &SVG_RECT_ELEMENT_SPEC,
        "circle" => &SVG_CIRCLE_ELEMENT_SPEC,
        "ellipse" => &SVG_ELLIPSE_ELEMENT_SPEC,
        "line" => &SVG_LINE_ELEMENT_SPEC,
        "polyline" => &SVG_POLYLINE_ELEMENT_SPEC,
        "polygon" => &SVG_POLYGON_ELEMENT_SPEC,
        "symbol" => &SVG_SYMBOL_ELEMENT_SPEC,
        "title" => &SVG_TITLE_ELEMENT_SPEC,
        "desc" => &SVG_DESC_ELEMENT_SPEC,
        "metadata" => &SVG_METADATA_ELEMENT_SPEC,
        "style" => &SVG_STYLE_ELEMENT_SPEC,
        "script" => &SVG_SCRIPT_ELEMENT_SPEC,
        "linearGradient" => &SVG_LINEAR_GRADIENT_ELEMENT_SPEC,
        "radialGradient" => &SVG_RADIAL_GRADIENT_ELEMENT_SPEC,
        "stop" => &SVG_STOP_ELEMENT_SPEC,
        "pattern" => &SVG_PATTERN_ELEMENT_SPEC,
        "clipPath" => &SVG_CLIP_PATH_ELEMENT_SPEC,
        "mask" => &SVG_MASK_ELEMENT_SPEC,
        "marker" => &SVG_MARKER_ELEMENT_SPEC,
        "filter" => &SVG_FILTER_ELEMENT_SPEC,
        "feBlend" => &SVG_FE_BLEND_ELEMENT_SPEC,
        "feColorMatrix" => &SVG_FE_COLOR_MATRIX_ELEMENT_SPEC,
        "feComponentTransfer" => &SVG_FE_COMPONENT_TRANSFER_ELEMENT_SPEC,
        "feComposite" => &SVG_FE_COMPOSITE_ELEMENT_SPEC,
        "feConvolveMatrix" => &SVG_FE_CONVOLVE_MATRIX_ELEMENT_SPEC,
        "feDiffuseLighting" => &SVG_FE_DIFFUSE_LIGHTING_ELEMENT_SPEC,
        "feDisplacementMap" => &SVG_FE_DISPLACEMENT_MAP_ELEMENT_SPEC,
        "feDistantLight" => &SVG_FE_DISTANT_LIGHT_ELEMENT_SPEC,
        "feDropShadow" => &SVG_FE_DROP_SHADOW_ELEMENT_SPEC,
        "feFlood" => &SVG_FE_FLOOD_ELEMENT_SPEC,
        "feGaussianBlur" => &SVG_FE_GAUSSIAN_BLUR_ELEMENT_SPEC,
        "feImage" => &SVG_FE_IMAGE_ELEMENT_SPEC,
        "feMerge" => &SVG_FE_MERGE_ELEMENT_SPEC,
        "feMergeNode" => &SVG_FE_MERGE_NODE_ELEMENT_SPEC,
        "feMorphology" => &SVG_FE_MORPHOLOGY_ELEMENT_SPEC,
        "feOffset" => &SVG_FE_OFFSET_ELEMENT_SPEC,
        "fePointLight" => &SVG_FE_POINT_LIGHT_ELEMENT_SPEC,
        "feSpecularLighting" => &SVG_FE_SPECULAR_LIGHTING_ELEMENT_SPEC,
        "feSpotLight" => &SVG_FE_SPOT_LIGHT_ELEMENT_SPEC,
        "feTile" => &SVG_FE_TILE_ELEMENT_SPEC,
        "feTurbulence" => &SVG_FE_TURBULENCE_ELEMENT_SPEC,
        "feFuncR" => &SVG_FE_FUNC_R_ELEMENT_SPEC,
        "feFuncG" => &SVG_FE_FUNC_G_ELEMENT_SPEC,
        "feFuncB" => &SVG_FE_FUNC_B_ELEMENT_SPEC,
        "feFuncA" => &SVG_FE_FUNC_A_ELEMENT_SPEC,
        "view" => &SVG_VIEW_ELEMENT_SPEC,
        "animate" => &SVG_ANIMATE_ELEMENT_SPEC,
        "animateMotion" => &SVG_ANIMATE_MOTION_ELEMENT_SPEC,
        "animateTransform" => &SVG_ANIMATE_TRANSFORM_ELEMENT_SPEC,
        "set" => &SVG_SET_ELEMENT_SPEC,
        "mpath" => &SVG_M_PATH_ELEMENT_SPEC,
        _ => &SVG_ELEMENT_SPEC,
    }
}

/// The class whose members `SVGElement` and `MathMLElement` share, if
/// `this` is of one of them.
fn this_foreign(vm: &mut Vm, this: &Value) -> JsResult<rustomium_dom::NodeId> {
    if let Value::Object(o) = this
        && vm.host_data(*o).is_some_and(|h| {
            h.class.is_a(&SVG_ELEMENT_CLASS) || h.class.is_a(&MATH_ML_ELEMENT_CLASS)
        })
        && let Some(n) = wrap::node_of_value(vm, this)
    {
        return Ok(n);
    }
    Err(vm.type_error("Illegal invocation"))
}

fn get_dataset(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let n = this_foreign(vm, &c.this)?;
    crate::dom::collections::dataset(vm, n).map(Value::Object)
}

fn get_autofocus(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let n = this_foreign(vm, &c.this)?;
    Ok(Value::Bool(crate::rt::reflect::get_bool(
        vm,
        n,
        "autofocus",
    )))
}

fn set_autofocus(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let n = this_foreign(vm, &c.this)?;
    let on = c.arg(0).to_boolean();
    crate::rt::reflect::set_bool(vm, n, "autofocus", on)?;
    Ok(Value::Undefined)
}

fn get_tab_index(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let n = this_foreign(vm, &c.this)?;
    // <https://html.spec.whatwg.org/multipage/interaction.html#dom-tabindex>:
    // 0 for the SVG `a` element.
    let default = {
        let env = crate::state::env(vm);
        let dom = env.dom.borrow();
        let link = dom.element(n).is_some_and(|e| {
            &*e.local_name == "a" && e.namespace == Some(rustomium_dom::Namespace::Svg)
        });
        if link { 0 } else { -1 }
    };
    Ok(Value::Number(f64::from(crate::rt::reflect::get_long(
        vm, n, "tabindex", default,
    ))))
}

fn set_tab_index(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let n = this_foreign(vm, &c.this)?;
    let v = vm.to_int32(&c.arg(0))?;
    crate::rt::reflect::set_long(vm, n, "tabindex", v)?;
    Ok(Value::Undefined)
}

/// The members of `HTMLOrSVGElement` that are not in the preludes.
static SHARED: &[AttrSpec] = &[
    AttrSpec {
        name: "dataset",
        get: Some(get_dataset),
        set: None,
        unforgeable: false,
    },
    AttrSpec {
        name: "autofocus",
        get: Some(get_autofocus),
        set: Some(set_autofocus),
        unforgeable: false,
    },
    AttrSpec {
        name: "tabIndex",
        get: Some(get_tab_index),
        set: Some(set_tab_index),
        unforgeable: false,
    },
];

/// The prototypes of `SVGElement` and `MathMLElement` in the current realm.
fn prototypes(vm: &Vm) -> [ObjRef; 2] {
    [&SVG_ELEMENT_SPEC, &MATH_ML_ELEMENT_SPEC].map(|s| crate::rt::interface_proto(vm, s))
}

/// Copies the accessors of `HTMLElement.prototype` whose name `pick`
/// accepts to `SVGElement.prototype` and `MathMLElement.prototype`: the
/// same functions, so that they cost a property each (their checks accept
/// any element, `rt::event_handler_get`).
pub(crate) fn copy_html_members(vm: &mut Vm, pick: impl Fn(&str) -> bool) {
    let html = crate::rt::interface_proto(vm, &g::HTML_ELEMENT_SPEC);
    let keys: Vec<PropertyKey> = crate::view::string_keys(vm, html).collect();
    for key in keys {
        let PropertyKey::String(name) = &key else {
            continue;
        };
        if !pick(&name.to_rust_string()) {
            continue;
        }
        let Some(d) = vm.ordinary_get_own(html, &key) else {
            continue;
        };
        for proto in prototypes(vm) {
            if vm.ordinary_get_own(proto, &key).is_some() {
                continue;
            }
            let object = |v: &Option<Value>| match v {
                Some(Value::Object(o)) => Some(*o),
                _ => None,
            };
            match &d.value {
                Some(v) => vm.define_value(proto, key.clone(), v.clone(), attrs::WEC),
                None => vm.define_accessor(
                    proto,
                    key.clone(),
                    object(&d.get),
                    object(&d.set),
                    attrs::CONFIGURABLE | attrs::ENUMERABLE,
                ),
            }
        }
    }
}

/// Defines the event handlers (`GlobalEventHandlers`) and the native part
/// of `HTMLOrSVGElement` on `SVGElement` and `MathMLElement`, after the
/// interfaces are installed.
pub(crate) fn install_shared_members(vm: &mut Vm) {
    copy_html_members(vm, |name| name.starts_with("on"));
    let accessors: Vec<_> = SHARED
        .iter()
        .map(|a| {
            let get = a
                .get
                .map(|f| vm.new_native(format!("get {}", a.name).as_str(), 0, f, false));
            let set = a
                .set
                .map(|f| vm.new_native(format!("set {}", a.name).as_str(), 1, f, false));
            (a.name, get, set)
        })
        .collect();
    for proto in prototypes(vm) {
        for &(name, get, set) in &accessors {
            vm.define_accessor(
                proto,
                PropertyKey::from_static(name),
                get,
                set,
                attrs::CONFIGURABLE | attrs::ENUMERABLE,
            );
        }
    }
}

/// `N.htmlMembers()` (compat.js): copies the members of
/// `HTMLOrSVGElement` and `GlobalEventHandlers` the preludes defined on
/// `HTMLElement`.
pub(crate) fn n_html_members(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    copy_html_members(vm, |name| {
        name.starts_with("on") || matches!(name, "nonce" | "focus" | "blur")
    });
    Ok(Value::Undefined)
}

/// `N.isElement(value, name)` (svg.js): whether `value` is an element of
/// the interface `name`, one of [`INTERFACES`].
pub(crate) fn n_is_element(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let (Value::Object(o), Value::String(name)) = (c.arg(0), c.arg(1)) else {
        return Ok(Value::Bool(false));
    };
    let mut class = vm.host_data(o).map(|h| h.class);
    while let Some(k) = class {
        if name.eq_str(k.name) {
            return Ok(Value::Bool(true));
        }
        class = k.parent;
    }
    Ok(Value::Bool(false))
}

/// `N.nodeList(nodes)` (svg.js): a static `NodeList`.
pub(crate) fn n_node_list(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let mut nodes = Vec::new();
    if let Value::Object(list) = c.arg(0) {
        let n = vm.get_prop(list, "length")?;
        let n = vm.to_number(&n)? as u32;
        for i in 0..n {
            let v = vm.get_v(&c.arg(0), &PropertyKey::from(i.to_string().as_str()))?;
            nodes.extend(wrap::node_of_value(vm, &v));
        }
    }
    let list = crate::dom::collections::new_node_list(
        vm,
        crate::dom::collections::ListKind::Static(nodes),
    );
    Ok(Value::Object(list))
}

/// `N.relList(element)` (svg.js): the `relList` of an SVG `a` element.
pub(crate) fn n_rel_list(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let n = this_foreign(vm, &c.arg(0))?;
    crate::dom::collections::token_list_for(vm, n, "rel").map(Value::Object)
}
