//! SVG presentation properties: painting (`fill`, `stroke`, `stroke-*`,
//! `paint-order`, markers), `clip-rule`/`clip-path`, gradient stops,
//! `vector-effect`, text alignment, and the SVG 2 geometry properties
//! (`cx`, `cy`, `r`, `rx`, `ry`, `x`, `y`, `d`).
//!
//! - <https://www.w3.org/TR/SVG2/painting.html>
//! - <https://www.w3.org/TR/SVG2/geometry.html>
//! - <https://www.w3.org/TR/SVG2/styling.html#PresentationAttributes>
//!
//! Computed values live in [`SvgValues`] (shared with `Arc`, like the other
//! property groups). `currentcolor` in `fill`/`stroke`/`stop-color` stays a
//! keyword ([`SvgPaint::CurrentColor`]) so that content instantiated by
//! `<use>` resolves it against the colour it inherits there.
//!
//! [`SvgValues::specified`] records which inherited properties got a value
//! from the cascade on the element itself (not by inheritance). The SVG
//! renderer re-runs inheritance along `<use>` instance trees with it: an
//! instance inherits from the `<use>`, not from its original ancestors.
//!
//! [`presentation_hints`] maps SVG presentation attributes to declarations
//! for the cascade's presentational-hint level (author origin, specificity
//! 0, before all author rules). The `d` attribute is not mapped (the
//! renderer reads it when the `d` property is `none`), nor is `transform`
//! (its SVG syntax differs from CSS; the renderer parses it and lets a CSS
//! `transform` override it).

use std::sync::Arc;

use rustomium_css_parser::{ComponentValue, Token};
use rustomium_dom::{ElementData, Namespace};

use crate::color::{SpecifiedColor, parse_color};
use crate::computed::{ColorScheme, ComputedValues, LengthPercentage, Rgba};
use crate::input::Input;
use crate::properties::{LonghandId, SpecifiedValue};
use crate::values::{
    Context, SpecifiedLP, parse_angle, parse_length, parse_length_percentage, parse_number,
    parse_percentage,
};

use LonghandId as L;

/// Most entries kept in a `stroke-dasharray`.
const MAX_DASHES: usize = 256;

// ------------------------------------------------------------------ computed

/// A computed `<paint>` (`fill`, `stroke`).
#[derive(Debug, Clone, PartialEq)]
pub enum SvgPaint {
    /// `none`.
    None,
    /// A colour.
    Color(Rgba),
    /// `currentcolor` (resolved by the renderer).
    CurrentColor,
    /// `url(…)` with its fallback.
    Url(Arc<str>, PaintFallback),
    /// `context-fill`.
    ContextFill,
    /// `context-stroke`.
    ContextStroke,
}

/// The fallback of a `url()` paint.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PaintFallback {
    /// No fallback given: an invalid reference paints nothing.
    Unspecified,
    /// `none`.
    None,
    /// A colour.
    Color(Rgba),
    /// `currentcolor`.
    CurrentColor,
}

/// A colour that may be `currentcolor` (`stop-color`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SvgColor {
    /// A colour.
    Color(Rgba),
    /// `currentcolor`.
    CurrentColor,
}

/// `fill-rule` / `clip-rule`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SvgFillRule {
    /// `nonzero`.
    #[default]
    NonZero,
    /// `evenodd`.
    EvenOdd,
}

/// `stroke-linecap`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StrokeLinecap {
    /// `butt`.
    #[default]
    Butt,
    /// `round`.
    Round,
    /// `square`.
    Square,
}

/// `stroke-linejoin` (`miter-clip` and `arcs` are drawn as `miter`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StrokeLinejoin {
    /// `miter`.
    #[default]
    Miter,
    /// `miter-clip`.
    MiterClip,
    /// `round`.
    Round,
    /// `bevel`.
    Bevel,
    /// `arcs`.
    Arcs,
}

/// `text-anchor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextAnchor {
    /// `start`.
    #[default]
    Start,
    /// `middle`.
    Middle,
    /// `end`.
    End,
}

/// `dominant-baseline` (basic).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DominantBaseline {
    /// `auto`.
    #[default]
    Auto,
    /// `alphabetic`.
    Alphabetic,
    /// `middle`.
    Middle,
    /// `central`.
    Central,
    /// `hanging`.
    Hanging,
    /// `mathematical`.
    Mathematical,
    /// `ideographic` / `text-after-edge` / `text-bottom`.
    TextBottom,
    /// `text-before-edge` / `text-top`.
    TextTop,
}

/// `vector-effect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VectorEffect {
    /// `none`.
    #[default]
    None,
    /// `non-scaling-stroke`.
    NonScalingStroke,
}

/// `color-interpolation-filters`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorInterpolation {
    /// `auto` (linearRGB for filters).
    #[default]
    Auto,
    /// `sRGB`.
    SRgb,
    /// `linearRGB`.
    LinearRgb,
}

/// One entry of a computed `filter` list (Filter Effects 1 §5).
#[derive(Debug, Clone, PartialEq)]
pub enum FilterFunction {
    /// `url(…)`: an SVG `<filter>` element.
    Url(Arc<str>),
    /// `blur()`: standard deviation in px.
    Blur(f32),
    /// `brightness()` amount.
    Brightness(f32),
    /// `contrast()` amount.
    Contrast(f32),
    /// `grayscale()` amount (≤ 1).
    Grayscale(f32),
    /// `hue-rotate()` in degrees.
    HueRotate(f32),
    /// `invert()` amount (≤ 1).
    Invert(f32),
    /// `opacity()` amount (≤ 1).
    Opacity(f32),
    /// `saturate()` amount.
    Saturate(f32),
    /// `sepia()` amount (≤ 1).
    Sepia(f32),
    /// `drop-shadow()`.
    DropShadow {
        /// Shadow colour.
        color: SvgColor,
        /// Horizontal offset in px.
        dx: f32,
        /// Vertical offset in px.
        dy: f32,
        /// Blur standard deviation in px.
        blur: f32,
    },
}

/// One layer of `paint-order`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaintLayer {
    /// The fill.
    Fill,
    /// The stroke.
    Stroke,
    /// The markers.
    Markers,
}

/// `paint-order`: the three layers, bottom first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaintOrder(pub [PaintLayer; 3]);

impl PaintOrder {
    /// `normal`: fill, stroke, markers.
    pub const NORMAL: PaintOrder =
        PaintOrder([PaintLayer::Fill, PaintLayer::Stroke, PaintLayer::Markers]);
}

/// Bits of [`SvgValues::specified`]: inherited properties that got their
/// value from a declaration on the element itself.
pub mod bits {
    /// `fill`.
    pub const FILL: u32 = 1 << 0;
    /// `fill-opacity`.
    pub const FILL_OPACITY: u32 = 1 << 1;
    /// `fill-rule`.
    pub const FILL_RULE: u32 = 1 << 2;
    /// `stroke`.
    pub const STROKE: u32 = 1 << 3;
    /// `stroke-opacity`.
    pub const STROKE_OPACITY: u32 = 1 << 4;
    /// `stroke-width`.
    pub const STROKE_WIDTH: u32 = 1 << 5;
    /// `stroke-linecap`.
    pub const STROKE_LINECAP: u32 = 1 << 6;
    /// `stroke-linejoin`.
    pub const STROKE_LINEJOIN: u32 = 1 << 7;
    /// `stroke-miterlimit`.
    pub const STROKE_MITERLIMIT: u32 = 1 << 8;
    /// `stroke-dasharray`.
    pub const STROKE_DASHARRAY: u32 = 1 << 9;
    /// `stroke-dashoffset`.
    pub const STROKE_DASHOFFSET: u32 = 1 << 10;
    /// `clip-rule`.
    pub const CLIP_RULE: u32 = 1 << 11;
    /// `marker-start`.
    pub const MARKER_START: u32 = 1 << 12;
    /// `marker-mid`.
    pub const MARKER_MID: u32 = 1 << 13;
    /// `marker-end`.
    pub const MARKER_END: u32 = 1 << 14;
    /// `paint-order`.
    pub const PAINT_ORDER: u32 = 1 << 15;
    /// `text-anchor`.
    pub const TEXT_ANCHOR: u32 = 1 << 16;
    /// `dominant-baseline`.
    pub const DOMINANT_BASELINE: u32 = 1 << 17;
    /// `color`.
    pub const COLOR: u32 = 1 << 18;
    /// `visibility`.
    pub const VISIBILITY: u32 = 1 << 19;
    /// `color-interpolation-filters`.
    pub const COLOR_INTERPOLATION_FILTERS: u32 = 1 << 20;
    /// `color-interpolation`.
    pub const COLOR_INTERPOLATION: u32 = 1 << 21;
}

/// Computed SVG properties of an element.
#[derive(Debug, Clone, PartialEq)]
pub struct SvgValues {
    /// `fill` *(inherited)*.
    pub fill: SvgPaint,
    /// `fill-opacity`, clamped to 0–1 *(inherited)*.
    pub fill_opacity: f32,
    /// `fill-rule` *(inherited)*.
    pub fill_rule: SvgFillRule,
    /// `stroke` *(inherited)*.
    pub stroke: SvgPaint,
    /// `stroke-opacity`, clamped to 0–1 *(inherited)*.
    pub stroke_opacity: f32,
    /// `stroke-width` (percentages of the normalized viewport diagonal) *(inherited)*.
    pub stroke_width: LengthPercentage,
    /// `stroke-linecap` *(inherited)*.
    pub stroke_linecap: StrokeLinecap,
    /// `stroke-linejoin` *(inherited)*.
    pub stroke_linejoin: StrokeLinejoin,
    /// `stroke-miterlimit` (≥ 1) *(inherited)*.
    pub stroke_miterlimit: f32,
    /// `stroke-dasharray` (`None` = `none`) *(inherited)*.
    pub stroke_dasharray: Option<Arc<[LengthPercentage]>>,
    /// `stroke-dashoffset` *(inherited)*.
    pub stroke_dashoffset: LengthPercentage,
    /// `clip-rule` *(inherited)*.
    pub clip_rule: SvgFillRule,
    /// `marker-start` URL (`None` = `none`) *(inherited)*.
    pub marker_start: Option<Arc<str>>,
    /// `marker-mid` URL *(inherited)*.
    pub marker_mid: Option<Arc<str>>,
    /// `marker-end` URL *(inherited)*.
    pub marker_end: Option<Arc<str>>,
    /// `paint-order` *(inherited)*.
    pub paint_order: PaintOrder,
    /// `text-anchor` *(inherited)*.
    pub text_anchor: TextAnchor,
    /// `dominant-baseline` *(inherited)*.
    pub dominant_baseline: DominantBaseline,
    /// `color-interpolation-filters` *(inherited)*.
    pub color_interpolation_filters: ColorInterpolation,
    /// `color-interpolation` *(inherited; parsed, not used for rendering)*.
    pub color_interpolation: ColorInterpolation,
    /// `vector-effect`.
    pub vector_effect: VectorEffect,
    /// `stop-color`.
    pub stop_color: SvgColor,
    /// `stop-opacity`, clamped to 0–1.
    pub stop_opacity: f32,
    /// `clip-path` as a URL reference (`None`: `none` or a shape).
    pub clip_path: Option<Arc<str>>,
    /// `clip-path` as a basic shape and/or reference box (`None`: `none`
    /// or a URL; see [`crate::shape`]).
    pub clip_shape: Option<Arc<crate::shape::ClipShape>>,
    /// `cx`.
    pub cx: LengthPercentage,
    /// `cy`.
    pub cy: LengthPercentage,
    /// `r`.
    pub r: LengthPercentage,
    /// `rx` (`None` = `auto`).
    pub rx: Option<LengthPercentage>,
    /// `ry` (`None` = `auto`).
    pub ry: Option<LengthPercentage>,
    /// `x`.
    pub x: LengthPercentage,
    /// `y`.
    pub y: LengthPercentage,
    /// `d`: path data (`None` = `none`).
    pub d: Option<Arc<str>>,
    /// `filter` (`None` = `none`).
    pub filter: Option<Arc<[FilterFunction]>>,
    /// `flood-color`.
    pub flood_color: SvgColor,
    /// `flood-opacity`, clamped to 0–1.
    pub flood_opacity: f32,
    /// `lighting-color`.
    pub lighting_color: SvgColor,
    /// Colours computed from `currentcolor` inside a colour function
    /// (`color-mix(currentcolor …)`): [`TAINT_FLOOD`], [`TAINT_LIGHTING`].
    /// They taint filter primitives like plain `currentcolor`.
    pub tainted_colors: u8,
    /// Inherited properties (and `color`, `visibility`) set on the element
    /// itself, as [`bits`].
    pub specified: u32,
}

impl SvgValues {
    /// Initial values.
    pub fn initial() -> SvgValues {
        SvgValues {
            fill: SvgPaint::Color(Rgba::BLACK),
            fill_opacity: 1.0,
            fill_rule: SvgFillRule::NonZero,
            stroke: SvgPaint::None,
            stroke_opacity: 1.0,
            stroke_width: LengthPercentage::px(1.0),
            stroke_linecap: StrokeLinecap::Butt,
            stroke_linejoin: StrokeLinejoin::Miter,
            stroke_miterlimit: 4.0,
            stroke_dasharray: None,
            stroke_dashoffset: LengthPercentage::ZERO,
            clip_rule: SvgFillRule::NonZero,
            marker_start: None,
            marker_mid: None,
            marker_end: None,
            paint_order: PaintOrder::NORMAL,
            text_anchor: TextAnchor::Start,
            dominant_baseline: DominantBaseline::Auto,
            color_interpolation_filters: ColorInterpolation::LinearRgb,
            color_interpolation: ColorInterpolation::SRgb,
            vector_effect: VectorEffect::None,
            stop_color: SvgColor::Color(Rgba::BLACK),
            stop_opacity: 1.0,
            clip_path: None,
            clip_shape: None,
            cx: LengthPercentage::ZERO,
            cy: LengthPercentage::ZERO,
            r: LengthPercentage::ZERO,
            rx: None,
            ry: None,
            x: LengthPercentage::ZERO,
            y: LengthPercentage::ZERO,
            d: None,
            filter: None,
            flood_color: SvgColor::Color(Rgba::BLACK),
            flood_opacity: 1.0,
            lighting_color: SvgColor::Color(Rgba::WHITE),
            tainted_colors: 0,
            specified: 0,
        }
    }

    /// Whether the non-inherited properties have their initial values.
    fn reset_part_is_initial(&self) -> bool {
        self.vector_effect == VectorEffect::None
            && self.stop_color == SvgColor::Color(Rgba::BLACK)
            && self.stop_opacity == 1.0
            && self.clip_path.is_none()
            && self.clip_shape.is_none()
            && self.cx == LengthPercentage::ZERO
            && self.cy == LengthPercentage::ZERO
            && self.r == LengthPercentage::ZERO
            && self.rx.is_none()
            && self.ry.is_none()
            && self.x == LengthPercentage::ZERO
            && self.y == LengthPercentage::ZERO
            && self.d.is_none()
            && self.filter.is_none()
            && self.flood_color == SvgColor::Color(Rgba::BLACK)
            && self.flood_opacity == 1.0
            && self.lighting_color == SvgColor::Color(Rgba::WHITE)
            && self.tainted_colors == 0
            && self.specified == 0
    }

    /// The values a child starts from: inherited properties copied, the
    /// others initial. Shares `parent` when that changes nothing.
    pub fn inherit(parent: &Arc<SvgValues>) -> Arc<SvgValues> {
        if parent.reset_part_is_initial() {
            return Arc::clone(parent);
        }
        let init = SvgValues::initial();
        Arc::new(SvgValues {
            fill: parent.fill.clone(),
            fill_opacity: parent.fill_opacity,
            fill_rule: parent.fill_rule,
            stroke: parent.stroke.clone(),
            stroke_opacity: parent.stroke_opacity,
            stroke_width: parent.stroke_width,
            stroke_linecap: parent.stroke_linecap,
            stroke_linejoin: parent.stroke_linejoin,
            stroke_miterlimit: parent.stroke_miterlimit,
            stroke_dasharray: parent.stroke_dasharray.clone(),
            stroke_dashoffset: parent.stroke_dashoffset,
            clip_rule: parent.clip_rule,
            marker_start: parent.marker_start.clone(),
            marker_mid: parent.marker_mid.clone(),
            marker_end: parent.marker_end.clone(),
            paint_order: parent.paint_order,
            text_anchor: parent.text_anchor,
            dominant_baseline: parent.dominant_baseline,
            color_interpolation_filters: parent.color_interpolation_filters,
            color_interpolation: parent.color_interpolation,
            ..init
        })
    }

    /// Copies the inherited property `bit` (one of [`bits`], other than
    /// `COLOR`/`VISIBILITY`) from `src`.
    pub fn copy_inherited(&mut self, bit: u32, src: &SvgValues) {
        match bit {
            bits::FILL => self.fill = src.fill.clone(),
            bits::FILL_OPACITY => self.fill_opacity = src.fill_opacity,
            bits::FILL_RULE => self.fill_rule = src.fill_rule,
            bits::STROKE => self.stroke = src.stroke.clone(),
            bits::STROKE_OPACITY => self.stroke_opacity = src.stroke_opacity,
            bits::STROKE_WIDTH => self.stroke_width = src.stroke_width,
            bits::STROKE_LINECAP => self.stroke_linecap = src.stroke_linecap,
            bits::STROKE_LINEJOIN => self.stroke_linejoin = src.stroke_linejoin,
            bits::STROKE_MITERLIMIT => self.stroke_miterlimit = src.stroke_miterlimit,
            bits::STROKE_DASHARRAY => self.stroke_dasharray = src.stroke_dasharray.clone(),
            bits::STROKE_DASHOFFSET => self.stroke_dashoffset = src.stroke_dashoffset,
            bits::CLIP_RULE => self.clip_rule = src.clip_rule,
            bits::MARKER_START => self.marker_start = src.marker_start.clone(),
            bits::MARKER_MID => self.marker_mid = src.marker_mid.clone(),
            bits::MARKER_END => self.marker_end = src.marker_end.clone(),
            bits::PAINT_ORDER => self.paint_order = src.paint_order,
            bits::TEXT_ANCHOR => self.text_anchor = src.text_anchor,
            bits::DOMINANT_BASELINE => self.dominant_baseline = src.dominant_baseline,
            bits::COLOR_INTERPOLATION_FILTERS => {
                self.color_interpolation_filters = src.color_interpolation_filters;
            }
            bits::COLOR_INTERPOLATION => self.color_interpolation = src.color_interpolation,
            _ => {}
        }
    }
}

/// The shared initial [`SvgValues`].
pub(crate) fn initial_svg() -> Arc<SvgValues> {
    static INITIAL: std::sync::LazyLock<Arc<SvgValues>> =
        std::sync::LazyLock::new(|| Arc::new(SvgValues::initial()));
    Arc::clone(&INITIAL)
}

/// The [`bits`] flag of an inherited longhand (0 for others).
pub(crate) fn specified_bit(id: LonghandId) -> u32 {
    match id {
        L::Fill => bits::FILL,
        L::FillOpacity => bits::FILL_OPACITY,
        L::FillRule => bits::FILL_RULE,
        L::Stroke => bits::STROKE,
        L::StrokeOpacity => bits::STROKE_OPACITY,
        L::StrokeWidth => bits::STROKE_WIDTH,
        L::StrokeLinecap => bits::STROKE_LINECAP,
        L::StrokeLinejoin => bits::STROKE_LINEJOIN,
        L::StrokeMiterlimit => bits::STROKE_MITERLIMIT,
        L::StrokeDasharray => bits::STROKE_DASHARRAY,
        L::StrokeDashoffset => bits::STROKE_DASHOFFSET,
        L::ClipRule => bits::CLIP_RULE,
        L::MarkerStart => bits::MARKER_START,
        L::MarkerMid => bits::MARKER_MID,
        L::MarkerEnd => bits::MARKER_END,
        L::PaintOrder => bits::PAINT_ORDER,
        L::TextAnchor => bits::TEXT_ANCHOR,
        L::DominantBaseline => bits::DOMINANT_BASELINE,
        L::ColorInterpolationFilters => bits::COLOR_INTERPOLATION_FILTERS,
        L::ColorInterpolation => bits::COLOR_INTERPOLATION,
        L::Color => bits::COLOR,
        L::Visibility => bits::VISIBILITY,
        _ => 0,
    }
}

// ------------------------------------------------------------------ specified

/// A specified `<paint>`.
#[derive(Debug, Clone, PartialEq)]
pub enum SpecifiedPaint {
    /// `none`.
    None,
    /// A colour (possibly `currentcolor`).
    Color(SpecifiedColor),
    /// `url(…)` with an optional fallback (`None` inside = `none`).
    Url(Arc<str>, Option<Option<SpecifiedColor>>),
    /// `context-fill`.
    ContextFill,
    /// `context-stroke`.
    ContextStroke,
}

/// A specified value of a longhand of this module.
#[derive(Debug, Clone, PartialEq)]
pub enum SvgValue {
    /// `fill`, `stroke`.
    Paint(SpecifiedPaint),
    /// Opacities (already a 0–1 number, unclamped) and `stroke-miterlimit`.
    Number(f32),
    /// `fill-rule`, `clip-rule`.
    FillRule(SvgFillRule),
    /// Lengths: `stroke-width`, `stroke-dashoffset`, `cx`, `cy`, `r`, `x`, `y`.
    Length(SpecifiedLP),
    /// `rx`, `ry` (`None` = `auto`).
    LengthAuto(Option<SpecifiedLP>),
    /// `stroke-dasharray` (`None` = `none`).
    Dasharray(Option<Vec<SpecifiedLP>>),
    /// `stroke-linecap`.
    Linecap(StrokeLinecap),
    /// `stroke-linejoin`.
    Linejoin(StrokeLinejoin),
    /// Marker properties and `clip-path`: a URL (`None` = `none`).
    Url(Option<Arc<str>>),
    /// `clip-path`: a basic shape and/or reference box.
    ClipShape(Box<crate::shape::SpecifiedClipShape>),
    /// `paint-order`.
    PaintOrder(PaintOrder),
    /// `text-anchor`.
    TextAnchor(TextAnchor),
    /// `dominant-baseline`.
    DominantBaseline(DominantBaseline),
    /// `vector-effect`.
    VectorEffect(VectorEffect),
    /// `stop-color`.
    Color(SpecifiedColor),
    /// `d` (`None` = `none`).
    Path(Option<Arc<str>>),
    /// `color-interpolation-filters`.
    ColorInterpolation(ColorInterpolation),
    /// `filter` (`None` = `none`).
    Filter(Option<Vec<SpecifiedFilter>>),
    /// `shape-rendering` (parsed, ignored).
    Ignored,
}

/// A specified entry of a `filter` list.
#[derive(Debug, Clone, PartialEq)]
pub enum SpecifiedFilter {
    /// `url(…)`.
    Url(Arc<str>),
    /// `blur()`.
    Blur(SpecifiedLP),
    /// A function taking an amount: its name and the amount.
    Amount(&'static str, f32),
    /// `hue-rotate()` in degrees.
    HueRotate(f32),
    /// `drop-shadow()`.
    DropShadow {
        /// Colour (`None`: `currentcolor`).
        color: Option<SpecifiedColor>,
        /// Horizontal offset.
        dx: SpecifiedLP,
        /// Vertical offset.
        dy: SpecifiedLP,
        /// Blur.
        blur: Option<SpecifiedLP>,
    },
}

/// Longhands parsed by this module.
pub(crate) fn is_svg_longhand(id: LonghandId) -> bool {
    matches!(
        id,
        L::Fill
            | L::FillOpacity
            | L::FillRule
            | L::Stroke
            | L::StrokeOpacity
            | L::StrokeWidth
            | L::StrokeLinecap
            | L::StrokeLinejoin
            | L::StrokeMiterlimit
            | L::StrokeDasharray
            | L::StrokeDashoffset
            | L::ClipRule
            | L::MarkerStart
            | L::MarkerMid
            | L::MarkerEnd
            | L::PaintOrder
            | L::TextAnchor
            | L::DominantBaseline
            | L::ShapeRendering
            | L::VectorEffect
            | L::StopColor
            | L::StopOpacity
            | L::ClipPath
            | L::Filter
            | L::FloodColor
            | L::FloodOpacity
            | L::LightingColor
            | L::ColorInterpolationFilters
            | L::ColorInterpolation
            | L::Cx
            | L::Cy
            | L::R
            | L::Rx
            | L::Ry
            | L::X
            | L::Y
            | L::D
    )
}

/// Wraps a value of this module.
pub(crate) fn value(v: SvgValue) -> SpecifiedValue {
    SpecifiedValue::Svg(Box::new(v))
}

fn keyword<T: Copy>(input: &mut Input<'_>, table: &[(&str, T)]) -> Option<T> {
    input.try_parse(|i| {
        let id = i.ident()?;
        table
            .iter()
            .find(|(n, _)| id.eq_ignore_ascii_case(n))
            .map(|(_, v)| *v)
    })
}

/// `url(…)` in either form.
fn parse_url(input: &mut Input<'_>) -> Option<Arc<str>> {
    input.try_parse(|i| match i.next()? {
        ComponentValue::Token(Token::Url(u), _) => Some(Arc::from(&**u)),
        ComponentValue::Function(f) if f.name.eq_ignore_ascii_case("url") => {
            let mut a = Input::new(&f.arguments);
            let s = a.string()?;
            a.is_exhausted().then(|| Arc::from(s))
        }
        _ => None,
    })
}

/// `<number> | <percentage>` as a 0–1 number (opacities).
fn parse_alpha(input: &mut Input<'_>) -> Option<f32> {
    if let Some(p) = parse_percentage(input) {
        return Some(p / 100.0);
    }
    parse_number(input)
}

/// `<length-percentage> | <number>` (a number is in user units, i.e. px).
fn parse_lp_or_number(input: &mut Input<'_>) -> Option<SpecifiedLP> {
    if let Some(v) = input.try_parse(parse_length_percentage) {
        return Some(v);
    }
    parse_number(input).map(SpecifiedLP::px)
}

fn parse_paint(input: &mut Input<'_>) -> Option<SpecifiedPaint> {
    if let Some(u) = parse_url(input) {
        if input.is_exhausted() {
            return Some(SpecifiedPaint::Url(u, None));
        }
        if input.expect_ident("none") {
            return Some(SpecifiedPaint::Url(u, Some(None)));
        }
        let c = parse_color(input)?;
        return Some(SpecifiedPaint::Url(u, Some(Some(c))));
    }
    if input.expect_ident("none") {
        return Some(SpecifiedPaint::None);
    }
    if input.expect_ident("context-fill") {
        return Some(SpecifiedPaint::ContextFill);
    }
    if input.expect_ident("context-stroke") {
        return Some(SpecifiedPaint::ContextStroke);
    }
    parse_color(input).map(SpecifiedPaint::Color)
}

fn parse_dasharray(input: &mut Input<'_>) -> Option<Option<Vec<SpecifiedLP>>> {
    if input.expect_ident("none") {
        return Some(None);
    }
    let mut out = Vec::new();
    loop {
        let v = parse_lp_or_number(input)?;
        if v.is_negative() {
            return None;
        }
        if out.len() < MAX_DASHES {
            out.push(v);
        }
        if input.is_exhausted() {
            break;
        }
        input.comma();
    }
    Some(Some(out))
}

fn parse_paint_order(input: &mut Input<'_>) -> Option<PaintOrder> {
    if input.expect_ident("normal") {
        return Some(PaintOrder::NORMAL);
    }
    let mut given: Vec<PaintLayer> = Vec::new();
    while let Some(l) = keyword(
        input,
        &[
            ("fill", PaintLayer::Fill),
            ("stroke", PaintLayer::Stroke),
            ("markers", PaintLayer::Markers),
        ],
    ) {
        if given.contains(&l) {
            return None;
        }
        given.push(l);
    }
    if given.is_empty() {
        return None;
    }
    // Omitted layers follow in their default order.
    for l in PaintOrder::NORMAL.0 {
        if !given.contains(&l) {
            given.push(l);
        }
    }
    Some(PaintOrder([given[0], given[1], given[2]]))
}

/// `path(<string>)` or `none`.
fn parse_d(input: &mut Input<'_>) -> Option<Option<Arc<str>>> {
    if input.expect_ident("none") {
        return Some(None);
    }
    input.try_parse(|i| match i.next()? {
        ComponentValue::Function(f) if f.name.eq_ignore_ascii_case("path") => {
            let mut a = Input::new(&f.arguments);
            let s = a.string()?;
            a.is_exhausted().then(|| Some(Arc::from(s)))
        }
        _ => None,
    })
}

/// `none | [ <url> | <filter-function> ]+` (Filter Effects 1 §5).
pub(crate) fn parse_filter_list(input: &mut Input<'_>) -> Option<Option<Vec<SpecifiedFilter>>> {
    if input.expect_ident("none") {
        return Some(None);
    }
    let mut out = Vec::new();
    while !input.is_exhausted() {
        if let Some(u) = parse_url(input) {
            out.push(SpecifiedFilter::Url(u));
            continue;
        }
        let f = input.function()?;
        let name = f.name.to_ascii_lowercase();
        let mut a = Input::new(&f.arguments);
        let v = match name.as_str() {
            "blur" => {
                if a.is_exhausted() {
                    SpecifiedFilter::Blur(SpecifiedLP::ZERO)
                } else {
                    let l = parse_length(&mut a)?;
                    if l.is_negative() {
                        return None;
                    }
                    SpecifiedFilter::Blur(l)
                }
            }
            "hue-rotate" => {
                if a.is_exhausted() {
                    SpecifiedFilter::HueRotate(0.0)
                } else {
                    SpecifiedFilter::HueRotate(parse_angle(&mut a, true)?)
                }
            }
            "brightness" | "contrast" | "grayscale" | "invert" | "opacity" | "saturate"
            | "sepia" => {
                let n: &'static str = match name.as_str() {
                    "brightness" => "brightness",
                    "contrast" => "contrast",
                    "grayscale" => "grayscale",
                    "invert" => "invert",
                    "opacity" => "opacity",
                    "saturate" => "saturate",
                    _ => "sepia",
                };
                let amount = if a.is_exhausted() {
                    1.0
                } else {
                    let v = parse_alpha(&mut a)?;
                    if v < 0.0 {
                        return None;
                    }
                    v
                };
                SpecifiedFilter::Amount(n, amount)
            }
            "drop-shadow" => {
                let mut color = a.try_parse(parse_color);
                let dx = parse_length(&mut a)?;
                let dy = parse_length(&mut a)?;
                let blur = a.try_parse(parse_length);
                if blur.as_ref().is_some_and(SpecifiedLP::is_negative) {
                    return None;
                }
                if color.is_none() {
                    color = a.try_parse(parse_color);
                }
                SpecifiedFilter::DropShadow {
                    color,
                    dx,
                    dy,
                    blur,
                }
            }
            _ => return None,
        };
        if !a.is_exhausted() {
            return None;
        }
        out.push(v);
    }
    (!out.is_empty()).then_some(Some(out))
}

/// Parses a longhand of this module (the whole input must be consumed by
/// the caller's check).
pub(crate) fn parse_longhand(id: LonghandId, input: &mut Input<'_>) -> Option<SvgValue> {
    use SvgValue as V;
    Some(match id {
        L::Fill | L::Stroke => V::Paint(parse_paint(input)?),
        L::FillOpacity | L::StrokeOpacity | L::StopOpacity | L::FloodOpacity => {
            V::Number(parse_alpha(input)?)
        }
        L::FloodColor | L::LightingColor => V::Color(parse_color(input)?),
        L::ColorInterpolationFilters | L::ColorInterpolation => V::ColorInterpolation(keyword(
            input,
            &[
                ("auto", ColorInterpolation::Auto),
                ("srgb", ColorInterpolation::SRgb),
                ("linearrgb", ColorInterpolation::LinearRgb),
            ],
        )?),
        L::Filter => V::Filter(parse_filter_list(input)?),
        L::StrokeMiterlimit => {
            let n = parse_number(input)?;
            if n < 1.0 {
                return None;
            }
            V::Number(n)
        }
        L::FillRule | L::ClipRule => V::FillRule(keyword(
            input,
            &[
                ("nonzero", SvgFillRule::NonZero),
                ("evenodd", SvgFillRule::EvenOdd),
            ],
        )?),
        L::StrokeWidth | L::R => {
            let v = parse_lp_or_number(input)?;
            if v.is_negative() {
                return None;
            }
            V::Length(v)
        }
        L::StrokeDashoffset => V::Length(parse_lp_or_number(input)?),
        L::Cx | L::Cy | L::X | L::Y => V::Length(input.try_parse(parse_length_percentage)?),
        L::Rx | L::Ry => {
            if input.expect_ident("auto") {
                V::LengthAuto(None)
            } else {
                let v = input.try_parse(parse_length_percentage)?;
                if v.is_negative() {
                    return None;
                }
                V::LengthAuto(Some(v))
            }
        }
        L::StrokeDasharray => V::Dasharray(parse_dasharray(input)?),
        L::StrokeLinecap => V::Linecap(keyword(
            input,
            &[
                ("butt", StrokeLinecap::Butt),
                ("round", StrokeLinecap::Round),
                ("square", StrokeLinecap::Square),
            ],
        )?),
        L::StrokeLinejoin => V::Linejoin(keyword(
            input,
            &[
                ("miter", StrokeLinejoin::Miter),
                ("miter-clip", StrokeLinejoin::MiterClip),
                ("round", StrokeLinejoin::Round),
                ("bevel", StrokeLinejoin::Bevel),
                ("arcs", StrokeLinejoin::Arcs),
            ],
        )?),
        L::ClipPath => {
            if input.expect_ident("none") {
                V::Url(None)
            } else if let Some(u) = parse_url(input) {
                V::Url(Some(u))
            } else {
                V::ClipShape(Box::new(crate::shape::parse_clip_shape(input)?))
            }
        }
        L::MarkerStart | L::MarkerMid | L::MarkerEnd => {
            if input.expect_ident("none") {
                V::Url(None)
            } else {
                V::Url(Some(parse_url(input)?))
            }
        }
        L::PaintOrder => V::PaintOrder(parse_paint_order(input)?),
        L::TextAnchor => V::TextAnchor(keyword(
            input,
            &[
                ("start", TextAnchor::Start),
                ("middle", TextAnchor::Middle),
                ("end", TextAnchor::End),
            ],
        )?),
        L::DominantBaseline => V::DominantBaseline(keyword(
            input,
            &[
                ("auto", DominantBaseline::Auto),
                ("alphabetic", DominantBaseline::Alphabetic),
                ("middle", DominantBaseline::Middle),
                ("central", DominantBaseline::Central),
                ("hanging", DominantBaseline::Hanging),
                ("mathematical", DominantBaseline::Mathematical),
                ("ideographic", DominantBaseline::TextBottom),
                ("text-after-edge", DominantBaseline::TextBottom),
                ("text-bottom", DominantBaseline::TextBottom),
                ("text-before-edge", DominantBaseline::TextTop),
                ("text-top", DominantBaseline::TextTop),
            ],
        )?),
        L::ShapeRendering => {
            keyword(
                input,
                &[
                    ("auto", ()),
                    ("optimizespeed", ()),
                    ("crispedges", ()),
                    ("geometricprecision", ()),
                ],
            )?;
            V::Ignored
        }
        L::VectorEffect => V::VectorEffect(keyword(
            input,
            &[
                ("none", VectorEffect::None),
                ("non-scaling-stroke", VectorEffect::NonScalingStroke),
            ],
        )?),
        L::StopColor => V::Color(parse_color(input)?),
        L::D => V::Path(parse_d(input)?),
        _ => return None,
    })
}

/// Parses the `marker` shorthand: one value for all three marker longhands.
pub(crate) fn parse_marker_shorthand(input: &mut Input<'_>) -> Option<SpecifiedValue> {
    let v = parse_longhand(L::MarkerStart, input)?;
    input.is_exhausted().then(|| value(v))
}

// ------------------------------------------------------------------ computation

fn color_value(c: &SpecifiedColor, current: Rgba, scheme: ColorScheme) -> SvgColor {
    match c {
        SpecifiedColor::CurrentColor => SvgColor::CurrentColor,
        c => SvgColor::Color(c.to_rgba(current, scheme)),
    }
}

fn paint_value(p: &SpecifiedPaint, current: Rgba, scheme: ColorScheme) -> SvgPaint {
    match p {
        SpecifiedPaint::None => SvgPaint::None,
        SpecifiedPaint::Color(c) => match color_value(c, current, scheme) {
            SvgColor::Color(c) => SvgPaint::Color(c),
            SvgColor::CurrentColor => SvgPaint::CurrentColor,
        },
        SpecifiedPaint::Url(u, fallback) => {
            let fb = match fallback {
                None => PaintFallback::Unspecified,
                Some(None) => PaintFallback::None,
                Some(Some(c)) => match color_value(c, current, scheme) {
                    SvgColor::Color(c) => PaintFallback::Color(c),
                    SvgColor::CurrentColor => PaintFallback::CurrentColor,
                },
            };
            SvgPaint::Url(u.clone(), fb)
        }
        SpecifiedPaint::ContextFill => SvgPaint::ContextFill,
        SpecifiedPaint::ContextStroke => SvgPaint::ContextStroke,
    }
}

pub(crate) fn filter_value(
    f: &SpecifiedFilter,
    ctx: &Context,
    current: Rgba,
    scheme: ColorScheme,
) -> FilterFunction {
    let len = |l: &SpecifiedLP| finite(l.compute(ctx).px, 0.0);
    match f {
        SpecifiedFilter::Url(u) => FilterFunction::Url(u.clone()),
        SpecifiedFilter::Blur(l) => FilterFunction::Blur(len(l).max(0.0)),
        SpecifiedFilter::HueRotate(d) => FilterFunction::HueRotate(finite(*d, 0.0)),
        SpecifiedFilter::Amount(name, v) => {
            let v = finite(*v, 1.0).max(0.0);
            match *name {
                "brightness" => FilterFunction::Brightness(v),
                "contrast" => FilterFunction::Contrast(v),
                "grayscale" => FilterFunction::Grayscale(v.min(1.0)),
                "invert" => FilterFunction::Invert(v.min(1.0)),
                "opacity" => FilterFunction::Opacity(v.min(1.0)),
                "saturate" => FilterFunction::Saturate(v),
                _ => FilterFunction::Sepia(v.min(1.0)),
            }
        }
        SpecifiedFilter::DropShadow {
            color,
            dx,
            dy,
            blur,
        } => FilterFunction::DropShadow {
            color: color
                .as_ref()
                .map_or(SvgColor::CurrentColor, |c| color_value(c, current, scheme)),
            dx: len(dx),
            dy: len(dy),
            blur: blur.as_ref().map_or(0.0, |b| len(b).max(0.0)),
        },
    }
}

/// [`SvgValues::tainted_colors`]: `flood-color`.
pub const TAINT_FLOOD: u8 = 1;
/// [`SvgValues::tainted_colors`]: `lighting-color`.
pub const TAINT_LIGHTING: u8 = 2;

/// `bits` with `bit` set when `c` is computed from `currentcolor` inside a
/// colour function.
fn taint(bits: u8, bit: u8, c: &SpecifiedColor) -> u8 {
    if !matches!(c, SpecifiedColor::CurrentColor) && c.uses_current_color() {
        bits | bit
    } else {
        bits & !bit
    }
}

fn finite(v: f32, default: f32) -> f32 {
    if v.is_finite() { v } else { default }
}

/// Applies a specified value of longhand `id`.
pub(crate) fn apply(
    id: LonghandId,
    v: &SvgValue,
    ctx: &Context,
    scheme: ColorScheme,
    cv: &mut ComputedValues,
) {
    use SvgValue as V;
    let current = cv.color;
    let s = Arc::make_mut(&mut cv.svg);
    match (id, v) {
        (L::Fill, V::Paint(p)) => s.fill = paint_value(p, current, scheme),
        (L::Stroke, V::Paint(p)) => s.stroke = paint_value(p, current, scheme),
        (L::FillOpacity, V::Number(n)) => s.fill_opacity = finite(*n, 1.0).clamp(0.0, 1.0),
        (L::StrokeOpacity, V::Number(n)) => s.stroke_opacity = finite(*n, 1.0).clamp(0.0, 1.0),
        (L::StopOpacity, V::Number(n)) => s.stop_opacity = finite(*n, 1.0).clamp(0.0, 1.0),
        (L::FloodOpacity, V::Number(n)) => s.flood_opacity = finite(*n, 1.0).clamp(0.0, 1.0),
        (L::FloodColor, V::Color(c)) => {
            s.flood_color = color_value(c, current, scheme);
            s.tainted_colors = taint(s.tainted_colors, TAINT_FLOOD, c);
        }
        (L::LightingColor, V::Color(c)) => {
            s.lighting_color = color_value(c, current, scheme);
            s.tainted_colors = taint(s.tainted_colors, TAINT_LIGHTING, c);
        }
        (L::ColorInterpolationFilters, V::ColorInterpolation(c)) => {
            s.color_interpolation_filters = *c;
        }
        (L::ColorInterpolation, V::ColorInterpolation(c)) => s.color_interpolation = *c,
        (L::Filter, V::Filter(f)) => {
            s.filter = f.as_ref().map(|list| {
                list.iter()
                    .map(|f| filter_value(f, ctx, current, scheme))
                    .collect()
            });
        }
        (L::StrokeMiterlimit, V::Number(n)) => s.stroke_miterlimit = finite(*n, 4.0).max(1.0),
        (L::FillRule, V::FillRule(r)) => s.fill_rule = *r,
        (L::ClipRule, V::FillRule(r)) => s.clip_rule = *r,
        (L::StrokeWidth, V::Length(l)) => s.stroke_width = l.compute(ctx),
        (L::StrokeDashoffset, V::Length(l)) => s.stroke_dashoffset = l.compute(ctx),
        (L::Cx, V::Length(l)) => s.cx = l.compute(ctx),
        (L::Cy, V::Length(l)) => s.cy = l.compute(ctx),
        (L::R, V::Length(l)) => s.r = l.compute(ctx),
        (L::X, V::Length(l)) => s.x = l.compute(ctx),
        (L::Y, V::Length(l)) => s.y = l.compute(ctx),
        (L::Rx, V::LengthAuto(l)) => s.rx = l.as_ref().map(|l| l.compute(ctx)),
        (L::Ry, V::LengthAuto(l)) => s.ry = l.as_ref().map(|l| l.compute(ctx)),
        (L::StrokeDasharray, V::Dasharray(d)) => {
            s.stroke_dasharray = d
                .as_ref()
                .map(|list| list.iter().map(|l| l.compute(ctx)).collect());
        }
        (L::StrokeLinecap, V::Linecap(c)) => s.stroke_linecap = *c,
        (L::StrokeLinejoin, V::Linejoin(j)) => s.stroke_linejoin = *j,
        (L::MarkerStart, V::Url(u)) => s.marker_start = u.clone(),
        (L::MarkerMid, V::Url(u)) => s.marker_mid = u.clone(),
        (L::MarkerEnd, V::Url(u)) => s.marker_end = u.clone(),
        (L::ClipPath, V::Url(u)) => {
            s.clip_path = u.clone();
            s.clip_shape = None;
        }
        (L::ClipPath, V::ClipShape(c)) => {
            s.clip_path = None;
            s.clip_shape = Some(Arc::new(c.compute(ctx)));
        }
        (L::PaintOrder, V::PaintOrder(o)) => s.paint_order = *o,
        (L::TextAnchor, V::TextAnchor(a)) => s.text_anchor = *a,
        (L::DominantBaseline, V::DominantBaseline(b)) => s.dominant_baseline = *b,
        (L::VectorEffect, V::VectorEffect(e)) => s.vector_effect = *e,
        (L::StopColor, V::Color(c)) => s.stop_color = color_value(c, current, scheme),
        (L::D, V::Path(p)) => s.d = p.clone(),
        _ => {}
    }
}

/// Copies longhand `id` from `src` to `dst` (`inherit` / `initial`).
/// Returns whether `id` belongs to this module.
pub(crate) fn copy_field(id: LonghandId, src: &ComputedValues, dst: &mut ComputedValues) -> bool {
    if !is_svg_longhand(id) {
        return false;
    }
    if Arc::ptr_eq(&src.svg, &dst.svg) {
        return true;
    }
    let s = &src.svg;
    let bit = specified_bit(id);
    if bit != 0 {
        if !inherited_equal(bit, s, &dst.svg) {
            Arc::make_mut(&mut dst.svg).copy_inherited(bit, s);
        }
        return true;
    }
    let d = Arc::make_mut(&mut dst.svg);
    match id {
        L::VectorEffect => d.vector_effect = s.vector_effect,
        L::StopColor => d.stop_color = s.stop_color,
        L::StopOpacity => d.stop_opacity = s.stop_opacity,
        L::ClipPath => {
            d.clip_path = s.clip_path.clone();
            d.clip_shape = s.clip_shape.clone();
        }
        L::Filter => d.filter = s.filter.clone(),
        L::FloodColor => {
            d.flood_color = s.flood_color;
            d.tainted_colors = (d.tainted_colors & !TAINT_FLOOD) | (s.tainted_colors & TAINT_FLOOD);
        }
        L::FloodOpacity => d.flood_opacity = s.flood_opacity,
        L::LightingColor => {
            d.lighting_color = s.lighting_color;
            d.tainted_colors =
                (d.tainted_colors & !TAINT_LIGHTING) | (s.tainted_colors & TAINT_LIGHTING);
        }
        L::Cx => d.cx = s.cx,
        L::Cy => d.cy = s.cy,
        L::R => d.r = s.r,
        L::Rx => d.rx = s.rx,
        L::Ry => d.ry = s.ry,
        L::X => d.x = s.x,
        L::Y => d.y = s.y,
        L::D => d.d = s.d.clone(),
        _ => {}
    }
    true
}

fn inherited_equal(bit: u32, a: &SvgValues, b: &SvgValues) -> bool {
    let mut t = b.clone();
    t.copy_inherited(bit, a);
    t == *b
}

/// Records which inherited properties were set on the element (see
/// [`SvgValues::specified`]).
pub(crate) fn set_specified(mask: u32, cv: &mut ComputedValues) {
    if cv.svg.specified != mask {
        Arc::make_mut(&mut cv.svg).specified = mask;
    }
}

// ------------------------------------------------------------------ presentation attributes

/// Presentation attributes that map 1:1 to a property of the same name.
const PRESENTATION_ATTRIBUTES: &[&str] = &[
    "alignment-baseline",
    "baseline-shift",
    "clip-path",
    "clip-rule",
    "color",
    "color-interpolation",
    "color-interpolation-filters",
    "cursor",
    "direction",
    "display",
    "dominant-baseline",
    "fill",
    "fill-opacity",
    "fill-rule",
    "filter",
    "flood-color",
    "flood-opacity",
    "font-family",
    "font-size",
    "font-size-adjust",
    "font-stretch",
    "font-style",
    "font-variant",
    "font-weight",
    "image-rendering",
    "letter-spacing",
    "lighting-color",
    "marker-end",
    "marker-mid",
    "marker-start",
    "mask",
    "mask-type",
    "opacity",
    "overflow",
    "paint-order",
    "pointer-events",
    "shape-rendering",
    "stop-color",
    "stop-opacity",
    "stroke",
    "stroke-dasharray",
    "stroke-dashoffset",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-miterlimit",
    "stroke-opacity",
    "stroke-width",
    "text-anchor",
    "text-decoration",
    "text-overflow",
    "text-rendering",
    "transform-origin",
    "unicode-bidi",
    "vector-effect",
    "visibility",
    "white-space",
    "word-spacing",
    "writing-mode",
];

/// An SVG `transform` attribute (SVG 1.1 syntax: unitless numbers,
/// `rotate(a cx cy)`) as a CSS `transform` value; `None` if invalid.
fn svg_transform_to_css(v: &str) -> Option<String> {
    let mut out = Vec::new();
    let mut rest = v.trim();
    while !rest.is_empty() {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
        if rest.is_empty() {
            break;
        }
        let open = rest.find('(')?;
        let close = rest.find(')')?;
        if close < open {
            return None;
        }
        let name = rest[..open].trim();
        let args: Vec<f64> = rest[open + 1..close]
            .split(|c: char| c == ',' || c.is_ascii_whitespace())
            .filter(|t| !t.is_empty())
            .map(|t| t.parse::<f64>().ok().filter(|v| v.is_finite()))
            .collect::<Option<_>>()?;
        let f = match (name, args.as_slice()) {
            ("matrix", [a, b, c, d, e, f]) => format!("matrix({a},{b},{c},{d},{e},{f})"),
            ("translate", [x]) => format!("translate({x}px)"),
            ("translate", [x, y]) => format!("translate({x}px,{y}px)"),
            ("scale", [x]) => format!("scale({x})"),
            ("scale", [x, y]) => format!("scale({x},{y})"),
            ("rotate", [a]) => format!("rotate({a}deg)"),
            ("rotate", [a, x, y]) => {
                format!(
                    "translate({x}px,{y}px) rotate({a}deg) translate({}px,{}px)",
                    -x, -y
                )
            }
            ("skewX", [a]) => format!("skewX({a}deg)"),
            ("skewY", [a]) => format!("skewY({a}deg)"),
            _ => return None,
        };
        out.push(f);
        rest = &rest[close + 1..];
    }
    (!out.is_empty()).then(|| out.join(" "))
}

/// A presentation attribute value usable inside a declaration block.
fn clean(v: &str) -> Option<&str> {
    let v = v.trim();
    (!v.is_empty() && !v.contains([';', '{', '}', '!'])).then_some(v)
}

/// A geometry attribute: unitless numbers are user units (px).
fn geometry_value(v: &str) -> Option<String> {
    let v = clean(v)?;
    if v.parse::<f64>().is_ok_and(f64::is_finite) {
        Some(format!("{v}px"))
    } else {
        Some(v.to_owned())
    }
}

/// The presentational hint declarations of an SVG element, as a
/// declaration block string (empty if none). `outermost` is true for an
/// `<svg>` element whose parent is not an SVG element, `document_root`
/// for the document element (of a standalone SVG document).
///
/// <https://www.w3.org/TR/SVG2/styling.html#PresentationAttributes>
/// Whether attribute `an` of SVG element `name` is a geometry property's
/// presentation attribute.
fn geometry_attribute(name: &str, an: &str, outermost: bool) -> bool {
    match name {
        "rect" => matches!(an, "x" | "y" | "width" | "height" | "rx" | "ry"),
        "circle" => matches!(an, "cx" | "cy" | "r"),
        "ellipse" => matches!(an, "cx" | "cy" | "rx" | "ry"),
        "image" | "foreignObject" => matches!(an, "x" | "y" | "width" | "height"),
        "svg" if outermost => matches!(an, "width" | "height"),
        "svg" => matches!(an, "x" | "y" | "width" | "height"),
        "use" => matches!(an, "x" | "y"),
        _ => false,
    }
}

/// Whether `an` is one of [`PRESENTATION_ATTRIBUTES`] (a `match`: the list
/// is looked at for every attribute of every SVG element).
fn is_presentation_attribute(an: &str) -> bool {
    let yes = matches!(
        an,
        "alignment-baseline"
            | "baseline-shift"
            | "clip-path"
            | "clip-rule"
            | "color"
            | "color-interpolation"
            | "color-interpolation-filters"
            | "cursor"
            | "direction"
            | "display"
            | "dominant-baseline"
            | "fill"
            | "fill-opacity"
            | "fill-rule"
            | "filter"
            | "flood-color"
            | "flood-opacity"
            | "font-family"
            | "font-size"
            | "font-size-adjust"
            | "font-stretch"
            | "font-style"
            | "font-variant"
            | "font-weight"
            | "image-rendering"
            | "letter-spacing"
            | "lighting-color"
            | "marker-end"
            | "marker-mid"
            | "marker-start"
            | "mask"
            | "mask-type"
            | "opacity"
            | "overflow"
            | "paint-order"
            | "pointer-events"
            | "shape-rendering"
            | "stop-color"
            | "stop-opacity"
            | "stroke"
            | "stroke-dasharray"
            | "stroke-dashoffset"
            | "stroke-linecap"
            | "stroke-linejoin"
            | "stroke-miterlimit"
            | "stroke-opacity"
            | "stroke-width"
            | "text-anchor"
            | "text-decoration"
            | "text-overflow"
            | "text-rendering"
            | "transform-origin"
            | "unicode-bidi"
            | "vector-effect"
            | "visibility"
            | "white-space"
            | "word-spacing"
            | "writing-mode"
    );
    debug_assert_eq!(yes, PRESENTATION_ATTRIBUTES.contains(&an));
    yes
}

/// Whether `an` is the `fill` of an animation element (what it does once it
/// has ended), and no paint.
fn is_freeze(name: &str, an: &str) -> bool {
    an == "fill"
        && matches!(
            name,
            "animate" | "animateMotion" | "animateTransform" | "set"
        )
}

/// Everything [`presentation_hints`] reads of SVG element `e`: the
/// attributes it maps (name and value, in order) are appended to `out`;
/// returns a hash of them with the element's name and the flags. Elements
/// with equal inputs have equal hints (most `<path>` and `<g>` elements
/// have none of these attributes).
pub fn hint_inputs<'e>(
    e: &'e ElementData,
    outermost: bool,
    document_root: bool,
    out: &mut Vec<(&'e str, &'e str)>,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let name = &*e.local_name;
    let mut h = crate::fxhash::FxHasher::default();
    (name, outermost, document_root).hash(&mut h);
    for attr in &e.attributes {
        if attr.namespace.is_some() {
            continue;
        }
        let an = &*attr.local_name;
        if (is_presentation_attribute(an) && !is_freeze(name, an))
            || (outermost && geometry_attribute(name, an, outermost))
            || (outermost && an == "transform")
            || (document_root && name == "svg" && matches!(an, "width" | "height"))
        {
            (an, &*attr.value).hash(&mut h);
            out.push((an, &attr.value));
        }
    }
    h.finish()
}

pub fn presentation_hints(e: &ElementData, outermost: bool, document_root: bool) -> String {
    let mut css = String::new();
    if e.namespace != Some(Namespace::Svg) {
        return css;
    }
    let name = &*e.local_name;
    // The root `<svg>` of an SVG document fills the viewport unless sized
    // (`auto` means 100% there; SVG 2 §8.6).
    if document_root && name == "svg" {
        for dim in ["width", "height"] {
            let given = e
                .attribute_ns(None, dim)
                .and_then(geometry_value)
                .is_some_and(|v| v != "auto");
            if !given {
                css.push_str(dim);
                css.push_str(":100%;");
            }
        }
    }
    // The SVG UA stylesheet (as hints, which author rules also override).
    // <https://www.w3.org/TR/SVG2/styling.html#UAStyleSheet>
    if !outermost {
        css.push_str("transform-origin:0 0;");
    } else if let Some(t) = e
        .attribute_ns(None, "transform")
        .and_then(svg_transform_to_css)
    {
        // The outermost `<svg>` is a CSS box: its `transform` attribute is
        // a CSS transform of that box.
        css.push_str("transform:");
        css.push_str(&t);
        css.push(';');
    }
    if matches!(
        name,
        "svg" | "symbol" | "image" | "marker" | "pattern" | "foreignObject"
    ) {
        css.push_str("overflow:hidden;");
    }
    for attr in &e.attributes {
        if attr.namespace.is_some() {
            continue;
        }
        let an = &*attr.local_name;
        if is_presentation_attribute(an) && !is_freeze(name, an) {
            if let Some(v) = clean(&attr.value) {
                let v = if matches!(an, "font-size" | "letter-spacing" | "word-spacing")
                    && v.parse::<f64>().is_ok()
                {
                    format!("{v}px")
                } else if an == "transform-origin" {
                    // `top 10` / `10 left` are invalid CSS position orders.
                    let t: Vec<&str> = v.split_ascii_whitespace().collect();
                    let kw = |s: &str, set: &[&str]| set.iter().any(|k| s.eq_ignore_ascii_case(k));
                    if t.len() >= 2
                        && ((kw(t[0], &["top", "bottom"])
                            && !kw(t[1], &["left", "right", "center"]))
                            || (!kw(t[0], &["top", "bottom", "left", "right", "center"])
                                && kw(t[1], &["left", "right"])))
                    {
                        continue;
                    }
                    // Unitless numbers are user units.
                    v.split_ascii_whitespace()
                        .map(|t| {
                            if t.parse::<f64>().is_ok() {
                                format!("{t}px")
                            } else {
                                t.to_owned()
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(" ")
                } else {
                    v.to_owned()
                };
                css.push_str(an);
                css.push(':');
                css.push_str(&v);
                css.push(';');
            }
            continue;
        }
        if outermost && geometry_attribute(name, an, outermost) {
            push_geometry(&mut css, an, &attr.value, document_root);
        }
        // `d` is not mapped: path data can be long and would make every
        // path's hint block unique; the renderer reads the attribute when
        // the `d` property is `none`.
    }
    css
}

/// The geometry attributes of `e` as declarations (`x:3px;width:2px;`):
/// those of all but the outermost `<svg>`, whose geometry is in
/// [`presentation_hints`]. They are kept apart from the other hints because
/// their values are mostly unique (shapes at their own positions): elements
/// whose other hints are alike share those, and the geometry is applied to
/// the styles they share.
pub fn geometry_hints(e: &ElementData, outermost: bool) -> String {
    let mut css = String::new();
    if outermost || e.namespace != Some(Namespace::Svg) {
        return css;
    }
    let name = &*e.local_name;
    for attr in &e.attributes {
        if attr.namespace.is_none() && geometry_attribute(name, &attr.local_name, false) {
            push_geometry(&mut css, &attr.local_name, &attr.value, false);
        }
    }
    css
}

/// Appends the declaration of geometry attribute `an` (if valid).
fn push_geometry(css: &mut String, an: &str, value: &str, document_root: bool) {
    let Some(v) = geometry_value(value) else {
        return;
    };
    if matches!(an, "width" | "height")
        && (v.trim_start().starts_with('-') || (document_root && v == "auto"))
    {
        return;
    }
    css.push_str(an);
    css.push(':');
    css.push_str(&v);
    css.push(';');
}

#[cfg(test)]
mod tests {
    use rustomium_dom::{Dom, ParseOptions, parse_document};

    use super::*;
    use crate::Stylist;
    use crate::computed::{Device, Size, StyleLookup};

    fn styles(html: &str) -> (Dom, crate::ComputedStyles) {
        let mut dom = Dom::new();
        let d = parse_document(&mut dom, html, ParseOptions::default());
        let device = Device {
            viewport_width: 800.0,
            viewport_height: 600.0,
            device_pixel_ratio: 1.0,
            color_scheme: ColorScheme::Light,
        };
        let s = Stylist::new().resolve(&dom, d, &device);
        (dom, s)
    }

    fn get(dom: &Dom, s: &crate::ComputedStyles, id: &str) -> Arc<ComputedValues> {
        let n = dom
            .all_nodes()
            .find(|&n| dom.element(n).and_then(|e| e.attribute("id")) == Some(id))
            .unwrap_or_else(|| panic!("no #{id}"));
        s.element_styles(n)
            .unwrap_or_else(|| panic!("#{id} not styled"))
            .primary
            .clone()
    }

    #[test]
    fn presentation_attributes_and_css() {
        let (dom, s) = styles(
            r##"<style>.c { fill: currentColor } #b { stroke-width: 3 }</style>
            <div style="color: rgb(0, 0, 255)">
            <svg id=root width=24 height="50%" viewBox="0 0 10 10" fill="red" stroke="green">
              <g id=g class=c fill="#00ff00" stroke-dasharray="1 2,3" stroke-linecap=round>
                <rect id=r x=1 y="2" width=3 height=4 rx=1 fill-opacity=0.5 fill-rule="evenodd"/>
                <path id=b stroke-width=2 marker-end="url(#m)" paint-order="stroke"/>
              </g>
              <circle id=c cx=5 cy=6 r=7 fill="url(#grad) none" style="stroke: none"/>
              <stop id=s stop-color=currentColor stop-opacity="50%"/>
            </svg></div>"##,
        );
        let root = get(&dom, &s, "root");
        // Outer <svg>: width/height are CSS sizes; not transform-origin 0 0.
        assert_eq!(
            root.width,
            Size::LengthPercentage(LengthPercentage::px(24.0))
        );
        assert_eq!(
            root.height,
            Size::LengthPercentage(LengthPercentage::percent(50.0))
        );
        assert_eq!(root.svg.fill, SvgPaint::Color(Rgba::rgb8(255, 0, 0)));
        assert_eq!(root.svg.specified & bits::FILL, bits::FILL);
        // An author rule beats the presentation attribute; currentColor stays a keyword.
        let g = get(&dom, &s, "g");
        assert_eq!(g.svg.fill, SvgPaint::CurrentColor);
        assert_eq!(g.svg.stroke, SvgPaint::Color(Rgba::rgb8(0, 128, 0)));
        assert_eq!(g.svg.stroke_linecap, StrokeLinecap::Round);
        assert_eq!(g.svg.stroke_dasharray.as_ref().map(|d| d.len()), Some(3));
        assert_eq!(g.svg.specified & bits::STROKE, 0, "stroke is inherited");
        assert_eq!(g.transforms.origin.0, LengthPercentage::ZERO);
        let r = get(&dom, &s, "r");
        assert_eq!(r.svg.x, LengthPercentage::px(1.0));
        assert_eq!(r.svg.y, LengthPercentage::px(2.0));
        assert_eq!(r.width, Size::LengthPercentage(LengthPercentage::px(3.0)));
        assert_eq!(r.svg.rx, Some(LengthPercentage::px(1.0)));
        assert_eq!(r.svg.ry, None);
        assert_eq!(r.svg.fill_opacity, 0.5);
        assert_eq!(r.svg.fill_rule, SvgFillRule::EvenOdd);
        assert_eq!(r.svg.fill, SvgPaint::CurrentColor, "inherited keyword");
        let b = get(&dom, &s, "b");
        assert_eq!(b.svg.stroke_width, LengthPercentage::px(3.0));
        assert_eq!(b.svg.marker_end.as_deref(), Some("#m"));
        assert_eq!(b.svg.paint_order.0[0], PaintLayer::Stroke);
        let c = get(&dom, &s, "c");
        assert_eq!(
            c.svg.fill,
            SvgPaint::Url("#grad".into(), PaintFallback::None)
        );
        assert_eq!(c.svg.stroke, SvgPaint::None);
        assert_eq!(c.svg.r, LengthPercentage::px(7.0));
        let st = get(&dom, &s, "s");
        assert_eq!(st.svg.stop_color, SvgColor::CurrentColor);
        assert_eq!(st.svg.stop_opacity, 0.5);
    }

    #[test]
    fn svg2_presentation_attributes() {
        // font-variant, text-overflow and pointer-events (SVG 2 §6.6).
        let (dom, s) = styles(
            r#"<svg><text id=t font-variant="small-caps" text-overflow="ellipsis" pointer-events="none">x</text></svg>"#,
        );
        let t = get(&dom, &s, "t");
        assert_eq!(t.font.features.caps, crate::font_features::Caps::SmallCaps);
        assert!(t.text_overflow.is_some());
        assert_eq!(t.pointer_events, crate::ui::PointerEvents::None);
    }

    #[test]
    fn hidden_svg_subtrees_are_styled() {
        let (dom, s) = styles(
            r#"<div hidden><svg><symbol id=sym><path id=p fill="red"/></symbol></svg></div>
               <svg style="display:none"><path id=q stroke="blue"/></svg>"#,
        );
        assert_eq!(
            get(&dom, &s, "p").svg.fill,
            SvgPaint::Color(Rgba::rgb8(255, 0, 0))
        );
        assert_eq!(
            get(&dom, &s, "q").svg.stroke,
            SvgPaint::Color(Rgba::rgb8(0, 0, 255))
        );
    }

    #[test]
    fn parsing_edge_cases() {
        use crate::properties::parse_property_declaration;
        let ok = |name: &str, value: &str| {
            let block = crate::properties::DeclarationBlock::parse_style_attribute(&format!(
                "{name}: {value}"
            ));
            !block.is_empty()
        };
        assert!(ok("stroke-width", "2"));
        assert!(ok("stroke-width", "10%"));
        assert!(!ok("stroke-width", "-1"));
        assert!(ok("stroke-dasharray", "none"));
        assert!(!ok("stroke-dasharray", "1 -2"));
        assert!(!ok("stroke-miterlimit", "0.5"));
        assert!(ok("paint-order", "markers"));
        assert!(!ok("paint-order", "fill fill"));
        assert!(ok("d", "path(\"M0 0 L 1 1\")"));
        assert!(ok("marker", "url(#a)"));
        assert!(ok("shape-rendering", "crispEdges"));
        assert!(!ok("cx", "5"), "unitless geometry is only for attributes");
        let _ = parse_property_declaration;
        assert!(
            presentation_hints(
                &ElementData {
                    namespace: Some(Namespace::Html),
                    prefix: None,
                    local_name: "svg".into(),
                    attributes: Vec::new(),
                    template_contents: None,
                    attr_nodes: Default::default(),
                    class_bits: Default::default(),
                    attr_bits: Default::default(),
                },
                true,
                false
            )
            .is_empty()
        );
    }

    #[test]
    fn equal_hint_inputs_give_equal_hints() {
        let mut dom = Dom::new();
        let d = parse_document(
            &mut dom,
            "<svg width=18 height=18 viewBox='0 0 18 18' class=icon><path d='M0 0'/>\
             <g transform='scale(2)'><path d='M1 1' fill=red/><rect x=1 width=2/><use x=3/>\
             <use href=#a/><circle r=2/><symbol id=a/><image/><marker/><g class=k/></g>\
             <path d='M5 5' fill=red/><rect x=1 width=2/><rect width=2 x=1/>\
             <svg x=2><path d='M2 2' xml:space=preserve/></svg></svg><svg transform='rotate(2)'/>\
             <svg width=18 height=18 class=other><path d='M9 9'/></svg>",
            ParseOptions::default(),
        );
        // (Name and flags, inputs, their hash, the hints.)
        type Seen = (String, Vec<(String, String)>, u64, String);
        let mut seen: Vec<Seen> = Vec::new();
        let mut repeats = 0;
        for n in dom.descendants(d) {
            let Some(e) = dom.element(n) else { continue };
            for outermost in [false, true] {
                for root in [false, true] {
                    let mut inputs = Vec::new();
                    let h = hint_inputs(e, outermost, root, &mut inputs);
                    let key = (
                        format!("{} {outermost} {root}", e.local_name),
                        inputs
                            .iter()
                            .map(|(a, b)| (a.to_string(), b.to_string()))
                            .collect::<Vec<_>>(),
                    );
                    let css = presentation_hints(e, outermost, root);
                    match seen.iter().find(|s| s.0 == key.0 && s.1 == key.1) {
                        Some(s) => {
                            repeats += 1;
                            assert_eq!(s.2, h);
                            assert_eq!(s.3, css, "{}", key.0);
                        }
                        None => seen.push((key.0, key.1, h, css)),
                    }
                }
            }
        }
        assert!(repeats > 10, "{repeats}");
    }
}
