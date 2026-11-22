//! SVG element interfaces (`SVGElement` and the common element-specific
//! interfaces of SVG 2, <https://www.w3.org/TR/SVG2/>).
//!
//! The SVG IDL is not vendored, so these interfaces are described by hand
//! here, without IDL members: elements in the SVG namespace get the right
//! prototype chain (`el instanceof SVGElement`, `SVGSVGElement.prototype`
//! patching, which frameworks such as React and many analytics scripts
//! depend on), and the few members pages commonly use (`getBBox()`,
//! `ownerSVGElement`, `dataset`, `focus()`, …) are defined in JavaScript by
//! the compatibility prelude (`compat.js`).

use crate::generated as g;
use crate::rt::{HostClass, InterfaceSpec, Iterable, SpecKind};

macro_rules! svg_interfaces {
    ($( $class:ident, $spec:ident = $name:literal : $pclass:expr, $pspec:expr; )*) => {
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
                constants: &[],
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

        /// The SVG interfaces, parents first (for [`crate::rt::install::install_all`]).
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
    SVG_TEXT_CONTENT_ELEMENT_CLASS, SVG_TEXT_CONTENT_ELEMENT_SPEC = "SVGTextContentElement": &SVG_GRAPHICS_ELEMENT_CLASS, &SVG_GRAPHICS_ELEMENT_SPEC;
    SVG_TEXT_POSITIONING_ELEMENT_CLASS, SVG_TEXT_POSITIONING_ELEMENT_SPEC = "SVGTextPositioningElement": &SVG_TEXT_CONTENT_ELEMENT_CLASS, &SVG_TEXT_CONTENT_ELEMENT_SPEC;
    SVG_TEXT_ELEMENT_CLASS, SVG_TEXT_ELEMENT_SPEC = "SVGTextElement": &SVG_TEXT_POSITIONING_ELEMENT_CLASS, &SVG_TEXT_POSITIONING_ELEMENT_SPEC;
    SVGT_SPAN_ELEMENT_CLASS, SVGT_SPAN_ELEMENT_SPEC = "SVGTSpanElement": &SVG_TEXT_POSITIONING_ELEMENT_CLASS, &SVG_TEXT_POSITIONING_ELEMENT_SPEC;
    SVG_TEXT_PATH_ELEMENT_CLASS, SVG_TEXT_PATH_ELEMENT_SPEC = "SVGTextPathElement": &SVG_TEXT_CONTENT_ELEMENT_CLASS, &SVG_TEXT_CONTENT_ELEMENT_SPEC;
    SVG_PATH_ELEMENT_CLASS, SVG_PATH_ELEMENT_SPEC = "SVGPathElement": &SVG_GEOMETRY_ELEMENT_CLASS, &SVG_GEOMETRY_ELEMENT_SPEC;
    SVG_RECT_ELEMENT_CLASS, SVG_RECT_ELEMENT_SPEC = "SVGRectElement": &SVG_GEOMETRY_ELEMENT_CLASS, &SVG_GEOMETRY_ELEMENT_SPEC;
    SVG_CIRCLE_ELEMENT_CLASS, SVG_CIRCLE_ELEMENT_SPEC = "SVGCircleElement": &SVG_GEOMETRY_ELEMENT_CLASS, &SVG_GEOMETRY_ELEMENT_SPEC;
    SVG_ELLIPSE_ELEMENT_CLASS, SVG_ELLIPSE_ELEMENT_SPEC = "SVGEllipseElement": &SVG_GEOMETRY_ELEMENT_CLASS, &SVG_GEOMETRY_ELEMENT_SPEC;
    SVG_LINE_ELEMENT_CLASS, SVG_LINE_ELEMENT_SPEC = "SVGLineElement": &SVG_GEOMETRY_ELEMENT_CLASS, &SVG_GEOMETRY_ELEMENT_SPEC;
    SVG_POLYLINE_ELEMENT_CLASS, SVG_POLYLINE_ELEMENT_SPEC = "SVGPolylineElement": &SVG_GEOMETRY_ELEMENT_CLASS, &SVG_GEOMETRY_ELEMENT_SPEC;
    SVG_POLYGON_ELEMENT_CLASS, SVG_POLYGON_ELEMENT_SPEC = "SVGPolygonElement": &SVG_GEOMETRY_ELEMENT_CLASS, &SVG_GEOMETRY_ELEMENT_SPEC;
    SVG_SYMBOL_ELEMENT_CLASS, SVG_SYMBOL_ELEMENT_SPEC = "SVGSymbolElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_TITLE_ELEMENT_CLASS, SVG_TITLE_ELEMENT_SPEC = "SVGTitleElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_DESC_ELEMENT_CLASS, SVG_DESC_ELEMENT_SPEC = "SVGDescElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_METADATA_ELEMENT_CLASS, SVG_METADATA_ELEMENT_SPEC = "SVGMetadataElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_STYLE_ELEMENT_CLASS, SVG_STYLE_ELEMENT_SPEC = "SVGStyleElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_SCRIPT_ELEMENT_CLASS, SVG_SCRIPT_ELEMENT_SPEC = "SVGScriptElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_GRADIENT_ELEMENT_CLASS, SVG_GRADIENT_ELEMENT_SPEC = "SVGGradientElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_LINEAR_GRADIENT_ELEMENT_CLASS, SVG_LINEAR_GRADIENT_ELEMENT_SPEC = "SVGLinearGradientElement": &SVG_GRADIENT_ELEMENT_CLASS, &SVG_GRADIENT_ELEMENT_SPEC;
    SVG_RADIAL_GRADIENT_ELEMENT_CLASS, SVG_RADIAL_GRADIENT_ELEMENT_SPEC = "SVGRadialGradientElement": &SVG_GRADIENT_ELEMENT_CLASS, &SVG_GRADIENT_ELEMENT_SPEC;
    SVG_STOP_ELEMENT_CLASS, SVG_STOP_ELEMENT_SPEC = "SVGStopElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_PATTERN_ELEMENT_CLASS, SVG_PATTERN_ELEMENT_SPEC = "SVGPatternElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_CLIP_PATH_ELEMENT_CLASS, SVG_CLIP_PATH_ELEMENT_SPEC = "SVGClipPathElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_MASK_ELEMENT_CLASS, SVG_MASK_ELEMENT_SPEC = "SVGMaskElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_MARKER_ELEMENT_CLASS, SVG_MARKER_ELEMENT_SPEC = "SVGMarkerElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_FILTER_ELEMENT_CLASS, SVG_FILTER_ELEMENT_SPEC = "SVGFilterElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_VIEW_ELEMENT_CLASS, SVG_VIEW_ELEMENT_SPEC = "SVGViewElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
    SVG_ANIMATION_ELEMENT_CLASS, SVG_ANIMATION_ELEMENT_SPEC = "SVGAnimationElement": &SVG_ELEMENT_CLASS, &SVG_ELEMENT_SPEC;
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
        "view" => &SVG_VIEW_ELEMENT_SPEC,
        "animate" | "animateMotion" | "animateTransform" | "set" => &SVG_ANIMATION_ELEMENT_SPEC,
        _ => &SVG_ELEMENT_SPEC,
    }
}
