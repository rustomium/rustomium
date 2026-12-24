//! Supported properties, specified values and declaration parsing.
//!
//! Every longhand of the [`computed`](crate::computed) contract is parsed,
//! plus the logical (flow-relative) box properties the UA stylesheet needs
//! and the common shorthands. Unknown properties and invalid values are
//! dropped, as CSS requires; [`is_supported_declaration`] backs `@supports`.

use std::sync::Arc;

use rustomium_css_parser::{ComponentValue, Token};

use crate::color::{SpecifiedColor, parse_color};
use crate::computed::{
    AlignKeyword, Alignment, BorderCollapse, CaptionSide, EmptyCells, FlexDirection, FlexWrap,
    OverflowPosition, TableLayout,
};
use crate::computed::{
    BorderStyle, BoxSizing, Direction, Display, DisplayInside, DisplayInternal, DisplayOutside,
    FontFamily, FontStyle, GenericFamily, ListStylePosition, ListStyleType, Overflow, OverflowWrap,
    OverscrollBehavior, Position, TextDecorationLine, TextDecorationStyle, TextTransform,
    TextWrapMode, VerticalAlign, Visibility, WhiteSpaceCollapse,
};
use crate::input::{Input, contains_var, split_commas};
use crate::values::{
    AnchorMode, SpecifiedLP, parse_angle, parse_integer, parse_length, parse_length_percentage,
    parse_length_percentage_in, parse_non_negative_lp, parse_non_negative_lp_in, parse_number,
    parse_percentage,
};

macro_rules! longhands {
    ($($id:ident = $name:literal, inherited: $inh:literal;)*) => {
        /// A supported longhand property.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        #[allow(missing_docs)]
        pub enum LonghandId { $($id,)* }

        impl LonghandId {
            /// All longhands.
            pub const ALL: &'static [LonghandId] = &[$(LonghandId::$id,)*];
            /// The number of longhands.
            pub const COUNT: usize = Self::ALL.len();

            /// The property name.
            pub fn name(self) -> &'static str {
                match self { $(LonghandId::$id => $name,)* }
            }

            /// Looks up a (lowercase) property name.
            pub fn from_name(name: &str) -> Option<LonghandId> {
                match name { $($name => Some(LonghandId::$id),)* _ => None }
            }

            /// Whether the property is inherited.
            pub fn is_inherited(self) -> bool {
                match self { $(LonghandId::$id => $inh,)* }
            }
        }
    };
}

longhands! {
    Display = "display", inherited: false;
    Position = "position", inherited: false;
    Float = "float", inherited: false;
    Clear = "clear", inherited: false;
    BoxSizing = "box-sizing", inherited: false;
    OverflowX = "overflow-x", inherited: false;
    OverflowY = "overflow-y", inherited: false;
    OverscrollBehaviorX = "overscroll-behavior-x", inherited: false;
    OverscrollBehaviorY = "overscroll-behavior-y", inherited: false;
    OverscrollBehaviorInline = "overscroll-behavior-inline", inherited: false;
    OverscrollBehaviorBlock = "overscroll-behavior-block", inherited: false;
    ScrollBehavior = "scroll-behavior", inherited: false;
    ScrollSnapType = "scroll-snap-type", inherited: false;
    ScrollSnapAlign = "scroll-snap-align", inherited: false;
    ScrollSnapStop = "scroll-snap-stop", inherited: false;
    ScrollPaddingTop = "scroll-padding-top", inherited: false;
    ScrollPaddingRight = "scroll-padding-right", inherited: false;
    ScrollPaddingBottom = "scroll-padding-bottom", inherited: false;
    ScrollPaddingLeft = "scroll-padding-left", inherited: false;
    ScrollPaddingBlockStart = "scroll-padding-block-start", inherited: false;
    ScrollPaddingBlockEnd = "scroll-padding-block-end", inherited: false;
    ScrollPaddingInlineStart = "scroll-padding-inline-start", inherited: false;
    ScrollPaddingInlineEnd = "scroll-padding-inline-end", inherited: false;
    ScrollMarginTop = "scroll-margin-top", inherited: false;
    ScrollMarginRight = "scroll-margin-right", inherited: false;
    ScrollMarginBottom = "scroll-margin-bottom", inherited: false;
    ScrollMarginLeft = "scroll-margin-left", inherited: false;
    ScrollMarginBlockStart = "scroll-margin-block-start", inherited: false;
    ScrollMarginBlockEnd = "scroll-margin-block-end", inherited: false;
    ScrollMarginInlineStart = "scroll-margin-inline-start", inherited: false;
    ScrollMarginInlineEnd = "scroll-margin-inline-end", inherited: false;
    Top = "top", inherited: false;
    Right = "right", inherited: false;
    Bottom = "bottom", inherited: false;
    Left = "left", inherited: false;
    InsetBlockStart = "inset-block-start", inherited: false;
    InsetBlockEnd = "inset-block-end", inherited: false;
    InsetInlineStart = "inset-inline-start", inherited: false;
    InsetInlineEnd = "inset-inline-end", inherited: false;
    ZIndex = "z-index", inherited: false;
    Width = "width", inherited: false;
    Height = "height", inherited: false;
    MinWidth = "min-width", inherited: false;
    MinHeight = "min-height", inherited: false;
    MaxWidth = "max-width", inherited: false;
    MaxHeight = "max-height", inherited: false;
    InlineSize = "inline-size", inherited: false;
    BlockSize = "block-size", inherited: false;
    MinInlineSize = "min-inline-size", inherited: false;
    MinBlockSize = "min-block-size", inherited: false;
    MaxInlineSize = "max-inline-size", inherited: false;
    MaxBlockSize = "max-block-size", inherited: false;
    MarginTop = "margin-top", inherited: false;
    MarginRight = "margin-right", inherited: false;
    MarginBottom = "margin-bottom", inherited: false;
    MarginLeft = "margin-left", inherited: false;
    MarginBlockStart = "margin-block-start", inherited: false;
    MarginBlockEnd = "margin-block-end", inherited: false;
    MarginInlineStart = "margin-inline-start", inherited: false;
    MarginInlineEnd = "margin-inline-end", inherited: false;
    PaddingTop = "padding-top", inherited: false;
    PaddingRight = "padding-right", inherited: false;
    PaddingBottom = "padding-bottom", inherited: false;
    PaddingLeft = "padding-left", inherited: false;
    PaddingBlockStart = "padding-block-start", inherited: false;
    PaddingBlockEnd = "padding-block-end", inherited: false;
    PaddingInlineStart = "padding-inline-start", inherited: false;
    PaddingInlineEnd = "padding-inline-end", inherited: false;
    BorderTopWidth = "border-top-width", inherited: false;
    BorderRightWidth = "border-right-width", inherited: false;
    BorderBottomWidth = "border-bottom-width", inherited: false;
    BorderLeftWidth = "border-left-width", inherited: false;
    BorderBlockStartWidth = "border-block-start-width", inherited: false;
    BorderBlockEndWidth = "border-block-end-width", inherited: false;
    BorderInlineStartWidth = "border-inline-start-width", inherited: false;
    BorderInlineEndWidth = "border-inline-end-width", inherited: false;
    BorderTopStyle = "border-top-style", inherited: false;
    BorderRightStyle = "border-right-style", inherited: false;
    BorderBottomStyle = "border-bottom-style", inherited: false;
    BorderLeftStyle = "border-left-style", inherited: false;
    BorderBlockStartStyle = "border-block-start-style", inherited: false;
    BorderBlockEndStyle = "border-block-end-style", inherited: false;
    BorderInlineStartStyle = "border-inline-start-style", inherited: false;
    BorderInlineEndStyle = "border-inline-end-style", inherited: false;
    BorderTopColor = "border-top-color", inherited: false;
    BorderRightColor = "border-right-color", inherited: false;
    BorderBottomColor = "border-bottom-color", inherited: false;
    BorderLeftColor = "border-left-color", inherited: false;
    BorderBlockStartColor = "border-block-start-color", inherited: false;
    BorderBlockEndColor = "border-block-end-color", inherited: false;
    BorderInlineStartColor = "border-inline-start-color", inherited: false;
    BorderInlineEndColor = "border-inline-end-color", inherited: false;
    BorderTopLeftRadius = "border-top-left-radius", inherited: false;
    BorderTopRightRadius = "border-top-right-radius", inherited: false;
    BorderBottomRightRadius = "border-bottom-right-radius", inherited: false;
    BorderBottomLeftRadius = "border-bottom-left-radius", inherited: false;
    VerticalAlign = "vertical-align", inherited: false;
    BackgroundColor = "background-color", inherited: false;
    Opacity = "opacity", inherited: false;
    TextDecorationLine = "text-decoration-line", inherited: false;
    TextDecorationStyle = "text-decoration-style", inherited: false;
    TextDecorationColor = "text-decoration-color", inherited: false;
    Content = "content", inherited: false;
    Color = "color", inherited: true;
    FontFamily = "font-family", inherited: true;
    FontSize = "font-size", inherited: true;
    FontWeight = "font-weight", inherited: true;
    FontStyle = "font-style", inherited: true;
    FontStretch = "font-stretch", inherited: true;
    FontFeatureSettings = "font-feature-settings", inherited: true;
    FontVariationSettings = "font-variation-settings", inherited: true;
    FontVariantLigatures = "font-variant-ligatures", inherited: true;
    FontVariantCaps = "font-variant-caps", inherited: true;
    FontVariantAlternates = "font-variant-alternates", inherited: true;
    FontVariantNumeric = "font-variant-numeric", inherited: true;
    FontVariantEastAsian = "font-variant-east-asian", inherited: true;
    FontVariantPosition = "font-variant-position", inherited: true;
    FontVariantEmoji = "font-variant-emoji", inherited: true;
    FontKerning = "font-kerning", inherited: true;
    FontOpticalSizing = "font-optical-sizing", inherited: true;
    FontSynthesisWeight = "font-synthesis-weight", inherited: true;
    FontSynthesisStyle = "font-synthesis-style", inherited: true;
    FontSynthesisSmallCaps = "font-synthesis-small-caps", inherited: true;
    FontSynthesisPosition = "font-synthesis-position", inherited: true;
    FontLanguageOverride = "font-language-override", inherited: true;
    LineHeight = "line-height", inherited: true;
    TextAlign = "text-align", inherited: true;
    TextIndent = "text-indent", inherited: true;
    Direction = "direction", inherited: true;
    WritingMode = "writing-mode", inherited: true;
    TextOrientation = "text-orientation", inherited: true;
    TextCombineUpright = "text-combine-upright", inherited: true;
    WhiteSpaceCollapse = "white-space-collapse", inherited: true;
    TextWrapMode = "text-wrap-mode", inherited: true;
    TextTransform = "text-transform", inherited: true;
    LetterSpacing = "letter-spacing", inherited: true;
    WordSpacing = "word-spacing", inherited: true;
    Visibility = "visibility", inherited: true;
    ListStyleType = "list-style-type", inherited: true;
    ListStylePosition = "list-style-position", inherited: true;
    OverflowWrap = "overflow-wrap", inherited: true;
    FlexDirection = "flex-direction", inherited: false;
    FlexWrap = "flex-wrap", inherited: false;
    FlexGrow = "flex-grow", inherited: false;
    FlexShrink = "flex-shrink", inherited: false;
    FlexBasis = "flex-basis", inherited: false;
    Order = "order", inherited: false;
    JustifyContent = "justify-content", inherited: false;
    AlignContent = "align-content", inherited: false;
    AlignItems = "align-items", inherited: false;
    AlignSelf = "align-self", inherited: false;
    RowGap = "row-gap", inherited: false;
    ColumnGap = "column-gap", inherited: false;
    ColumnCount = "column-count", inherited: false;
    ColumnWidth = "column-width", inherited: false;
    ColumnHeight = "column-height", inherited: false;
    ColumnRuleStyle = "column-rule-style", inherited: false;
    ColumnRuleWidth = "column-rule-width", inherited: false;
    ColumnRuleColor = "column-rule-color", inherited: false;
    ColumnSpan = "column-span", inherited: false;
    ColumnFill = "column-fill", inherited: false;
    BreakBefore = "break-before", inherited: false;
    BreakAfter = "break-after", inherited: false;
    BreakInside = "break-inside", inherited: false;
    Orphans = "orphans", inherited: true;
    Widows = "widows", inherited: true;
    TableLayout = "table-layout", inherited: false;
    BorderCollapse = "border-collapse", inherited: true;
    BorderSpacing = "border-spacing", inherited: true;
    CaptionSide = "caption-side", inherited: true;
    EmptyCells = "empty-cells", inherited: true;
    Appearance = "appearance", inherited: false;
    AccentColor = "accent-color", inherited: true;
    CaretColor = "caret-color", inherited: true;
    ColorScheme = "color-scheme", inherited: true;
    ScrollbarWidth = "scrollbar-width", inherited: false;
    ScrollbarColor = "scrollbar-color", inherited: true;
    Hyphens = "hyphens", inherited: true;
    WordBreak = "word-break", inherited: true;
    LineBreak = "line-break", inherited: true;
    WrapInside = "wrap-inside", inherited: false;
    Contain = "contain", inherited: false;
    ContentVisibility = "content-visibility", inherited: false;
    CounterReset = "counter-reset", inherited: false;
    CounterIncrement = "counter-increment", inherited: false;
    CounterSet = "counter-set", inherited: false;
    UserSelect = "user-select", inherited: false;
    PointerEvents = "pointer-events", inherited: true;
    TouchAction = "touch-action", inherited: false;
    ScrollbarGutter = "scrollbar-gutter", inherited: false;
    FieldSizing = "field-sizing", inherited: false;
    BackgroundImage = "background-image", inherited: false;
    BackgroundPositionX = "background-position-x", inherited: false;
    BackgroundPositionY = "background-position-y", inherited: false;
    BackgroundSize = "background-size", inherited: false;
    BackgroundRepeat = "background-repeat", inherited: false;
    BackgroundAttachment = "background-attachment", inherited: false;
    BackgroundOrigin = "background-origin", inherited: false;
    BackgroundClip = "background-clip", inherited: false;
    MaskImage = "mask-image", inherited: false;
    MaskPosition = "mask-position", inherited: false;
    MaskSize = "mask-size", inherited: false;
    MaskRepeat = "mask-repeat", inherited: false;
    MaskOrigin = "mask-origin", inherited: false;
    MaskClip = "mask-clip", inherited: false;
    MaskMode = "mask-mode", inherited: false;
    MaskComposite = "mask-composite", inherited: false;
    BoxShadow = "box-shadow", inherited: false;
    Cursor = "cursor", inherited: true;
    ImageRendering = "image-rendering", inherited: true;
    ListStyleImage = "list-style-image", inherited: true;
    TextShadow = "text-shadow", inherited: true;
    WebkitTextStrokeWidth = "-webkit-text-stroke-width", inherited: true;
    WebkitTextStrokeColor = "-webkit-text-stroke-color", inherited: true;
    BoxDecorationBreak = "box-decoration-break", inherited: false;
    JustifyItems = "justify-items", inherited: false;
    JustifySelf = "justify-self", inherited: false;
    GridTemplateRows = "grid-template-rows", inherited: false;
    GridTemplateColumns = "grid-template-columns", inherited: false;
    GridTemplateAreas = "grid-template-areas", inherited: false;
    GridAutoRows = "grid-auto-rows", inherited: false;
    GridAutoColumns = "grid-auto-columns", inherited: false;
    GridAutoFlow = "grid-auto-flow", inherited: false;
    GridRowStart = "grid-row-start", inherited: false;
    GridRowEnd = "grid-row-end", inherited: false;
    GridColumnStart = "grid-column-start", inherited: false;
    GridColumnEnd = "grid-column-end", inherited: false;
    Transform = "transform", inherited: false;
    TransformOrigin = "transform-origin", inherited: false;
    TransformBox = "transform-box", inherited: false;
    Translate = "translate", inherited: false;
    Rotate = "rotate", inherited: false;
    Scale = "scale", inherited: false;
    AspectRatio = "aspect-ratio", inherited: false;
    ObjectFit = "object-fit", inherited: false;
    ObjectPosition = "object-position", inherited: false;
    WebkitBoxAlign = "-webkit-box-align", inherited: false;
    WebkitBoxOrient = "-webkit-box-orient", inherited: false;
    TextOverflow = "text-overflow", inherited: false;
    MaxLines = "max-lines", inherited: false;
    BlockEllipsis = "block-ellipsis", inherited: true;
    Continue = "continue", inherited: false;
    Clip = "clip", inherited: false;
    Fill = "fill", inherited: true;
    FillOpacity = "fill-opacity", inherited: true;
    FillRule = "fill-rule", inherited: true;
    Stroke = "stroke", inherited: true;
    StrokeOpacity = "stroke-opacity", inherited: true;
    StrokeWidth = "stroke-width", inherited: true;
    StrokeLinecap = "stroke-linecap", inherited: true;
    StrokeLinejoin = "stroke-linejoin", inherited: true;
    StrokeMiterlimit = "stroke-miterlimit", inherited: true;
    StrokeDasharray = "stroke-dasharray", inherited: true;
    StrokeDashoffset = "stroke-dashoffset", inherited: true;
    ClipRule = "clip-rule", inherited: true;
    MarkerStart = "marker-start", inherited: true;
    MarkerMid = "marker-mid", inherited: true;
    MarkerEnd = "marker-end", inherited: true;
    PaintOrder = "paint-order", inherited: true;
    TextAnchor = "text-anchor", inherited: true;
    DominantBaseline = "dominant-baseline", inherited: true;
    ShapeRendering = "shape-rendering", inherited: true;
    VectorEffect = "vector-effect", inherited: false;
    StopColor = "stop-color", inherited: false;
    StopOpacity = "stop-opacity", inherited: false;
    ClipPath = "clip-path", inherited: false;
    Filter = "filter", inherited: false;
    FloodColor = "flood-color", inherited: false;
    FloodOpacity = "flood-opacity", inherited: false;
    LightingColor = "lighting-color", inherited: false;
    ColorInterpolationFilters = "color-interpolation-filters", inherited: true;
    ColorInterpolation = "color-interpolation", inherited: true;
    Cx = "cx", inherited: false;
    Cy = "cy", inherited: false;
    R = "r", inherited: false;
    Rx = "rx", inherited: false;
    Ry = "ry", inherited: false;
    X = "x", inherited: false;
    Y = "y", inherited: false;
    D = "d", inherited: false;
    MixBlendMode = "mix-blend-mode", inherited: false;
    Isolation = "isolation", inherited: false;
    BackgroundBlendMode = "background-blend-mode", inherited: false;
    BackdropFilter = "backdrop-filter", inherited: false;
    WillChange = "will-change", inherited: false;
    ViewTransitionName = "view-transition-name", inherited: false;
    AnimationName = "animation-name", inherited: false;
    AnimationDuration = "animation-duration", inherited: false;
    AnimationTimingFunction = "animation-timing-function", inherited: false;
    AnimationDelay = "animation-delay", inherited: false;
    AnimationIterationCount = "animation-iteration-count", inherited: false;
    AnimationDirection = "animation-direction", inherited: false;
    AnimationFillMode = "animation-fill-mode", inherited: false;
    AnimationPlayState = "animation-play-state", inherited: false;
    AnimationComposition = "animation-composition", inherited: false;
    AnimationTimeline = "animation-timeline", inherited: false;
    AnimationRangeStart = "animation-range-start", inherited: false;
    AnimationRangeEnd = "animation-range-end", inherited: false;
    ScrollTimelineName = "scroll-timeline-name", inherited: false;
    ScrollTimelineAxis = "scroll-timeline-axis", inherited: false;
    ViewTimelineName = "view-timeline-name", inherited: false;
    ViewTimelineAxis = "view-timeline-axis", inherited: false;
    ViewTimelineInset = "view-timeline-inset", inherited: false;
    TimelineScope = "timeline-scope", inherited: false;
    TransitionProperty = "transition-property", inherited: false;
    TransitionDuration = "transition-duration", inherited: false;
    TransitionTimingFunction = "transition-timing-function", inherited: false;
    TransitionDelay = "transition-delay", inherited: false;
    TransitionBehavior = "transition-behavior", inherited: false;
    OutlineStyle = "outline-style", inherited: false;
    OutlineWidth = "outline-width", inherited: false;
    OutlineColor = "outline-color", inherited: false;
    OutlineOffset = "outline-offset", inherited: false;
    ContainerType = "container-type", inherited: false;
    ContainerName = "container-name", inherited: false;
    Zoom = "zoom", inherited: false;
    AnchorName = "anchor-name", inherited: false;
    AnchorScope = "anchor-scope", inherited: false;
    PositionAnchor = "position-anchor", inherited: false;
    PositionArea = "position-area", inherited: false;
    PositionTryFallbacks = "position-try-fallbacks", inherited: false;
    PositionTryOrder = "position-try-order", inherited: false;
    PositionVisibility = "position-visibility", inherited: false;
}

/// Sides in the order top, right, bottom, left (physical) or block-start,
/// block-end, inline-start, inline-end (logical).
type Four = [LonghandId; 4];

use LonghandId as L;

const INSET: Four = [L::Top, L::Right, L::Bottom, L::Left];
const MARGIN: Four = [L::MarginTop, L::MarginRight, L::MarginBottom, L::MarginLeft];
const PADDING: Four = [
    L::PaddingTop,
    L::PaddingRight,
    L::PaddingBottom,
    L::PaddingLeft,
];
const BORDER_WIDTH: Four = [
    L::BorderTopWidth,
    L::BorderRightWidth,
    L::BorderBottomWidth,
    L::BorderLeftWidth,
];
const BORDER_STYLE: Four = [
    L::BorderTopStyle,
    L::BorderRightStyle,
    L::BorderBottomStyle,
    L::BorderLeftStyle,
];
const SCROLL_PADDING: Four = [
    L::ScrollPaddingTop,
    L::ScrollPaddingRight,
    L::ScrollPaddingBottom,
    L::ScrollPaddingLeft,
];
const SCROLL_MARGIN: Four = [
    L::ScrollMarginTop,
    L::ScrollMarginRight,
    L::ScrollMarginBottom,
    L::ScrollMarginLeft,
];
const BORDER_COLOR: Four = [
    L::BorderTopColor,
    L::BorderRightColor,
    L::BorderBottomColor,
    L::BorderLeftColor,
];

impl LonghandId {
    /// For a flow-relative property, its physical equivalent given the
    /// direction in a horizontal writing mode. Physical properties map to
    /// themselves.
    pub fn to_physical(self, dir: Direction) -> LonghandId {
        self.to_physical_wm(crate::computed::WritingMode::HorizontalTb, dir)
    }

    /// For a flow-relative property, its physical equivalent given the
    /// writing mode and direction (CSS Logical 1 §4). Physical properties
    /// map to themselves.
    pub fn to_physical_wm(self, wm: crate::computed::WritingMode, dir: Direction) -> LonghandId {
        let side = |phys: Four, which: u8| -> LonghandId { phys[wm.physical_side(dir, which)] };
        let vertical = wm.is_vertical();
        let (w, h) = if vertical {
            (L::Height, L::Width)
        } else {
            (L::Width, L::Height)
        };
        match self {
            L::InsetBlockStart => side(INSET, 0),
            L::InsetBlockEnd => side(INSET, 1),
            L::InsetInlineStart => side(INSET, 2),
            L::InsetInlineEnd => side(INSET, 3),
            L::MarginBlockStart => side(MARGIN, 0),
            L::MarginBlockEnd => side(MARGIN, 1),
            L::MarginInlineStart => side(MARGIN, 2),
            L::MarginInlineEnd => side(MARGIN, 3),
            L::PaddingBlockStart => side(PADDING, 0),
            L::PaddingBlockEnd => side(PADDING, 1),
            L::PaddingInlineStart => side(PADDING, 2),
            L::PaddingInlineEnd => side(PADDING, 3),
            L::BorderBlockStartWidth => side(BORDER_WIDTH, 0),
            L::BorderBlockEndWidth => side(BORDER_WIDTH, 1),
            L::BorderInlineStartWidth => side(BORDER_WIDTH, 2),
            L::BorderInlineEndWidth => side(BORDER_WIDTH, 3),
            L::BorderBlockStartStyle => side(BORDER_STYLE, 0),
            L::BorderBlockEndStyle => side(BORDER_STYLE, 1),
            L::BorderInlineStartStyle => side(BORDER_STYLE, 2),
            L::BorderInlineEndStyle => side(BORDER_STYLE, 3),
            L::BorderBlockStartColor => side(BORDER_COLOR, 0),
            L::BorderBlockEndColor => side(BORDER_COLOR, 1),
            L::BorderInlineStartColor => side(BORDER_COLOR, 2),
            L::BorderInlineEndColor => side(BORDER_COLOR, 3),
            L::ScrollPaddingBlockStart => side(SCROLL_PADDING, 0),
            L::ScrollPaddingBlockEnd => side(SCROLL_PADDING, 1),
            L::ScrollPaddingInlineStart => side(SCROLL_PADDING, 2),
            L::ScrollPaddingInlineEnd => side(SCROLL_PADDING, 3),
            L::ScrollMarginBlockStart => side(SCROLL_MARGIN, 0),
            L::ScrollMarginBlockEnd => side(SCROLL_MARGIN, 1),
            L::ScrollMarginInlineStart => side(SCROLL_MARGIN, 2),
            L::ScrollMarginInlineEnd => side(SCROLL_MARGIN, 3),
            L::OverscrollBehaviorInline if vertical => L::OverscrollBehaviorY,
            L::OverscrollBehaviorBlock if vertical => L::OverscrollBehaviorX,
            L::OverscrollBehaviorInline => L::OverscrollBehaviorX,
            L::OverscrollBehaviorBlock => L::OverscrollBehaviorY,
            L::InlineSize => w,
            L::BlockSize => h,
            L::MinInlineSize if vertical => L::MinHeight,
            L::MinBlockSize if vertical => L::MinWidth,
            L::MaxInlineSize if vertical => L::MaxHeight,
            L::MaxBlockSize if vertical => L::MaxWidth,
            L::MinInlineSize => L::MinWidth,
            L::MinBlockSize => L::MinHeight,
            L::MaxInlineSize => L::MaxWidth,
            L::MaxBlockSize => L::MaxHeight,
            other => other,
        }
    }

    /// Whether this is a flow-relative property.
    pub fn is_logical(self) -> bool {
        self.to_physical(Direction::Ltr) != self || matches!(self, L::InlineSize)
    }
}

/// CSS-wide keywords.
///
/// <https://www.w3.org/TR/css-cascade-5/#defaulting-keywords>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CssWide {
    /// `initial`
    Initial,
    /// `inherit`
    Inherit,
    /// `unset`
    Unset,
    /// `revert`
    Revert,
    /// `revert-layer`
    RevertLayer,
}

impl CssWide {
    /// Parses a CSS-wide keyword.
    pub fn from_ident(s: &str) -> Option<CssWide> {
        Some(match s.to_ascii_lowercase().as_str() {
            "initial" => CssWide::Initial,
            "inherit" => CssWide::Inherit,
            "unset" => CssWide::Unset,
            "revert" => CssWide::Revert,
            "revert-layer" => CssWide::RevertLayer,
            _ => return None,
        })
    }
}

/// `float` before mapping logical values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum FloatSpec {
    None,
    Left,
    Right,
    InlineStart,
    InlineEnd,
}

/// `clear` before mapping logical values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum ClearSpec {
    None,
    Left,
    Right,
    Both,
    InlineStart,
    InlineEnd,
}

/// `auto | <length-percentage>`.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum LPAuto {
    Auto,
    LP(SpecifiedLP),
}

/// Specified `width`/`height`/`min-*`.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum SizeSpec {
    Auto,
    /// `stretch` (and its prefixed aliases): computes to `auto` with the
    /// `ComputedValues::width_stretch` / `height_stretch` flag.
    Stretch,
    LP(SpecifiedLP),
    MinContent,
    MaxContent,
    FitContent,
}

/// Specified `max-*`.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum MaxSizeSpec {
    None,
    LP(SpecifiedLP),
    MinContent,
    MaxContent,
    FitContent,
}

/// `<line-width>`.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum LineWidth {
    Thin,
    Medium,
    Thick,
    Length(SpecifiedLP),
}

/// Specified `vertical-align`.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum VerticalAlignSpec {
    Keyword(VerticalAlign),
    LP(SpecifiedLP),
}

/// One specified item of `content`.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum ContentItemSpec {
    String(Arc<str>),
    Attr(Arc<str>),
    OpenQuote,
    CloseQuote,
    NoOpenQuote,
    NoCloseQuote,
    /// `counter(name, style)`.
    Counter(Arc<str>, ListStyleType),
    /// `counters(name, separator, style)`.
    Counters(Arc<str>, Arc<str>, ListStyleType),
}

/// Specified `content`.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum ContentSpec {
    Normal,
    None,
    Items(Vec<ContentItemSpec>),
}

/// Specified `font-size`.
#[derive(Debug, Clone, PartialEq)]
pub enum FontSizeSpec {
    /// An absolute keyword, as a multiple of `medium` (16px).
    Keyword(f32),
    /// `smaller`
    Smaller,
    /// `larger`
    Larger,
    /// A length or percentage (of the parent's font size).
    LP(SpecifiedLP),
}

/// Specified `font-weight`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FontWeightSpec {
    /// A number (`normal` = 400, `bold` = 700).
    Absolute(f32),
    /// `bolder`
    Bolder,
    /// `lighter`
    Lighter,
}

/// Specified `line-height`.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum LineHeightSpec {
    Normal,
    Number(f32),
    LP(SpecifiedLP),
}

/// Specified `text-align`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum TextAlignSpec {
    Start,
    End,
    Left,
    Right,
    Center,
    Justify,
    MatchParent,
    /// `-internal-th-center`: `center` when the parent's `text-align` is
    /// initial, else inherited (HTML §15.3.8, `th` elements).
    ThCenter,
}

/// A specified value of some longhand.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum SpecifiedValue {
    Display(Display),
    Position(Position),
    Float(FloatSpec),
    Clear(ClearSpec),
    BoxSizing(BoxSizing),
    Overflow(Overflow),
    LPAuto(LPAuto),
    LP(SpecifiedLP),
    ZIndex(Option<i32>),
    Size(SizeSpec),
    MaxSize(MaxSizeSpec),
    LineWidth(LineWidth),
    BorderStyle(BorderStyle),
    Color(SpecifiedColor),
    Radius(SpecifiedLP, SpecifiedLP),
    VerticalAlign(VerticalAlignSpec),
    Opacity(f32),
    /// `zoom` (`normal` and `0` are 1).
    Zoom(f32),
    TextDecorationLine(TextDecorationLine),
    TextDecorationStyle(TextDecorationStyle),
    Content(ContentSpec),
    FontFamily(Arc<[FontFamily]>),
    FontSize(FontSizeSpec),
    FontWeight(FontWeightSpec),
    FontStyle(FontStyle),
    FontStretch(f32),
    LineHeight(LineHeightSpec),
    TextAlign(TextAlignSpec),
    Direction(Direction),
    WritingMode(crate::computed::WritingMode),
    TextOrientation(crate::computed::TextOrientation),
    TextCombineUpright(crate::computed::TextCombineUpright),
    WhiteSpaceCollapse(WhiteSpaceCollapse),
    TextWrapMode(TextWrapMode),
    TextTransform(TextTransform),
    /// `letter-spacing`/`word-spacing`: `None` is `normal`.
    Spacing(Option<SpecifiedLP>),
    Visibility(Visibility),
    ListStyleType(ListStyleType),
    ListStylePosition(ListStylePosition),
    OverflowWrap(OverflowWrap),
    /// `counter-reset`, `counter-increment`, `counter-set`.
    Counters(crate::counters::Counters),
    Overscroll(OverscrollBehavior),
    FlexDirection(FlexDirection),
    FlexWrap(FlexWrap),
    /// A non-negative number (`flex-grow`, `flex-shrink`).
    Number(f32),
    FlexBasis(FlexBasisSpec),
    /// An integer (`order`).
    Integer(i32),
    Alignment(Alignment),
    /// `row-gap`/`column-gap`: `None` is `normal`.
    Gap(Option<SpecifiedLP>),
    TableLayout(TableLayout),
    BorderCollapse(BorderCollapse),
    /// `border-spacing` horizontal and vertical lengths.
    BorderSpacing(SpecifiedLP, SpecifiedLP),
    CaptionSide(CaptionSide),
    EmptyCells(EmptyCells),
    /// `appearance`, `accent-color`, `caret-color`, `color-scheme` (see [`crate::ui`]).
    Ui(crate::ui::UiValue),
    /// Backgrounds, masks, shadows, `cursor`, `image-rendering`,
    /// `list-style-image` (see [`crate::background`]).
    Background(Box<crate::background::BgValue>),
    /// Grid templates, auto tracks/flow and placement (see [`crate::grid`]).
    Grid(Box<crate::grid::GridValue>),
    /// Transforms, `aspect-ratio`, `object-*` (see [`crate::transform`]).
    Transform(Box<crate::transform::TransformValue>),
    /// SVG painting, markers, stops and geometry (see [`crate::svg`]).
    Svg(Box<crate::svg::SvgValue>),
    /// Blend modes, `isolation`, `backdrop-filter` (see
    /// [`crate::compositing`]).
    Compositing(Box<crate::compositing::CompositingValue>),
    /// Animation and transition longhands (see [`crate::animation`]).
    Animation(Box<crate::animation::AnimValue>),
    /// Outline longhands (see [`crate::outline`]).
    Outline(Box<crate::outline::OutlineValue>),
    /// Multi-column and break longhands (see [`crate::multicol`]).
    Multicol(Box<crate::multicol::MulticolValue>),
    /// `container-type` / `container-name` (see [`crate::container`]).
    Container(Box<crate::container::ContainerValue>),
    /// Anchor positioning longhands (see [`crate::anchor`]).
    Anchor(Box<crate::anchor::AnchorValue>),
    /// Scroll snapping, `scroll-padding`, `scroll-margin`, `scroll-behavior`
    /// (see [`crate::scroll_snap`]).
    Scroll(Box<crate::scroll_snap::ScrollValue>),
    /// Scroll-driven animations (see [`crate::scroll_timeline`]).
    Timeline(Box<crate::scroll_timeline::TimelineValue>),
    /// Font features, variations, kerning, synthesis (see
    /// [`crate::font_features`]).
    FontFeature(Box<crate::font_features::FontFeatureValue>),
}

/// Specified `flex-basis`.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum FlexBasisSpec {
    Content,
    Size(SizeSpec),
}

/// A value containing `var()`, substituted at computed-value time.
#[derive(Debug, Clone, PartialEq)]
pub struct UnparsedValue {
    /// The shorthand it was written for, if any.
    pub shorthand: Option<ShorthandId>,
    /// The raw value.
    pub tokens: Vec<ComponentValue>,
}

/// The value of a longhand declaration.
#[derive(Debug, Clone, PartialEq)]
pub enum DeclaredValue {
    /// A parsed value.
    Value(SpecifiedValue),
    /// A CSS-wide keyword.
    CssWide(CssWide),
    /// Contains `var()`.
    Unparsed(Arc<UnparsedValue>),
}

/// The value of a custom property declaration.
#[derive(Debug, Clone, PartialEq)]
pub enum CustomValue {
    /// The token list (may be empty).
    Tokens(Arc<[ComponentValue]>),
    /// A CSS-wide keyword.
    CssWide(CssWide),
}

/// One declaration after parsing and shorthand expansion.
#[derive(Debug, Clone, PartialEq)]
pub enum PropertyDeclaration {
    /// A longhand.
    Longhand(LonghandId, DeclaredValue),
    /// A custom property (`--*`).
    Custom(Arc<str>, CustomValue),
}

/// A declaration with its importance.
#[derive(Debug, Clone, PartialEq)]
pub struct Declaration {
    /// The declaration.
    pub decl: PropertyDeclaration,
    /// `!important`.
    pub important: bool,
}

/// A parsed declaration block (in source order, shorthands expanded).
///
/// The declarations are those the block owns followed by those of its
/// shared parts: a `style` attribute's block is made of the parses of its
/// declarations one by one ([`DeclarationBlock::from_parts`]), shared with
/// the per-thread parse cache and the CSSOM's kept declarations, so that
/// building it after a change of one declaration copies no declaration.
/// Equality, `Debug` and iteration see the sequence, whatever its storage.
#[derive(Clone, Default)]
pub struct DeclarationBlock {
    /// Declarations of the block's own.
    own: Vec<Declaration>,
    /// Shared declaration lists, after `own`.
    parts: Vec<Arc<[Declaration]>>,
}

impl PartialEq for DeclarationBlock {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl std::fmt::Debug for DeclarationBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        struct List<'a>(&'a DeclarationBlock);
        impl std::fmt::Debug for List<'_> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_list().entries(self.0.iter()).finish()
            }
        }
        f.debug_struct("DeclarationBlock")
            .field("declarations", &List(self))
            .finish()
    }
}

impl DeclarationBlock {
    /// The block of `declarations`.
    pub fn new(declarations: Vec<Declaration>) -> Self {
        Self {
            own: declarations,
            parts: Vec::new(),
        }
    }

    /// The block of the declarations of `parts`, in order (shared, not
    /// copied).
    pub fn from_parts(parts: Vec<Arc<[Declaration]>>) -> Self {
        Self {
            own: Vec::new(),
            parts,
        }
    }

    /// The declarations, in order.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Declaration> + Clone + '_ {
        self.own
            .iter()
            .chain(self.parts.iter().flat_map(|p| p.iter()))
    }

    /// Calls `f` with each declaration from the last to the first (the
    /// cascade's order; a plain loop over each list).
    #[inline]
    pub(crate) fn for_each_rev<'a>(&'a self, mut f: impl FnMut(&'a Declaration)) {
        for p in self.parts.iter().rev() {
            for d in p.iter().rev() {
                f(d);
            }
        }
        for d in self.own.iter().rev() {
            f(d);
        }
    }

    /// How many declarations.
    pub fn len(&self) -> usize {
        self.own.len() + self.parts.iter().map(|p| p.len()).sum::<usize>()
    }

    /// Whether there is no declaration.
    pub fn is_empty(&self) -> bool {
        self.own.is_empty() && self.parts.iter().all(|p| p.is_empty())
    }

    /// The shared lists the block is made of, when it owns no declaration
    /// (`None` otherwise).
    pub(crate) fn parts(&self) -> Option<&[Arc<[Declaration]>]> {
        self.own.is_empty().then_some(&self.parts[..])
    }

    /// The declarations, owned (shared parts are copied into the block).
    pub fn declarations_mut(&mut self) -> &mut Vec<Declaration> {
        if !self.parts.is_empty() {
            let n = self.len();
            self.own.reserve_exact(n - self.own.len());
            for p in std::mem::take(&mut self.parts) {
                self.own.extend(p.iter().cloned());
            }
        }
        &mut self.own
    }

    /// The declarations, as a list of their own.
    pub fn into_declarations(mut self) -> Vec<Declaration> {
        self.declarations_mut();
        self.own
    }

    /// Parses `name: value` and appends the result (nothing if invalid).
    /// Returns whether the declaration was valid.
    pub fn push_parsed(&mut self, name: &str, value: &[ComponentValue], important: bool) -> bool {
        let decls = parse_property_declaration(name, value);
        let ok = !decls.is_empty();
        self.declarations_mut().extend(
            decls
                .into_iter()
                .map(|decl| Declaration { decl, important }),
        );
        ok
    }

    /// Parses a `style` attribute or other declaration-list text.
    ///
    /// Plain texts (no strings, comments, escapes, blocks or `@` rules)
    /// are parsed one declaration at a time, each kept in a per-thread
    /// cache: a script animating one property (`el.style.transform = …`)
    /// changes one declaration of the attribute, and the others are not
    /// parsed again. The result is the same as parsing the whole text.
    pub fn parse_style_attribute(text: &str) -> DeclarationBlock {
        if let Some(block) = parse_plain_declarations(text) {
            return block;
        }
        Self::parse_declaration_list(text)
    }

    /// [`DeclarationBlock::parse_style_attribute`] without the cache.
    pub(crate) fn parse_declaration_list(text: &str) -> DeclarationBlock {
        let items = rustomium_css_parser::parse_block_contents(text).output;
        let mut block = DeclarationBlock::default();
        for item in items {
            if let rustomium_css_parser::BlockItem::Declaration(d) = item {
                block.push_parsed(&d.name, &d.value, d.important);
            }
        }
        block
    }

    /// Whether the block has any important declaration.
    pub fn has_important(&self) -> bool {
        self.iter().any(|d| d.important)
    }
}

/// Most declarations in one generation of the cache of
/// [`parse_plain_declarations`].
const MAX_CACHED_DECLARATIONS: usize = 4096;

/// Parsed declarations by their text, in two generations: a full current
/// generation becomes the previous one, and a hit in the previous one
/// moves to the current one. Declarations a page writes on every frame
/// stay; one-off values (an animated angle) age out.
#[derive(Default)]
struct DeclarationCache {
    current: std::collections::HashMap<Box<str>, Arc<[Declaration]>>,
    previous: std::collections::HashMap<Box<str>, Arc<[Declaration]>>,
}

impl DeclarationCache {
    fn get(&mut self, text: &str) -> Option<Arc<[Declaration]>> {
        if let Some(d) = self.current.get(text) {
            return Some(d.clone());
        }
        let (k, d) = self.previous.remove_entry(text)?;
        self.insert(k, d.clone());
        Some(d)
    }

    fn insert(&mut self, text: Box<str>, declarations: Arc<[Declaration]>) {
        if self.current.len() >= MAX_CACHED_DECLARATIONS {
            self.previous = std::mem::take(&mut self.current);
        }
        self.current.insert(text, declarations);
    }
}

thread_local! {
    /// Parsed declarations by their text (see [`parse_plain_declarations`]).
    static DECLARATIONS: std::cell::RefCell<DeclarationCache> = Default::default();
}

/// Whether the declaration `text` is in the cache (for tests).
#[cfg(test)]
pub(crate) fn declaration_cached(text: &str) -> bool {
    DECLARATIONS.with(|cache| {
        let cache = cache.borrow();
        cache.current.contains_key(text) || cache.previous.contains_key(text)
    })
}

/// The declarations of one declaration `chunk` of a plain declaration
/// list (trimmed, without `;`), through the per-thread cache (see
/// [`parse_plain_declarations`]).
pub(crate) fn parse_plain_chunk(chunk: &str) -> Arc<[Declaration]> {
    DECLARATIONS.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(d) = cache.get(chunk) {
            return d;
        }
        let parsed: Arc<[Declaration]> = DeclarationBlock::parse_declaration_list(chunk)
            .into_declarations()
            .into();
        cache.insert(chunk.into(), parsed.clone());
        parsed
    })
}

/// Whether a declaration list is plain enough to be split at `;` (see
/// [`parse_plain_declarations`]).
pub(crate) fn plain(text: &str) -> bool {
    !text
        .bytes()
        .any(|b| matches!(b, b'"' | b'\'' | b'\\' | b'{' | b'}' | b'@' | b'<' | b'&'))
        && !text.contains("/*")
}

/// Parses a declaration list one declaration at a time (with the
/// per-thread cache), when the text is plain enough for splitting at
/// `;` to give the declarations the CSS syntax gives: no quotes, escapes,
/// comments, `{}` blocks or `@` rules; `;` inside parentheses or brackets
/// (functions, `url(…)`) does not split. `None` for other texts.
fn parse_plain_declarations(text: &str) -> Option<DeclarationBlock> {
    if !plain(text) {
        return None;
    }
    let mut parts = Vec::new();
    plain_chunks(text, |chunk| {
        let p = parse_plain_chunk(chunk);
        if !p.is_empty() {
            parts.push(p);
        }
    });
    Some(DeclarationBlock::from_parts(parts))
}

/// Calls `f` with each declaration of a plain declaration list (see
/// [`parse_plain_declarations`]), trimmed, empty ones left out: the text
/// split at `;` outside parentheses and brackets.
pub(crate) fn plain_chunks(text: &str, mut f: impl FnMut(&str)) {
    let mut add = |chunk: &str| {
        let chunk = chunk.trim_matches(|c: char| c.is_ascii_whitespace());
        if !chunk.is_empty() {
            f(chunk);
        }
    };
    // The open blocks (a closer of another kind is an ordinary token).
    let mut open: Vec<u8> = Vec::new();
    let mut start = 0;
    for (i, b) in text.bytes().enumerate() {
        match b {
            b'(' | b'[' => open.push(b),
            b')' if open.last() == Some(&b'(') => {
                open.pop();
            }
            b']' if open.last() == Some(&b'[') => {
                open.pop();
            }
            b';' if open.is_empty() => {
                add(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    add(&text[start..]);
}

macro_rules! shorthands {
    ($($id:ident = $name:literal;)*) => {
        /// A supported shorthand property.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[allow(missing_docs)]
        pub enum ShorthandId { $($id,)* }

        impl ShorthandId {
            /// All shorthands.
            pub const ALL: &'static [ShorthandId] = &[$(ShorthandId::$id,)*];

            /// The property name.
            pub fn name(self) -> &'static str {
                match self { $(ShorthandId::$id => $name,)* }
            }

            /// Looks up a (lowercase) shorthand name.
            pub fn from_name(name: &str) -> Option<ShorthandId> {
                match name { $($name => Some(ShorthandId::$id),)* _ => None }
            }
        }
    };
}

shorthands! {
    Margin = "margin";
    Padding = "padding";
    Inset = "inset";
    InsetBlock = "inset-block";
    InsetInline = "inset-inline";
    MarginBlock = "margin-block";
    MarginInline = "margin-inline";
    PaddingBlock = "padding-block";
    PaddingInline = "padding-inline";
    Border = "border";
    BorderTop = "border-top";
    BorderRight = "border-right";
    BorderBottom = "border-bottom";
    BorderLeft = "border-left";
    BorderBlock = "border-block";
    BorderInline = "border-inline";
    BorderBlockStart = "border-block-start";
    BorderBlockEnd = "border-block-end";
    BorderInlineStart = "border-inline-start";
    BorderInlineEnd = "border-inline-end";
    BorderWidth = "border-width";
    BorderStyle = "border-style";
    BorderColor = "border-color";
    BorderBlockWidth = "border-block-width";
    BorderBlockStyle = "border-block-style";
    BorderBlockColor = "border-block-color";
    BorderInlineWidth = "border-inline-width";
    BorderInlineStyle = "border-inline-style";
    BorderInlineColor = "border-inline-color";
    BorderRadius = "border-radius";
    Background = "background";
    BackgroundPosition = "background-position";
    Mask = "mask";
    Font = "font";
    FontVariant = "font-variant";
    FontSynthesis = "font-synthesis";
    WhiteSpace = "white-space";
    TextDecoration = "text-decoration";
    ListStyle = "list-style";
    Overflow = "overflow";
    OverscrollBehavior = "overscroll-behavior";
    ScrollPadding = "scroll-padding";
    ScrollPaddingBlock = "scroll-padding-block";
    ScrollPaddingInline = "scroll-padding-inline";
    ScrollMargin = "scroll-margin";
    ScrollMarginBlock = "scroll-margin-block";
    ScrollMarginInline = "scroll-margin-inline";
    TextWrap = "text-wrap";
    Flex = "flex";
    FlexFlow = "flex-flow";
    Gap = "gap";
    PlaceContent = "place-content";
    PlaceItems = "place-items";
    PlaceSelf = "place-self";
    GridTemplate = "grid-template";
    Grid = "grid";
    GridRow = "grid-row";
    GridColumn = "grid-column";
    GridArea = "grid-area";
    Marker = "marker";
    Animation = "animation";
    AnimationRange = "animation-range";
    ScrollTimeline = "scroll-timeline";
    ViewTimeline = "view-timeline";
    Transition = "transition";
    Outline = "outline";
    Columns = "columns";
    ColumnRule = "column-rule";
    WebkitTextStroke = "-webkit-text-stroke";
    PageBreakBefore = "page-break-before";
    PageBreakAfter = "page-break-after";
    PageBreakInside = "page-break-inside";
    Container = "container";
    PositionTry = "position-try";
    LineClamp = "line-clamp";
    WebkitLineClamp = "-webkit-line-clamp";
    All = "all";
}

impl ShorthandId {
    /// The longhands this shorthand sets.
    pub fn longhands(self) -> Vec<LonghandId> {
        use ShorthandId as S;
        match self {
            S::Margin => MARGIN.to_vec(),
            S::Padding => PADDING.to_vec(),
            S::Inset => INSET.to_vec(),
            S::InsetBlock => vec![L::InsetBlockStart, L::InsetBlockEnd],
            S::InsetInline => vec![L::InsetInlineStart, L::InsetInlineEnd],
            S::MarginBlock => vec![L::MarginBlockStart, L::MarginBlockEnd],
            S::MarginInline => vec![L::MarginInlineStart, L::MarginInlineEnd],
            S::PaddingBlock => vec![L::PaddingBlockStart, L::PaddingBlockEnd],
            S::PaddingInline => vec![L::PaddingInlineStart, L::PaddingInlineEnd],
            S::Border => [BORDER_WIDTH, BORDER_STYLE, BORDER_COLOR].concat(),
            S::BorderTop => vec![L::BorderTopWidth, L::BorderTopStyle, L::BorderTopColor],
            S::BorderRight => vec![
                L::BorderRightWidth,
                L::BorderRightStyle,
                L::BorderRightColor,
            ],
            S::BorderBottom => vec![
                L::BorderBottomWidth,
                L::BorderBottomStyle,
                L::BorderBottomColor,
            ],
            S::BorderLeft => vec![L::BorderLeftWidth, L::BorderLeftStyle, L::BorderLeftColor],
            S::BorderBlockStart => vec![
                L::BorderBlockStartWidth,
                L::BorderBlockStartStyle,
                L::BorderBlockStartColor,
            ],
            S::BorderBlockEnd => vec![
                L::BorderBlockEndWidth,
                L::BorderBlockEndStyle,
                L::BorderBlockEndColor,
            ],
            S::BorderInlineStart => vec![
                L::BorderInlineStartWidth,
                L::BorderInlineStartStyle,
                L::BorderInlineStartColor,
            ],
            S::BorderInlineEnd => vec![
                L::BorderInlineEndWidth,
                L::BorderInlineEndStyle,
                L::BorderInlineEndColor,
            ],
            S::BorderBlock => [
                S::BorderBlockStart.longhands(),
                S::BorderBlockEnd.longhands(),
            ]
            .concat(),
            S::BorderInline => [
                S::BorderInlineStart.longhands(),
                S::BorderInlineEnd.longhands(),
            ]
            .concat(),
            S::BorderWidth => BORDER_WIDTH.to_vec(),
            S::BorderStyle => BORDER_STYLE.to_vec(),
            S::BorderColor => BORDER_COLOR.to_vec(),
            S::BorderBlockWidth => vec![L::BorderBlockStartWidth, L::BorderBlockEndWidth],
            S::BorderBlockStyle => vec![L::BorderBlockStartStyle, L::BorderBlockEndStyle],
            S::BorderBlockColor => vec![L::BorderBlockStartColor, L::BorderBlockEndColor],
            S::BorderInlineWidth => vec![L::BorderInlineStartWidth, L::BorderInlineEndWidth],
            S::BorderInlineStyle => vec![L::BorderInlineStartStyle, L::BorderInlineEndStyle],
            S::BorderInlineColor => vec![L::BorderInlineStartColor, L::BorderInlineEndColor],
            S::BorderRadius => vec![
                L::BorderTopLeftRadius,
                L::BorderTopRightRadius,
                L::BorderBottomRightRadius,
                L::BorderBottomLeftRadius,
            ],
            S::Background => crate::background::BACKGROUND_LONGHANDS.to_vec(),
            S::BackgroundPosition => vec![L::BackgroundPositionX, L::BackgroundPositionY],
            S::Mask => crate::background::MASK_LONGHANDS.to_vec(),
            S::Font => [
                L::FontStyle,
                L::FontWeight,
                L::FontStretch,
                L::FontSize,
                L::LineHeight,
                L::FontFamily,
            ]
            .into_iter()
            .chain(crate::font_features::FONT_RESET_LONGHANDS.iter().copied())
            .collect(),
            S::FontVariant => crate::font_features::VARIANT_LONGHANDS.to_vec(),
            S::FontSynthesis => crate::font_features::SYNTHESIS_LONGHANDS.to_vec(),
            S::WhiteSpace => vec![L::WhiteSpaceCollapse, L::TextWrapMode],
            S::TextDecoration => vec![
                L::TextDecorationLine,
                L::TextDecorationStyle,
                L::TextDecorationColor,
            ],
            S::ListStyle => vec![L::ListStyleType, L::ListStylePosition, L::ListStyleImage],
            S::Overflow => vec![L::OverflowX, L::OverflowY],
            S::OverscrollBehavior => vec![L::OverscrollBehaviorX, L::OverscrollBehaviorY],
            S::ScrollPadding => SCROLL_PADDING.to_vec(),
            S::ScrollMargin => SCROLL_MARGIN.to_vec(),
            S::ScrollPaddingBlock => vec![L::ScrollPaddingBlockStart, L::ScrollPaddingBlockEnd],
            S::ScrollPaddingInline => vec![L::ScrollPaddingInlineStart, L::ScrollPaddingInlineEnd],
            S::ScrollMarginBlock => vec![L::ScrollMarginBlockStart, L::ScrollMarginBlockEnd],
            S::ScrollMarginInline => vec![L::ScrollMarginInlineStart, L::ScrollMarginInlineEnd],
            S::TextWrap => vec![L::TextWrapMode],
            S::Flex => vec![L::FlexGrow, L::FlexShrink, L::FlexBasis],
            S::FlexFlow => vec![L::FlexDirection, L::FlexWrap],
            S::Gap => vec![L::RowGap, L::ColumnGap],
            S::PlaceContent => vec![L::AlignContent, L::JustifyContent],
            S::PlaceItems => vec![L::AlignItems, L::JustifyItems],
            S::PlaceSelf => vec![L::AlignSelf, L::JustifySelf],
            S::GridTemplate => vec![
                L::GridTemplateRows,
                L::GridTemplateColumns,
                L::GridTemplateAreas,
            ],
            S::Grid => vec![
                L::GridTemplateRows,
                L::GridTemplateColumns,
                L::GridTemplateAreas,
                L::GridAutoFlow,
                L::GridAutoRows,
                L::GridAutoColumns,
            ],
            S::GridRow => vec![L::GridRowStart, L::GridRowEnd],
            S::GridColumn => vec![L::GridColumnStart, L::GridColumnEnd],
            S::GridArea => vec![
                L::GridRowStart,
                L::GridColumnStart,
                L::GridRowEnd,
                L::GridColumnEnd,
            ],
            S::Marker => vec![L::MarkerStart, L::MarkerMid, L::MarkerEnd],
            S::Animation => crate::animation::ANIMATION_LONGHANDS.to_vec(),
            S::AnimationRange | S::ScrollTimeline | S::ViewTimeline => {
                crate::scroll_timeline::longhands(self)
                    .unwrap_or_default()
                    .to_vec()
            }
            S::Transition => crate::animation::TRANSITION_LONGHANDS.to_vec(),
            S::Outline => crate::outline::OUTLINE_LONGHANDS.to_vec(),
            S::Columns => crate::multicol::COLUMNS_LONGHANDS.to_vec(),
            S::ColumnRule => crate::multicol::COLUMN_RULE_LONGHANDS.to_vec(),
            S::WebkitTextStroke => vec![L::WebkitTextStrokeWidth, L::WebkitTextStrokeColor],
            S::PageBreakBefore => vec![L::BreakBefore],
            S::PageBreakAfter => vec![L::BreakAfter],
            S::PageBreakInside => vec![L::BreakInside],
            S::Container => crate::container::CONTAINER_LONGHANDS.to_vec(),
            S::PositionTry => crate::anchor::POSITION_TRY_LONGHANDS.to_vec(),
            S::LineClamp | S::WebkitLineClamp => crate::truncation::LINE_CLAMP_LONGHANDS.to_vec(),
            S::All => LonghandId::ALL
                .iter()
                .copied()
                .filter(|l| *l != L::Direction && !l.is_logical())
                .collect(),
        }
    }
}

macro_rules! aliases {
    ($($($from:literal)|+ => $to:literal,)*) => {
        /// Legacy aliases and widely used prefixed names.
        pub(crate) fn alias(name: &str) -> &str {
            match name {
                $($($from)|+ => $to,)*
                other => other,
            }
        }

        /// The names [`alias`] maps.
        const ALIASES: &[&str] = &[$($($from,)+)*];
    };
}

aliases! {
    "-webkit-box-sizing" | "-moz-box-sizing" => "box-sizing",
    "-webkit-appearance" | "-moz-appearance" => "appearance",
    "-webkit-user-select" | "-moz-user-select" | "-ms-user-select" => "user-select",
    "-webkit-text-decoration" => "text-decoration",
    "-webkit-text-decoration-line" => "text-decoration-line",
    "-webkit-text-decoration-color" => "text-decoration-color",
    "-webkit-text-decoration-style" => "text-decoration-style",
    "-webkit-border-radius" => "border-radius",
    "-webkit-opacity" => "opacity",
    "-webkit-backdrop-filter" => "backdrop-filter",
    "-webkit-hyphens" | "-ms-hyphens" => "hyphens",
    "grid-gap" => "gap",
    "grid-row-gap" => "row-gap",
    "grid-column-gap" => "column-gap",
    "-webkit-transform" | "-ms-transform" | "-moz-transform" => "transform",
    "-webkit-transform-origin" | "-ms-transform-origin" | "-moz-transform-origin" => "transform-origin",
    "-webkit-justify-self" => "justify-self",
    "-webkit-justify-items" => "justify-items",
    "-webkit-flex" => "flex",
    "-webkit-flex-direction" => "flex-direction",
    "-webkit-flex-wrap" => "flex-wrap",
    "-webkit-flex-flow" => "flex-flow",
    "-webkit-flex-grow" => "flex-grow",
    "-webkit-flex-shrink" => "flex-shrink",
    "-webkit-flex-basis" => "flex-basis",
    "-webkit-order" => "order",
    "-webkit-justify-content" => "justify-content",
    "-webkit-align-items" => "align-items",
    "-webkit-align-self" => "align-self",
    "-webkit-align-content" => "align-content",
    "word-wrap" => "overflow-wrap",
    "-webkit-mask" => "mask",
    "-webkit-mask-image" => "mask-image",
    "-webkit-mask-position" => "mask-position",
    "-webkit-mask-size" => "mask-size",
    "-webkit-mask-repeat" => "mask-repeat",
    "-webkit-mask-origin" => "mask-origin",
    "-webkit-mask-clip" => "mask-clip",
    "-webkit-mask-composite" => "mask-composite",
    "-webkit-mask-mode" => "mask-mode",
    "-webkit-box-shadow" | "-moz-box-shadow" => "box-shadow",
    "-webkit-background-clip" => "background-clip",
    "-webkit-background-size" => "background-size",
    "-webkit-background-origin" => "background-origin",
    "-webkit-box-decoration-break" => "box-decoration-break",
    "-webkit-animation" | "-moz-animation" => "animation",
    "-webkit-animation-name" => "animation-name",
    "-webkit-animation-duration" => "animation-duration",
    "-webkit-animation-timing-function" => "animation-timing-function",
    "-webkit-animation-delay" => "animation-delay",
    "-webkit-animation-iteration-count" => "animation-iteration-count",
    "-webkit-animation-direction" => "animation-direction",
    "-webkit-animation-fill-mode" => "animation-fill-mode",
    "-webkit-animation-play-state" => "animation-play-state",
    "-webkit-transition" | "-moz-transition" | "-o-transition" => "transition",
    "-webkit-transition-property" => "transition-property",
    "-webkit-transition-duration" => "transition-duration",
    "-webkit-transition-timing-function" => "transition-timing-function",
    "-webkit-transition-delay" => "transition-delay",
}

/// Every property name the parser accepts (longhands, shorthands and
/// their legacy aliases), sorted; custom properties aside. This is the
/// property list of `CSS.supports()` and of `CSSStyleDeclaration`'s
/// attributes.
pub fn property_names() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = LonghandId::ALL
        .iter()
        .map(|l| l.name())
        .chain(ShorthandId::ALL.iter().map(|s| s.name()))
        .chain(ALIASES.iter().copied())
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// Whether `name` is a property we support (for `@supports`).
pub fn is_supported_property(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("--")
        || LonghandId::from_name(alias(&lower)).is_some()
        || ShorthandId::from_name(alias(&lower)).is_some()
}

/// Whether `name: value` would be a valid declaration (for `@supports`).
pub fn is_supported_declaration(name: &str, value: &[ComponentValue]) -> bool {
    !parse_property_declaration(name, value).is_empty()
}

fn is_curly(v: &ComponentValue) -> bool {
    matches!(v, ComponentValue::Block(b) if b.kind == rustomium_css_parser::BlockKind::Curly)
}

/// Whether `{}`-blocks in a standard property's value (or a `var()`
/// fallback) stand alone: a block is valid only as the whole value
/// (css-syntax-3, "consume a declaration"; css-variables-2 §3), so
/// `{ } var(--x)`, `{ a } b` and `var(--x {--y})` are invalid.
fn blocks_allowed(value: &[ComponentValue]) -> bool {
    let mut parts = value.iter().filter(|v| !v.is_whitespace());
    let whole_block = parts.next().is_some_and(is_curly) && parts.next().is_none();
    let mut stack: Vec<(&[ComponentValue], bool)> = vec![(value, whole_block)];
    while let Some((values, whole)) = stack.pop() {
        for v in values {
            match v {
                ComponentValue::Block(b) if b.kind == rustomium_css_parser::BlockKind::Curly => {
                    if !whole {
                        return false;
                    }
                    stack.push((&b.contents, false));
                }
                ComponentValue::Block(b) => stack.push((&b.contents, false)),
                ComponentValue::Function(f)
                    if ["var", "env", "attr"]
                        .iter()
                        .any(|n| f.name.eq_ignore_ascii_case(n)) =>
                {
                    // `var( <custom-property-name> [, <declaration-value>? ]? )` (and
                    // `env()`, `attr()`):
                    // the fallback follows the same rule as a whole value.
                    let comma = f
                        .arguments
                        .iter()
                        .position(|a| matches!(a.token(), Some(Token::Comma)));
                    let (name, fallback) = match comma {
                        Some(i) => (&f.arguments[..i], &f.arguments[i + 1..]),
                        None => (&f.arguments[..], &[][..]),
                    };
                    if name.iter().any(is_curly) {
                        return false;
                    }
                    let mut p = fallback.iter().filter(|v| !v.is_whitespace());
                    let whole = p.next().is_some_and(is_curly) && p.next().is_none();
                    stack.push((fallback, whole));
                }
                ComponentValue::Function(f) => stack.push((&f.arguments, false)),
                ComponentValue::Token(..) => {}
            }
        }
    }
    true
}

/// Parses one declaration into longhand/custom declarations; empty if invalid.
pub fn parse_property_declaration(
    name: &str,
    value: &[ComponentValue],
) -> Vec<PropertyDeclaration> {
    if name.starts_with("--") {
        // `<declaration-value>?`: unmatched closing brackets, bad strings
        // and URLs, and a top-level `;` or `!` make the declaration
        // invalid (css-variables-1 §2).
        if !crate::stylesheet::is_declaration_value(value) {
            return Vec::new();
        }
        let mut input = Input::new(value);
        let v = match input.ident().and_then(CssWide::from_ident) {
            Some(k) if input.is_exhausted() => CustomValue::CssWide(k),
            _ => CustomValue::Tokens(value.into()),
        };
        return vec![PropertyDeclaration::Custom(name.into(), v)];
    }
    if !blocks_allowed(value) {
        return Vec::new();
    }
    let lower = name.to_ascii_lowercase();
    let lower = alias(&lower);
    let longhand = LonghandId::from_name(lower);
    let shorthand = if longhand.is_none() {
        ShorthandId::from_name(lower)
    } else {
        None
    };
    if longhand.is_none() && shorthand.is_none() {
        return Vec::new();
    }
    let ids: Vec<LonghandId> = match (longhand, shorthand) {
        (Some(l), _) => vec![l],
        (None, Some(s)) => s.longhands(),
        (None, None) => return Vec::new(),
    };
    // CSS-wide keyword alone.
    let mut input = Input::new(value);
    if let Some(k) = input.ident().and_then(CssWide::from_ident)
        && input.is_exhausted()
    {
        return ids
            .into_iter()
            .map(|id| PropertyDeclaration::Longhand(id, DeclaredValue::CssWide(k)))
            .collect();
    }
    if value.iter().all(ComponentValue::is_whitespace) {
        return Vec::new();
    }
    if contains_var(value) {
        if shorthand == Some(ShorthandId::All) {
            return Vec::new();
        }
        let unparsed = Arc::new(UnparsedValue {
            shorthand,
            tokens: value.to_vec(),
        });
        return ids
            .into_iter()
            .map(|id| PropertyDeclaration::Longhand(id, DeclaredValue::Unparsed(unparsed.clone())))
            .collect();
    }
    let parsed = match (longhand, shorthand) {
        (Some(l), _) => parse_longhand_value(l, value).map(|v| vec![(l, v)]),
        (None, Some(s)) => parse_shorthand(s, value),
        _ => None,
    };
    parsed
        .unwrap_or_default()
        .into_iter()
        .map(|(id, v)| PropertyDeclaration::Longhand(id, DeclaredValue::Value(v)))
        .collect()
}

/// Parses a complete longhand value.
pub fn parse_longhand_value(id: LonghandId, value: &[ComponentValue]) -> Option<SpecifiedValue> {
    if crate::anchor::is_anchor_longhand(id) {
        return crate::anchor::parse_longhand(id, value)
            .map(|v| SpecifiedValue::Anchor(Box::new(v)));
    }
    if crate::container::is_container_longhand(id) {
        return crate::container::parse_longhand(id, value)
            .map(|v| SpecifiedValue::Container(Box::new(v)));
    }
    if crate::truncation::is_truncation_longhand(id) {
        return crate::truncation::parse_longhand(id, value).map(SpecifiedValue::Ui);
    }
    if crate::scroll_snap::is_scroll_longhand(id) {
        return crate::scroll_snap::parse_longhand(id, value)
            .map(|v| SpecifiedValue::Scroll(Box::new(v)));
    }
    if crate::scroll_timeline::is_timeline_longhand(id) {
        return crate::scroll_timeline::parse_longhand(id, value)
            .map(crate::scroll_timeline::value);
    }
    if crate::compositing::is_compositing_longhand(id) {
        return crate::compositing::parse_longhand(id, value).map(crate::compositing::value);
    }
    if crate::font_features::is_font_feature_longhand(id) {
        return crate::font_features::parse_longhand(id, value)
            .map(|v| SpecifiedValue::FontFeature(Box::new(v)));
    }
    if crate::outline::is_outline_longhand(id) {
        return crate::outline::parse_longhand(id, value)
            .map(|v| SpecifiedValue::Outline(Box::new(v)));
    }
    if crate::multicol::is_multicol_longhand(id) {
        return crate::multicol::parse_longhand(id, value)
            .map(|v| SpecifiedValue::Multicol(Box::new(v)));
    }
    if crate::animation::is_animation_longhand(id) {
        return crate::animation::parse_longhand(id, value)
            .map(|v| SpecifiedValue::Animation(Box::new(v)));
    }
    if is_background_longhand(id) {
        return crate::background::parse_longhand(id, value)
            .map(|v| SpecifiedValue::Background(Box::new(v)));
    }
    if crate::grid::is_grid_longhand(id) {
        let mut input = Input::new(value);
        return crate::grid::parse_longhand(id, &mut input)
            .map(|v| SpecifiedValue::Grid(Box::new(v)));
    }
    if crate::transform::is_transform_longhand(id) {
        let mut input = Input::new(value);
        return crate::transform::parse_longhand(id, &mut input).map(crate::transform::value);
    }
    if crate::svg::is_svg_longhand(id) {
        let mut input = Input::new(value);
        let v = crate::svg::parse_longhand(id, &mut input)?;
        return input.is_exhausted().then(|| crate::svg::value(v));
    }
    let mut input = Input::new(value);
    let v = parse_longhand(id, &mut input)?;
    input.is_exhausted().then_some(v)
}

/// Whether `id` is parsed by [`crate::background`] (comma-separated lists).
fn is_background_longhand(id: LonghandId) -> bool {
    matches!(
        id,
        L::BackgroundImage
            | L::BackgroundPositionX
            | L::BackgroundPositionY
            | L::BackgroundSize
            | L::BackgroundRepeat
            | L::BackgroundAttachment
            | L::BackgroundOrigin
            | L::BackgroundClip
            | L::MaskImage
            | L::MaskPosition
            | L::MaskSize
            | L::MaskRepeat
            | L::MaskOrigin
            | L::MaskClip
            | L::MaskMode
            | L::MaskComposite
            | L::BoxShadow
            | L::Cursor
            | L::ImageRendering
            | L::ListStyleImage
            | L::TextShadow
            | L::BoxDecorationBreak
    )
}

/// `auto | contain | none` (CSS Overscroll Behavior 1).
fn parse_overscroll_behavior(input: &mut Input<'_>) -> Option<OverscrollBehavior> {
    keyword(
        input,
        &[
            ("auto", OverscrollBehavior::Auto),
            ("contain", OverscrollBehavior::Contain),
            ("none", OverscrollBehavior::None),
        ],
    )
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

fn parse_lp_auto_in(input: &mut Input<'_>, mode: AnchorMode) -> Option<LPAuto> {
    if input.expect_ident("auto") {
        return Some(LPAuto::Auto);
    }
    parse_length_percentage_in(input, mode).map(LPAuto::LP)
}

fn parse_size(input: &mut Input<'_>) -> Option<SizeSpec> {
    parse_size_in(input, AnchorMode::NONE)
}

fn parse_size_in(input: &mut Input<'_>, mode: AnchorMode) -> Option<SizeSpec> {
    let kw = input.try_parse(|i| {
        Some(match i.ident()?.to_ascii_lowercase().as_str() {
            "auto" => SizeSpec::Auto,
            "stretch" | "-webkit-fill-available" | "-moz-available" => SizeSpec::Stretch,
            "min-content" | "-webkit-min-content" => SizeSpec::MinContent,
            "max-content" | "-webkit-max-content" => SizeSpec::MaxContent,
            "fit-content" | "-moz-fit-content" | "-webkit-fit-content" => SizeSpec::FitContent,
            _ => return None,
        })
    });
    if let Some(k) = kw {
        return Some(k);
    }
    if input
        .try_parse(|i| {
            i.function()
                .filter(|f| f.name.eq_ignore_ascii_case("fit-content"))
        })
        .is_some()
    {
        // `fit-content(<lp>)` is approximated as `fit-content`.
        return Some(SizeSpec::FitContent);
    }
    parse_non_negative_lp_in(input, mode).map(SizeSpec::LP)
}

fn parse_max_size_in(input: &mut Input<'_>, mode: AnchorMode) -> Option<MaxSizeSpec> {
    if input.expect_ident("none") {
        return Some(MaxSizeSpec::None);
    }
    match parse_size_in(input, mode)? {
        // `auto` is not valid for max-* (nor, here, `stretch`).
        SizeSpec::Auto | SizeSpec::Stretch => None,
        SizeSpec::LP(lp) => Some(MaxSizeSpec::LP(lp)),
        SizeSpec::MinContent => Some(MaxSizeSpec::MinContent),
        SizeSpec::MaxContent => Some(MaxSizeSpec::MaxContent),
        SizeSpec::FitContent => Some(MaxSizeSpec::FitContent),
    }
}

fn parse_line_width(input: &mut Input<'_>) -> Option<LineWidth> {
    if let Some(k) = keyword(input, &[("thin", 0u8), ("medium", 1), ("thick", 2)]) {
        return Some(match k {
            0 => LineWidth::Thin,
            1 => LineWidth::Medium,
            _ => LineWidth::Thick,
        });
    }
    input.try_parse(|i| {
        parse_length(i)
            .filter(|l| !l.is_negative())
            .map(LineWidth::Length)
    })
}

fn parse_border_style(input: &mut Input<'_>) -> Option<BorderStyle> {
    keyword(
        input,
        &[
            ("none", BorderStyle::None),
            ("hidden", BorderStyle::Hidden),
            ("dotted", BorderStyle::Dotted),
            ("dashed", BorderStyle::Dashed),
            ("solid", BorderStyle::Solid),
            ("double", BorderStyle::Double),
            ("groove", BorderStyle::Groove),
            ("ridge", BorderStyle::Ridge),
            ("inset", BorderStyle::Inset),
            ("outset", BorderStyle::Outset),
        ],
    )
}

fn parse_overflow(input: &mut Input<'_>) -> Option<Overflow> {
    keyword(
        input,
        &[
            ("visible", Overflow::Visible),
            ("hidden", Overflow::Hidden),
            ("clip", Overflow::Clip),
            ("scroll", Overflow::Scroll),
            ("auto", Overflow::Auto),
            ("overlay", Overflow::Auto),
        ],
    )
}

/// Parses `display`.
///
/// <https://www.w3.org/TR/css-display-3/#the-display-properties>
fn parse_display(input: &mut Input<'_>) -> Option<Display> {
    use DisplayInside as I;
    use DisplayOutside as O;
    let n = |outside, inside, list_item| Display::Normal {
        outside,
        inside,
        list_item,
    };
    let first = input.ident()?.to_ascii_lowercase();
    let single = match first.as_str() {
        "none" => Some(Display::None),
        "contents" => Some(Display::Contents),
        "inline-block" => Some(n(O::Inline, I::FlowRoot, false)),
        "inline-table" => Some(n(O::Inline, I::Table, false)),
        "inline-flex" | "-webkit-inline-flex" => Some(n(O::Inline, I::Flex, false)),
        "-webkit-inline-box" => Some(n(O::Inline, I::WebkitBox, false)),
        "inline-grid" => Some(n(O::Inline, I::Grid, false)),
        "-webkit-flex" => Some(n(O::Block, I::Flex, false)),
        "-webkit-box" => Some(n(O::Block, I::WebkitBox, false)),
        "table-row-group" => Some(Display::Internal(DisplayInternal::TableRowGroup)),
        "table-header-group" => Some(Display::Internal(DisplayInternal::TableHeaderGroup)),
        "table-footer-group" => Some(Display::Internal(DisplayInternal::TableFooterGroup)),
        "table-row" => Some(Display::Internal(DisplayInternal::TableRow)),
        "table-cell" => Some(Display::Internal(DisplayInternal::TableCell)),
        "table-column-group" => Some(Display::Internal(DisplayInternal::TableColumnGroup)),
        "table-column" => Some(Display::Internal(DisplayInternal::TableColumn)),
        "table-caption" => Some(Display::Internal(DisplayInternal::TableCaption)),
        // Ruby internal boxes are not in the contract: lay them out inline.
        "ruby-base" | "ruby-text" | "ruby-base-container" | "ruby-text-container" => {
            Some(Display::INLINE)
        }
        _ => None,
    };
    if let Some(d) = single {
        return Some(d);
    }
    // Multi-keyword: [outside] [inside] [list-item], any order.
    let mut outside = None;
    let mut inside = None;
    let mut list_item = false;
    let mut apply = |kw: &str| -> bool {
        match kw {
            "block" if outside.is_none() => outside = Some(O::Block),
            "inline" if outside.is_none() => outside = Some(O::Inline),
            "run-in" if outside.is_none() => outside = Some(O::Block),
            "flow" if inside.is_none() => inside = Some(I::Flow),
            "flow-root" if inside.is_none() => inside = Some(I::FlowRoot),
            "table" if inside.is_none() => inside = Some(I::Table),
            "flex" if inside.is_none() => inside = Some(I::Flex),
            "grid" if inside.is_none() => inside = Some(I::Grid),
            "ruby" if inside.is_none() => inside = Some(I::Ruby),
            "list-item" if !list_item => list_item = true,
            _ => return false,
        }
        true
    };
    if !apply(&first) {
        return None;
    }
    for _ in 0..2 {
        let Some(kw) = input.try_parse(|i| i.ident().map(str::to_ascii_lowercase)) else {
            break;
        };
        if !apply(&kw) {
            return None;
        }
    }
    if list_item && !matches!(inside, None | Some(I::Flow) | Some(I::FlowRoot)) {
        return None;
    }
    let inside_v = inside.unwrap_or(I::Flow);
    let outside_v = outside.unwrap_or(match inside_v {
        I::Ruby => O::Inline,
        _ => O::Block,
    });
    Some(n(outside_v, inside_v, list_item))
}

fn parse_font_family(input: &mut Input<'_>) -> Option<Arc<[FontFamily]>> {
    let mut families = Vec::new();
    let rest = input.rest();
    for part in split_commas(rest) {
        let mut i = Input::new(part);
        if let Some(s) = i.string() {
            if !i.is_exhausted() {
                return None;
            }
            families.push(FontFamily::Named(s.into()));
            continue;
        }
        let mut words = Vec::new();
        while let Some(w) = i.ident() {
            words.push(w);
        }
        if words.is_empty() || !i.is_exhausted() {
            return None;
        }
        if words.len() == 1 {
            let generic = match words[0].to_ascii_lowercase().as_str() {
                "serif" => Some(GenericFamily::Serif),
                "sans-serif" => Some(GenericFamily::SansSerif),
                "monospace" => Some(GenericFamily::Monospace),
                "cursive" => Some(GenericFamily::Cursive),
                "fantasy" => Some(GenericFamily::Fantasy),
                "system-ui" | "-apple-system" | "blinkmacsystemfont" => {
                    Some(GenericFamily::SystemUi)
                }
                "ui-monospace" => Some(GenericFamily::UiMonospace),
                "ui-sans-serif" => Some(GenericFamily::SansSerif),
                "ui-serif" => Some(GenericFamily::Serif),
                "ui-rounded" => Some(GenericFamily::SansSerif),
                "emoji" => Some(GenericFamily::Emoji),
                "math" => Some(GenericFamily::Math),
                "initial" | "inherit" | "unset" | "default" | "revert" | "revert-layer" => {
                    return None;
                }
                _ => None,
            };
            if let Some(g) = generic {
                families.push(FontFamily::Generic(g));
                continue;
            }
        }
        families.push(FontFamily::Named(words.join(" ").into()));
    }
    // Consume everything.
    while input.next().is_some() {}
    (!families.is_empty()).then(|| families.into())
}

fn parse_font_size(input: &mut Input<'_>) -> Option<FontSizeSpec> {
    let kw = keyword(
        input,
        &[
            ("xx-small", 3.0 / 5.0),
            ("x-small", 3.0 / 4.0),
            ("small", 8.0 / 9.0),
            ("medium", 1.0),
            ("large", 6.0 / 5.0),
            ("x-large", 3.0 / 2.0),
            ("xx-large", 2.0),
            ("xxx-large", 3.0),
            ("-webkit-xxx-large", 3.0),
            ("math", 1.0),
        ],
    );
    if let Some(f) = kw {
        return Some(FontSizeSpec::Keyword(f));
    }
    if input.expect_ident("smaller") {
        return Some(FontSizeSpec::Smaller);
    }
    if input.expect_ident("larger") {
        return Some(FontSizeSpec::Larger);
    }
    parse_non_negative_lp(input).map(FontSizeSpec::LP)
}

fn parse_font_weight(input: &mut Input<'_>) -> Option<FontWeightSpec> {
    if let Some(k) = keyword(
        input,
        &[
            ("normal", FontWeightSpec::Absolute(400.0)),
            ("bold", FontWeightSpec::Absolute(700.0)),
            ("bolder", FontWeightSpec::Bolder),
            ("lighter", FontWeightSpec::Lighter),
        ],
    ) {
        return Some(k);
    }
    input.try_parse(|i| {
        let n = parse_number(i)?;
        (1.0..=1000.0)
            .contains(&n)
            .then_some(FontWeightSpec::Absolute(n))
    })
}

fn parse_font_style(input: &mut Input<'_>) -> Option<FontStyle> {
    if input.expect_ident("normal") {
        return Some(FontStyle::Normal);
    }
    if input.expect_ident("italic") {
        return Some(FontStyle::Italic);
    }
    if input.expect_ident("oblique") {
        let angle = input
            .try_parse(|i| parse_angle(i, true))
            .filter(|a| (-90.0..=90.0).contains(a))
            .unwrap_or(14.0);
        return Some(FontStyle::Oblique(angle));
    }
    None
}

fn parse_font_stretch(input: &mut Input<'_>) -> Option<f32> {
    if let Some(k) = keyword(
        input,
        &[
            ("normal", 100.0),
            ("ultra-condensed", 50.0),
            ("extra-condensed", 62.5),
            ("condensed", 75.0),
            ("semi-condensed", 87.5),
            ("semi-expanded", 112.5),
            ("expanded", 125.0),
            ("extra-expanded", 150.0),
            ("ultra-expanded", 200.0),
        ],
    ) {
        return Some(k);
    }
    input.try_parse(|i| parse_percentage(i).filter(|p| *p >= 0.0))
}

fn parse_line_height(input: &mut Input<'_>) -> Option<LineHeightSpec> {
    if input.expect_ident("normal") {
        return Some(LineHeightSpec::Normal);
    }
    if let Some(n) = input.try_parse(|i| parse_number(i).filter(|n| *n >= 0.0)) {
        return Some(LineHeightSpec::Number(n));
    }
    parse_non_negative_lp(input).map(LineHeightSpec::LP)
}

fn parse_spacing(input: &mut Input<'_>) -> Option<Option<SpecifiedLP>> {
    if input.expect_ident("normal") {
        return Some(None);
    }
    parse_length_percentage(input).map(Some)
}

fn parse_text_decoration_line(input: &mut Input<'_>) -> Option<TextDecorationLine> {
    if input.expect_ident("none") {
        return Some(TextDecorationLine::default());
    }
    let mut line = TextDecorationLine::default();
    let mut any = false;
    loop {
        let r = input.try_parse(|i| {
            let id = i.ident()?.to_ascii_lowercase();
            match id.as_str() {
                "underline" if !line.underline => line.underline = true,
                "overline" if !line.overline => line.overline = true,
                "line-through" if !line.line_through => line.line_through = true,
                "blink" => {}
                _ => return None,
            }
            Some(())
        });
        if r.is_none() {
            break;
        }
        any = true;
    }
    any.then_some(line)
}

fn parse_text_decoration_style(input: &mut Input<'_>) -> Option<TextDecorationStyle> {
    keyword(
        input,
        &[
            ("solid", TextDecorationStyle::Solid),
            ("double", TextDecorationStyle::Double),
            ("dotted", TextDecorationStyle::Dotted),
            ("dashed", TextDecorationStyle::Dashed),
            ("wavy", TextDecorationStyle::Wavy),
        ],
    )
}

/// Parses `symbols(<symbols-type>? [<string> | <image>]+)` (images are
/// not supported).
fn parse_symbols(input: &mut Input<'_>) -> Option<ListStyleType> {
    use crate::computed::{CounterSymbols, SymbolsType};
    let f = input.function()?;
    if !f.name.eq_ignore_ascii_case("symbols") {
        return None;
    }
    let mut a = Input::new(&f.arguments);
    let kind = a
        .try_parse(|a| {
            Some(match a.ident()?.to_ascii_lowercase().as_str() {
                "cyclic" => SymbolsType::Cyclic,
                "numeric" => SymbolsType::Numeric,
                "alphabetic" => SymbolsType::Alphabetic,
                "symbolic" => SymbolsType::Symbolic,
                "fixed" => SymbolsType::Fixed,
                _ => return None,
            })
        })
        .unwrap_or(SymbolsType::Symbolic);
    let mut symbols = Vec::new();
    while !a.is_exhausted() {
        symbols.push(Arc::<str>::from(a.string()?));
    }
    let min = match kind {
        SymbolsType::Numeric | SymbolsType::Alphabetic => 2,
        _ => 1,
    };
    (symbols.len() >= min)
        .then(|| ListStyleType::Symbols(Arc::new(CounterSymbols { kind, symbols })))
}

fn parse_list_style_type(input: &mut Input<'_>) -> Option<ListStyleType> {
    if let Some(s) = input.string() {
        return Some(ListStyleType::String(s.into()));
    }
    if let Some(s) = input.try_parse(parse_symbols) {
        return Some(s);
    }
    let id = input.ident()?.to_ascii_lowercase();
    Some(match id.as_str() {
        "none" => ListStyleType::None,
        "disc" => ListStyleType::Disc,
        "circle" => ListStyleType::Circle,
        "square" => ListStyleType::Square,
        "decimal" => ListStyleType::Decimal,
        "decimal-leading-zero" => ListStyleType::DecimalLeadingZero,
        "lower-alpha" | "lower-latin" => ListStyleType::LowerAlpha,
        "upper-alpha" | "upper-latin" => ListStyleType::UpperAlpha,
        "lower-roman" => ListStyleType::LowerRoman,
        "upper-roman" => ListStyleType::UpperRoman,
        "lower-greek" => ListStyleType::LowerGreek,
        "disclosure-open" => ListStyleType::String("\u{25BE} ".into()),
        "disclosure-closed" => ListStyleType::String("\u{25B8} ".into()),
        // Other counter styles: numeric ones fall back to decimal, the rest to disc.
        "arabic-indic"
        | "armenian"
        | "upper-armenian"
        | "lower-armenian"
        | "bengali"
        | "cambodian"
        | "khmer"
        | "cjk-decimal"
        | "devanagari"
        | "georgian"
        | "gujarati"
        | "gurmukhi"
        | "hebrew"
        | "kannada"
        | "lao"
        | "malayalam"
        | "mongolian"
        | "myanmar"
        | "oriya"
        | "persian"
        | "tamil"
        | "telugu"
        | "thai"
        | "tibetan"
        | "cjk-earthly-branch"
        | "cjk-heavenly-stem"
        | "hiragana"
        | "hiragana-iroha"
        | "katakana"
        | "katakana-iroha"
        | "japanese-informal"
        | "japanese-formal"
        | "korean-hangul-formal"
        | "korean-hanja-informal"
        | "korean-hanja-formal"
        | "simp-chinese-informal"
        | "simp-chinese-formal"
        | "trad-chinese-informal"
        | "trad-chinese-formal"
        | "ethiopic-numeric"
        | "cjk-ideographic" => ListStyleType::Decimal,
        "inherit" | "initial" | "unset" | "default" | "revert" | "revert-layer" => return None,
        _ => ListStyleType::Disc,
    })
}

/// Parses `counter(<counter-name>, <counter-style>?)` or
/// `counters(<counter-name>, <string>, <counter-style>?)`.
fn parse_counter_function(f: &rustomium_css_parser::Function) -> Option<ContentItemSpec> {
    let counters = f.name.eq_ignore_ascii_case("counters");
    let args = split_commas(&f.arguments);
    let want = if counters { 2..=3 } else { 1..=2 };
    if !want.contains(&args.len()) {
        return None;
    }
    let mut a = Input::new(args[0]);
    let name = a.ident()?;
    if !a.is_exhausted() || name.eq_ignore_ascii_case("none") {
        return None;
    }
    let separator = if counters {
        let mut a = Input::new(args[1]);
        let s = a.string()?;
        if !a.is_exhausted() {
            return None;
        }
        Some(Arc::<str>::from(s))
    } else {
        None
    };
    let style = match args.get(if counters { 2 } else { 1 }) {
        Some(arg) => {
            let mut a = Input::new(arg);
            // A <counter-style>: a name (not a string), not `none`, or
            // `symbols()`.
            if a.string().is_some() || a.ident().is_some_and(|n| n.eq_ignore_ascii_case("none")) {
                return None;
            }
            let mut a = Input::new(arg);
            let style = parse_list_style_type(&mut a)?;
            if !a.is_exhausted() {
                return None;
            }
            style
        }
        None => ListStyleType::Decimal,
    };
    Some(match separator {
        Some(sep) => ContentItemSpec::Counters(name.into(), sep, style),
        None => ContentItemSpec::Counter(name.into(), style),
    })
}

fn parse_content(input: &mut Input<'_>) -> Option<ContentSpec> {
    if input.expect_ident("normal") {
        return Some(ContentSpec::Normal);
    }
    if input.expect_ident("none") {
        return Some(ContentSpec::None);
    }
    let mut items = Vec::new();
    loop {
        if input.is_exhausted() {
            break;
        }
        if input.delim('/') {
            // Alternative text: parsed and ignored.
            while input.next().is_some() {}
            break;
        }
        let v = input.next()?;
        let item = match v {
            ComponentValue::Token(Token::String(s), _) => {
                ContentItemSpec::String(s.as_ref().into())
            }
            ComponentValue::Token(Token::Ident(s), _) => match s.to_ascii_lowercase().as_str() {
                "open-quote" => ContentItemSpec::OpenQuote,
                "close-quote" => ContentItemSpec::CloseQuote,
                "no-open-quote" => ContentItemSpec::NoOpenQuote,
                "no-close-quote" => ContentItemSpec::NoCloseQuote,
                _ => return None,
            },
            ComponentValue::Function(f) => match f.name.to_ascii_lowercase().as_str() {
                "attr" => {
                    let mut a = Input::new(&f.arguments);
                    let name = a.ident()?;
                    ContentItemSpec::Attr(name.into())
                }
                "counter" | "counters" => parse_counter_function(f)?,
                // Images in `content` are not supported: render nothing.
                "url" | "image-set" | "linear-gradient" | "-webkit-image-set" => {
                    ContentItemSpec::String("".into())
                }
                _ => return None,
            },
            ComponentValue::Token(Token::Url(_), _) => ContentItemSpec::String("".into()),
            _ => return None,
        };
        items.push(item);
    }
    (!items.is_empty()).then_some(ContentSpec::Items(items))
}

fn parse_vertical_align(input: &mut Input<'_>) -> Option<VerticalAlignSpec> {
    if let Some(k) = keyword(
        input,
        &[
            ("baseline", VerticalAlign::Baseline),
            ("sub", VerticalAlign::Sub),
            ("super", VerticalAlign::Super),
            ("text-top", VerticalAlign::TextTop),
            ("text-bottom", VerticalAlign::TextBottom),
            ("middle", VerticalAlign::Middle),
            ("top", VerticalAlign::Top),
            ("bottom", VerticalAlign::Bottom),
        ],
    ) {
        return Some(VerticalAlignSpec::Keyword(k));
    }
    parse_length_percentage(input).map(VerticalAlignSpec::LP)
}

fn parse_radius(input: &mut Input<'_>) -> Option<SpecifiedValue> {
    let h = parse_non_negative_lp(input)?;
    let v = input
        .try_parse(parse_non_negative_lp)
        .unwrap_or_else(|| h.clone());
    Some(SpecifiedValue::Radius(h, v))
}

fn parse_longhand(id: LonghandId, input: &mut Input<'_>) -> Option<SpecifiedValue> {
    use SpecifiedValue as V;
    Some(match id {
        L::Display => V::Display(parse_display(input)?),
        L::Position => V::Position(keyword(
            input,
            &[
                ("static", Position::Static),
                ("relative", Position::Relative),
                ("absolute", Position::Absolute),
                ("fixed", Position::Fixed),
                ("sticky", Position::Sticky),
                ("-webkit-sticky", Position::Sticky),
            ],
        )?),
        L::Float => V::Float(keyword(
            input,
            &[
                ("none", FloatSpec::None),
                ("left", FloatSpec::Left),
                ("right", FloatSpec::Right),
                ("inline-start", FloatSpec::InlineStart),
                ("inline-end", FloatSpec::InlineEnd),
            ],
        )?),
        L::Clear => V::Clear(keyword(
            input,
            &[
                ("none", ClearSpec::None),
                ("left", ClearSpec::Left),
                ("right", ClearSpec::Right),
                ("both", ClearSpec::Both),
                ("inline-start", ClearSpec::InlineStart),
                ("inline-end", ClearSpec::InlineEnd),
            ],
        )?),
        L::BoxSizing => V::BoxSizing(keyword(
            input,
            &[
                ("content-box", BoxSizing::ContentBox),
                ("border-box", BoxSizing::BorderBox),
            ],
        )?),
        L::OverflowX | L::OverflowY => V::Overflow(parse_overflow(input)?),
        L::OverscrollBehaviorX
        | L::OverscrollBehaviorY
        | L::OverscrollBehaviorInline
        | L::OverscrollBehaviorBlock => V::Overscroll(parse_overscroll_behavior(input)?),
        L::Top
        | L::Right
        | L::Bottom
        | L::Left
        | L::InsetBlockStart
        | L::InsetBlockEnd
        | L::InsetInlineStart
        | L::InsetInlineEnd => V::LPAuto(parse_lp_auto_in(input, AnchorMode::INSET)?),
        L::MarginTop
        | L::MarginRight
        | L::MarginBottom
        | L::MarginLeft
        | L::MarginBlockStart
        | L::MarginBlockEnd
        | L::MarginInlineStart
        | L::MarginInlineEnd => V::LPAuto(parse_lp_auto_in(input, AnchorMode::SIZE)?),
        L::ZIndex => {
            if input.expect_ident("auto") {
                V::ZIndex(None)
            } else {
                V::ZIndex(Some(parse_integer(input)?))
            }
        }
        L::Width
        | L::Height
        | L::MinWidth
        | L::MinHeight
        | L::InlineSize
        | L::BlockSize
        | L::MinInlineSize
        | L::MinBlockSize => V::Size(parse_size_in(input, AnchorMode::SIZE)?),
        L::MaxWidth | L::MaxHeight | L::MaxInlineSize | L::MaxBlockSize => {
            V::MaxSize(parse_max_size_in(input, AnchorMode::SIZE)?)
        }
        L::PaddingTop
        | L::PaddingRight
        | L::PaddingBottom
        | L::PaddingLeft
        | L::PaddingBlockStart
        | L::PaddingBlockEnd
        | L::PaddingInlineStart
        | L::PaddingInlineEnd => V::LP(parse_non_negative_lp(input)?),
        L::BorderTopWidth
        | L::BorderRightWidth
        | L::BorderBottomWidth
        | L::BorderLeftWidth
        | L::BorderBlockStartWidth
        | L::BorderBlockEndWidth
        | L::BorderInlineStartWidth
        | L::BorderInlineEndWidth => V::LineWidth(parse_line_width(input)?),
        L::BorderTopStyle
        | L::BorderRightStyle
        | L::BorderBottomStyle
        | L::BorderLeftStyle
        | L::BorderBlockStartStyle
        | L::BorderBlockEndStyle
        | L::BorderInlineStartStyle
        | L::BorderInlineEndStyle => V::BorderStyle(parse_border_style(input)?),
        L::BorderTopColor
        | L::BorderRightColor
        | L::BorderBottomColor
        | L::BorderLeftColor
        | L::BorderBlockStartColor
        | L::BorderBlockEndColor
        | L::BorderInlineStartColor
        | L::BorderInlineEndColor
        | L::BackgroundColor
        | L::TextDecorationColor
        | L::WebkitTextStrokeColor
        | L::Color => V::Color(parse_color(input)?),
        L::WebkitTextStrokeWidth => V::LineWidth(parse_line_width(input)?),
        L::BorderTopLeftRadius
        | L::BorderTopRightRadius
        | L::BorderBottomRightRadius
        | L::BorderBottomLeftRadius => parse_radius(input)?,
        L::VerticalAlign => V::VerticalAlign(parse_vertical_align(input)?),
        L::Opacity => {
            let v = input
                .try_parse(parse_number)
                .or_else(|| input.try_parse(parse_percentage).map(|p| p / 100.0))?;
            V::Opacity(v.clamp(0.0, 1.0))
        }
        L::Zoom => {
            let v = if input.expect_ident("normal") {
                1.0
            } else {
                input
                    .try_parse(parse_number)
                    .or_else(|| input.try_parse(parse_percentage).map(|p| p / 100.0))
                    .filter(|v| *v >= 0.0)?
            };
            V::Zoom(if v == 0.0 || !v.is_finite() { 1.0 } else { v })
        }
        L::TextDecorationLine => V::TextDecorationLine(parse_text_decoration_line(input)?),
        L::TextDecorationStyle => V::TextDecorationStyle(parse_text_decoration_style(input)?),
        L::Content => V::Content(parse_content(input)?),
        L::FontFamily => V::FontFamily(parse_font_family(input)?),
        L::FontSize => V::FontSize(parse_font_size(input)?),
        L::FontWeight => V::FontWeight(parse_font_weight(input)?),
        L::FontStyle => V::FontStyle(parse_font_style(input)?),
        L::FontStretch => V::FontStretch(parse_font_stretch(input)?),
        L::LineHeight => V::LineHeight(parse_line_height(input)?),
        L::TextAlign => V::TextAlign(keyword(
            input,
            &[
                ("start", TextAlignSpec::Start),
                ("end", TextAlignSpec::End),
                ("left", TextAlignSpec::Left),
                ("right", TextAlignSpec::Right),
                ("center", TextAlignSpec::Center),
                ("justify", TextAlignSpec::Justify),
                ("justify-all", TextAlignSpec::Justify),
                ("match-parent", TextAlignSpec::MatchParent),
                ("-webkit-match-parent", TextAlignSpec::MatchParent),
                ("-internal-th-center", TextAlignSpec::ThCenter),
                ("-webkit-center", TextAlignSpec::Center),
                ("-moz-center", TextAlignSpec::Center),
                ("-webkit-left", TextAlignSpec::Left),
                ("-webkit-right", TextAlignSpec::Right),
            ],
        )?),
        L::TextIndent => {
            let lp = parse_length_percentage(input)?;
            // `hanging` / `each-line` are accepted and ignored.
            while input.expect_ident("hanging") || input.expect_ident("each-line") {}
            V::LP(lp)
        }
        L::Direction => V::Direction(keyword(
            input,
            &[("ltr", Direction::Ltr), ("rtl", Direction::Rtl)],
        )?),
        L::WritingMode => {
            use crate::computed::WritingMode as W;
            V::WritingMode(keyword(
                input,
                &[
                    ("horizontal-tb", W::HorizontalTb),
                    ("vertical-rl", W::VerticalRl),
                    ("vertical-lr", W::VerticalLr),
                    ("sideways-rl", W::SidewaysRl),
                    ("sideways-lr", W::SidewaysLr),
                    // SVG 1.1 values (CSS Writing Modes 4 §3.2).
                    ("lr", W::HorizontalTb),
                    ("lr-tb", W::HorizontalTb),
                    ("rl", W::HorizontalTb),
                    ("rl-tb", W::HorizontalTb),
                    ("tb", W::VerticalRl),
                    ("tb-rl", W::VerticalRl),
                ],
            )?)
        }
        L::TextOrientation => {
            use crate::computed::TextOrientation as T;
            V::TextOrientation(keyword(
                input,
                &[
                    ("mixed", T::Mixed),
                    ("upright", T::Upright),
                    ("sideways", T::Sideways),
                    ("sideways-right", T::Sideways),
                ],
            )?)
        }
        L::TextCombineUpright => {
            use crate::computed::TextCombineUpright as T;
            V::TextCombineUpright(keyword(input, &[("none", T::None), ("all", T::All)])?)
        }
        L::WhiteSpaceCollapse => V::WhiteSpaceCollapse(keyword(
            input,
            &[
                ("collapse", WhiteSpaceCollapse::Collapse),
                ("preserve", WhiteSpaceCollapse::Preserve),
                ("preserve-breaks", WhiteSpaceCollapse::PreserveBreaks),
                ("preserve-spaces", WhiteSpaceCollapse::PreserveSpaces),
                ("break-spaces", WhiteSpaceCollapse::BreakSpaces),
            ],
        )?),
        L::TextWrapMode => V::TextWrapMode(keyword(
            input,
            &[
                ("wrap", TextWrapMode::Wrap),
                ("nowrap", TextWrapMode::Nowrap),
            ],
        )?),
        L::TextTransform => {
            let t = keyword(
                input,
                &[
                    ("none", TextTransform::None),
                    ("uppercase", TextTransform::Uppercase),
                    ("lowercase", TextTransform::Lowercase),
                    ("capitalize", TextTransform::Capitalize),
                ],
            );
            // `full-width` / `full-size-kana` are accepted and ignored.
            let mut extra = false;
            while input.expect_ident("full-width") || input.expect_ident("full-size-kana") {
                extra = true;
            }
            match (t, extra) {
                (Some(t), _) => V::TextTransform(t),
                (None, true) => V::TextTransform(TextTransform::None),
                (None, false) => return None,
            }
        }
        L::LetterSpacing | L::WordSpacing => V::Spacing(parse_spacing(input)?),
        L::Visibility => V::Visibility(keyword(
            input,
            &[
                ("visible", Visibility::Visible),
                ("hidden", Visibility::Hidden),
                ("collapse", Visibility::Collapse),
            ],
        )?),
        L::ListStyleType => V::ListStyleType(parse_list_style_type(input)?),
        L::OverflowWrap => V::OverflowWrap(keyword(
            input,
            &[
                ("normal", OverflowWrap::Normal),
                ("break-word", OverflowWrap::BreakWord),
                ("anywhere", OverflowWrap::Anywhere),
            ],
        )?),
        L::ListStylePosition => V::ListStylePosition(keyword(
            input,
            &[
                ("outside", ListStylePosition::Outside),
                ("inside", ListStylePosition::Inside),
            ],
        )?),
        L::FlexDirection => V::FlexDirection(parse_flex_direction(input)?),
        L::FlexWrap => V::FlexWrap(parse_flex_wrap(input)?),
        L::FlexGrow | L::FlexShrink => {
            V::Number(input.try_parse(|i| parse_number(i).filter(|n| *n >= 0.0))?)
        }
        L::FlexBasis => V::FlexBasis(parse_flex_basis(input)?),
        L::Order => V::Integer(parse_integer(input)?),
        L::JustifyContent => V::Alignment(parse_alignment(input, AlignProp::JustifyContent)?),
        L::AlignContent => V::Alignment(parse_alignment(input, AlignProp::AlignContent)?),
        L::AlignItems => V::Alignment(parse_alignment(input, AlignProp::AlignItems)?),
        L::AlignSelf => V::Alignment(parse_alignment(input, AlignProp::AlignSelf)?),
        L::JustifyItems => V::Alignment(parse_alignment(input, AlignProp::JustifyItems)?),
        L::JustifySelf => V::Alignment(parse_alignment(input, AlignProp::JustifySelf)?),
        L::WebkitBoxAlign => V::Alignment(Alignment::new(keyword(
            input,
            &[
                ("start", AlignKeyword::FlexStart),
                ("end", AlignKeyword::FlexEnd),
                ("center", AlignKeyword::Center),
                ("baseline", AlignKeyword::Baseline),
                ("stretch", AlignKeyword::Stretch),
            ],
        )?)),
        L::GridTemplateRows
        | L::GridTemplateColumns
        | L::GridTemplateAreas
        | L::GridAutoRows
        | L::GridAutoColumns
        | L::GridAutoFlow
        | L::GridRowStart
        | L::GridRowEnd
        | L::GridColumnStart
        | L::GridColumnEnd => {
            let v = crate::grid::parse_longhand(id, &mut Input::new(input.rest()))?;
            while input.next_raw().is_some() {}
            V::Grid(Box::new(v))
        }
        L::Transform
        | L::TransformOrigin
        | L::TransformBox
        | L::Translate
        | L::Rotate
        | L::Scale
        | L::AspectRatio
        | L::ObjectFit
        | L::ObjectPosition
        | L::Clip => {
            let v = crate::transform::parse_longhand(id, &mut Input::new(input.rest()))?;
            while input.next_raw().is_some() {}
            crate::transform::value(v)
        }
        L::RowGap | L::ColumnGap => V::Gap(parse_gap(input)?),
        L::TableLayout => V::TableLayout(keyword(
            input,
            &[("auto", TableLayout::Auto), ("fixed", TableLayout::Fixed)],
        )?),
        L::BorderCollapse => V::BorderCollapse(keyword(
            input,
            &[
                ("separate", BorderCollapse::Separate),
                ("collapse", BorderCollapse::Collapse),
            ],
        )?),
        L::BorderSpacing => {
            let h = input.try_parse(|i| parse_length(i).filter(|l| !l.is_negative()))?;
            let v = input
                .try_parse(|i| parse_length(i).filter(|l| !l.is_negative()))
                .unwrap_or_else(|| h.clone());
            V::BorderSpacing(h, v)
        }
        L::CaptionSide => V::CaptionSide(keyword(
            input,
            &[
                ("top", CaptionSide::Top),
                ("bottom", CaptionSide::Bottom),
                ("block-start", CaptionSide::Top),
                ("block-end", CaptionSide::Bottom),
            ],
        )?),
        L::EmptyCells => V::EmptyCells(keyword(
            input,
            &[("show", EmptyCells::Show), ("hide", EmptyCells::Hide)],
        )?),
        L::Appearance => V::Ui(crate::ui::parse_appearance(input)?),
        L::AccentColor | L::CaretColor => V::Ui(crate::ui::parse_auto_color(input)?),
        L::ColorScheme => V::Ui(crate::ui::parse_color_scheme(input)?),
        L::ScrollbarWidth => V::Ui(crate::ui::parse_scrollbar_width(input)?),
        L::ScrollbarColor => V::Ui(crate::ui::parse_scrollbar_color(input)?),
        L::Hyphens => V::Ui(crate::ui::parse_hyphens(input)?),
        L::WordBreak => V::Ui(crate::ui::parse_word_break(input)?),
        L::LineBreak => V::Ui(crate::ui::parse_line_break(input)?),
        L::WrapInside => V::Ui(crate::ui::parse_wrap_inside(input)?),
        L::Contain => V::Ui(crate::ui::parse_contain(input)?),
        L::ContentVisibility => V::Ui(crate::ui::parse_content_visibility(input)?),
        L::CounterReset => V::Counters(crate::counters::parse_counters(
            input,
            crate::counters::CounterProperty::Reset,
        )?),
        L::CounterIncrement => V::Counters(crate::counters::parse_counters(
            input,
            crate::counters::CounterProperty::Increment,
        )?),
        L::CounterSet => V::Counters(crate::counters::parse_counters(
            input,
            crate::counters::CounterProperty::Set,
        )?),
        L::UserSelect => V::Ui(crate::ui::parse_user_select(input)?),
        L::TouchAction => V::Ui(crate::ui::parse_touch_action(input)?),
        L::ScrollbarGutter => V::Ui(crate::ui::parse_scrollbar_gutter(input)?),
        L::FieldSizing => V::Ui(crate::ui::parse_field_sizing(input)?),
        L::PointerEvents => V::Ui(crate::ui::parse_pointer_events(input)?),
        L::BackgroundImage
        | L::BackgroundPositionX
        | L::BackgroundPositionY
        | L::BackgroundSize
        | L::BackgroundRepeat
        | L::BackgroundAttachment
        | L::BackgroundOrigin
        | L::BackgroundClip
        | L::MaskImage
        | L::MaskPosition
        | L::MaskSize
        | L::MaskRepeat
        | L::MaskOrigin
        | L::MaskClip
        | L::MaskMode
        | L::MaskComposite
        | L::BoxShadow
        | L::Cursor
        | L::ImageRendering
        | L::ListStyleImage
        | L::TextShadow
        | L::BoxDecorationBreak => {
            // These take the rest of the value (comma-separated lists).
            let v = crate::background::parse_longhand(id, input.rest())?;
            while input.next_raw().is_some() {}
            V::Background(Box::new(v))
        }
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
        | L::D => crate::svg::value(crate::svg::parse_longhand(id, input)?),
        L::MixBlendMode
        | L::Isolation
        | L::BackgroundBlendMode
        | L::BackdropFilter
        | L::WillChange
        | L::ViewTransitionName => {
            let v = crate::compositing::parse_longhand(id, input.rest())?;
            while input.next_raw().is_some() {}
            crate::compositing::value(v)
        }
        L::AnimationName
        | L::AnimationDuration
        | L::AnimationTimingFunction
        | L::AnimationDelay
        | L::AnimationIterationCount
        | L::AnimationDirection
        | L::AnimationFillMode
        | L::AnimationPlayState
        | L::AnimationComposition
        | L::TransitionProperty
        | L::TransitionDuration
        | L::TransitionTimingFunction
        | L::TransitionDelay
        | L::TransitionBehavior => {
            let v = crate::animation::parse_longhand(id, input.rest())?;
            while input.next_raw().is_some() {}
            V::Animation(Box::new(v))
        }
        L::AnimationTimeline
        | L::AnimationRangeStart
        | L::AnimationRangeEnd
        | L::ScrollTimelineName
        | L::ScrollTimelineAxis
        | L::ViewTimelineName
        | L::ViewTimelineAxis
        | L::ViewTimelineInset
        | L::TimelineScope => {
            let v = crate::scroll_timeline::parse_longhand(id, input.rest())?;
            while input.next_raw().is_some() {}
            crate::scroll_timeline::value(v)
        }
        L::ScrollBehavior
        | L::ScrollSnapType
        | L::ScrollSnapAlign
        | L::ScrollSnapStop
        | L::ScrollPaddingTop
        | L::ScrollPaddingRight
        | L::ScrollPaddingBottom
        | L::ScrollPaddingLeft
        | L::ScrollPaddingBlockStart
        | L::ScrollPaddingBlockEnd
        | L::ScrollPaddingInlineStart
        | L::ScrollPaddingInlineEnd
        | L::ScrollMarginTop
        | L::ScrollMarginRight
        | L::ScrollMarginBottom
        | L::ScrollMarginLeft
        | L::ScrollMarginBlockStart
        | L::ScrollMarginBlockEnd
        | L::ScrollMarginInlineStart
        | L::ScrollMarginInlineEnd => {
            let v = crate::scroll_snap::parse_longhand(id, input.rest())?;
            while input.next_raw().is_some() {}
            V::Scroll(Box::new(v))
        }
        L::FontFeatureSettings
        | L::FontVariationSettings
        | L::FontVariantLigatures
        | L::FontVariantCaps
        | L::FontVariantAlternates
        | L::FontVariantNumeric
        | L::FontVariantEastAsian
        | L::FontVariantPosition
        | L::FontVariantEmoji
        | L::FontKerning
        | L::FontOpticalSizing
        | L::FontSynthesisWeight
        | L::FontSynthesisStyle
        | L::FontSynthesisSmallCaps
        | L::FontSynthesisPosition
        | L::FontLanguageOverride => {
            let v = crate::font_features::parse_longhand(id, input.rest())?;
            while input.next_raw().is_some() {}
            V::FontFeature(Box::new(v))
        }
        L::OutlineStyle | L::OutlineWidth | L::OutlineColor | L::OutlineOffset => {
            let v = crate::outline::parse_longhand(id, input.rest())?;
            while input.next_raw().is_some() {}
            V::Outline(Box::new(v))
        }
        L::ColumnCount
        | L::ColumnWidth
        | L::ColumnHeight
        | L::ColumnRuleStyle
        | L::ColumnRuleWidth
        | L::ColumnRuleColor
        | L::ColumnSpan
        | L::ColumnFill
        | L::BreakBefore
        | L::BreakAfter
        | L::BreakInside
        | L::Orphans
        | L::Widows => {
            let v = crate::multicol::parse_longhand(id, input.rest())?;
            while input.next_raw().is_some() {}
            V::Multicol(Box::new(v))
        }
        L::ContainerType | L::ContainerName => {
            let v = crate::container::parse_longhand(id, input.rest())?;
            while input.next_raw().is_some() {}
            V::Container(Box::new(v))
        }
        L::AnchorName
        | L::AnchorScope
        | L::PositionAnchor
        | L::PositionArea
        | L::PositionTryFallbacks
        | L::PositionTryOrder
        | L::PositionVisibility => {
            let v = crate::anchor::parse_longhand(id, input.rest())?;
            while input.next_raw().is_some() {}
            V::Anchor(Box::new(v))
        }
        L::TextOverflow | L::MaxLines | L::BlockEllipsis | L::Continue | L::WebkitBoxOrient => {
            let v = crate::truncation::parse_longhand(id, input.rest())?;
            while input.next_raw().is_some() {}
            V::Ui(v)
        }
    })
}

fn parse_flex_direction(input: &mut Input<'_>) -> Option<FlexDirection> {
    keyword(
        input,
        &[
            ("row", FlexDirection::Row),
            ("row-reverse", FlexDirection::RowReverse),
            ("column", FlexDirection::Column),
            ("column-reverse", FlexDirection::ColumnReverse),
        ],
    )
}

fn parse_flex_wrap(input: &mut Input<'_>) -> Option<FlexWrap> {
    keyword(
        input,
        &[
            ("nowrap", FlexWrap::Nowrap),
            ("wrap", FlexWrap::Wrap),
            ("wrap-reverse", FlexWrap::WrapReverse),
        ],
    )
}

/// `content | <'width'>`.
///
/// <https://www.w3.org/TR/css-flexbox-1/#flex-basis-property>
fn parse_flex_basis(input: &mut Input<'_>) -> Option<FlexBasisSpec> {
    if input.expect_ident("content") {
        return Some(FlexBasisSpec::Content);
    }
    input.try_parse(parse_size).map(FlexBasisSpec::Size)
}

/// `normal | <length-percentage>` (`row-gap` / `column-gap`).
///
/// <https://www.w3.org/TR/css-align-3/#column-row-gap>
fn parse_gap(input: &mut Input<'_>) -> Option<Option<SpecifiedLP>> {
    if input.expect_ident("normal") {
        return Some(None);
    }
    parse_non_negative_lp(input).map(Some)
}

/// Which alignment property is being parsed (each accepts a different grammar).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AlignProp {
    JustifyContent,
    AlignContent,
    AlignItems,
    AlignSelf,
    JustifyItems,
    JustifySelf,
}

/// Parses the CSS Box Alignment grammars of `justify-content`,
/// `align-content`, `align-items` and `align-self`.
///
/// <https://www.w3.org/TR/css-align-3/#propdef-justify-content>
fn parse_alignment(input: &mut Input<'_>, prop: AlignProp) -> Option<Alignment> {
    use AlignKeyword as K;
    let content = matches!(prop, AlignProp::JustifyContent | AlignProp::AlignContent);
    let justify = matches!(
        prop,
        AlignProp::JustifyContent | AlignProp::JustifyItems | AlignProp::JustifySelf
    );
    let first = input.try_parse(|i| i.ident().map(str::to_ascii_lowercase))?;
    let simple = |k: K| Some(Alignment::new(k));
    if prop == AlignProp::JustifyItems {
        // `legacy && [ left | right | center ]?`: the alignment part applies.
        // <https://www.w3.org/TR/css-align-3/#valdef-justify-items-legacy>
        let side = |s: &str| match s {
            "left" => Some(K::Left),
            "right" => Some(K::Right),
            "center" => Some(K::Center),
            _ => None,
        };
        if first == "legacy" {
            let k = input
                .try_parse(|i| {
                    i.ident()
                        .map(str::to_ascii_lowercase)
                        .and_then(|s| side(&s))
                })
                .unwrap_or(K::Normal);
            return simple(k);
        }
        if let Some(k) = side(&first)
            && input.expect_ident("legacy")
        {
            return simple(k);
        }
    }
    match first.as_str() {
        "normal" => return simple(K::Normal),
        "auto" if matches!(prop, AlignProp::AlignSelf | AlignProp::JustifySelf) => {
            return simple(K::Auto);
        }
        "stretch" => return simple(K::Stretch),
        // <https://drafts.csswg.org/css-anchor-position-1/#anchor-center>
        "anchor-center" if matches!(prop, AlignProp::AlignSelf | AlignProp::JustifySelf) => {
            return simple(K::AnchorCenter);
        }
        "baseline" if prop != AlignProp::JustifyContent => return simple(K::Baseline),
        "first" | "last" if prop != AlignProp::JustifyContent => {
            if !input.expect_ident("baseline") {
                return None;
            }
            return simple(if first == "last" {
                K::LastBaseline
            } else {
                K::Baseline
            });
        }
        "space-between" if content => return simple(K::SpaceBetween),
        "space-around" if content => return simple(K::SpaceAround),
        "space-evenly" if content => return simple(K::SpaceEvenly),
        _ => {}
    }
    let (overflow, kw) = match first.as_str() {
        "safe" | "unsafe" => {
            let o = if first == "safe" {
                OverflowPosition::Safe
            } else {
                OverflowPosition::Unsafe
            };
            (o, input.ident()?.to_ascii_lowercase())
        }
        _ => (OverflowPosition::Default, first),
    };
    let keyword = match kw.as_str() {
        "center" => K::Center,
        "start" => K::Start,
        "end" => K::End,
        "flex-start" => K::FlexStart,
        "flex-end" => K::FlexEnd,
        "self-start" if !content => K::SelfStart,
        "self-end" if !content => K::SelfEnd,
        "left" if justify => K::Left,
        "right" if justify => K::Right,
        _ => return None,
    };
    Some(Alignment { keyword, overflow })
}

type Parsed = Vec<(LonghandId, SpecifiedValue)>;

/// `<a> [<b> [<c> [<d>]]]` box shorthands (top, right, bottom, left).
fn four<T: Clone>(
    input: &mut Input<'_>,
    mut parse: impl FnMut(&mut Input<'_>) -> Option<T>,
) -> Option<[T; 4]> {
    let mut v = Vec::new();
    while v.len() < 4 {
        match input.try_parse(&mut parse) {
            Some(x) => v.push(x),
            None => break,
        }
    }
    if !input.is_exhausted() {
        return None;
    }
    Some(match v.len() {
        1 => [v[0].clone(), v[0].clone(), v[0].clone(), v[0].clone()],
        2 => [v[0].clone(), v[1].clone(), v[0].clone(), v[1].clone()],
        3 => [v[0].clone(), v[1].clone(), v[2].clone(), v[1].clone()],
        4 => [v[0].clone(), v[1].clone(), v[2].clone(), v[3].clone()],
        _ => return None,
    })
}

/// `<a> [<b>]` logical pair shorthands (start, end).
fn two<T: Clone>(
    input: &mut Input<'_>,
    mut parse: impl FnMut(&mut Input<'_>) -> Option<T>,
) -> Option<[T; 2]> {
    let a = input.try_parse(&mut parse)?;
    let b = input.try_parse(&mut parse).unwrap_or_else(|| a.clone());
    input.is_exhausted().then_some([a, b])
}

/// `<line-width> || <line-style> || <color>`.
fn parse_border_side(input: &mut Input<'_>) -> Option<(LineWidth, BorderStyle, SpecifiedColor)> {
    let mut width = None;
    let mut style = None;
    let mut color = None;
    loop {
        if width.is_none()
            && let Some(w) = input.try_parse(parse_line_width)
        {
            width = Some(w);
            continue;
        }
        if style.is_none()
            && let Some(s) = input.try_parse(parse_border_style)
        {
            style = Some(s);
            continue;
        }
        if color.is_none()
            && let Some(c) = input.try_parse(parse_color)
        {
            color = Some(c);
            continue;
        }
        break;
    }
    if width.is_none() && style.is_none() && color.is_none() {
        return None;
    }
    if !input.is_exhausted() {
        return None;
    }
    Some((
        width.unwrap_or(LineWidth::Medium),
        style.unwrap_or(BorderStyle::None),
        color.unwrap_or(SpecifiedColor::CurrentColor),
    ))
}

fn side_values(ids: &[LonghandId], (w, s, c): (LineWidth, BorderStyle, SpecifiedColor)) -> Parsed {
    // ids are [width, style, color] repeated.
    ids.chunks(3)
        .flat_map(|ch| {
            vec![
                (ch[0], SpecifiedValue::LineWidth(w.clone())),
                (ch[1], SpecifiedValue::BorderStyle(s)),
                (ch[2], SpecifiedValue::Color(c.clone())),
            ]
        })
        .collect()
}

fn parse_font_shorthand(input: &mut Input<'_>) -> Option<Parsed> {
    use SpecifiedValue as V;
    // System fonts.
    if let Some(sys) = keyword(
        input,
        &[
            ("caption", ()),
            ("icon", ()),
            ("menu", ()),
            ("message-box", ()),
            ("small-caption", ()),
            ("status-bar", ()),
        ],
    ) {
        let () = sys;
        if !input.is_exhausted() {
            return None;
        }
        let mut v = vec![
            (L::FontStyle, V::FontStyle(FontStyle::Normal)),
            (
                L::FontWeight,
                V::FontWeight(FontWeightSpec::Absolute(400.0)),
            ),
            (L::FontStretch, V::FontStretch(100.0)),
            (
                L::FontSize,
                V::FontSize(FontSizeSpec::LP(SpecifiedLP::px(13.0))),
            ),
            (L::LineHeight, V::LineHeight(LineHeightSpec::Normal)),
            (
                L::FontFamily,
                V::FontFamily(Arc::from([FontFamily::Generic(GenericFamily::SystemUi)])),
            ),
        ];
        v.extend(crate::font_features::font_shorthand_resets(false));
        return Some(v);
    }
    let mut style = None;
    let mut weight = None;
    let mut stretch = None;
    let mut variant = false;
    for _ in 0..5 {
        if input.expect_ident("normal") {
            continue;
        }
        if style.is_none()
            && let Some(s) = input.try_parse(parse_font_style)
        {
            style = Some(s);
            continue;
        }
        if weight.is_none()
            && let Some(w) = input.try_parse(|i| {
                // A bare number here is a weight only if a size follows.
                parse_font_weight(i)
            })
        {
            weight = Some(w);
            continue;
        }
        if !variant && input.expect_ident("small-caps") {
            variant = true;
            continue;
        }
        if stretch.is_none()
            && let Some(s) = input.try_parse(|i| {
                let k = i.ident()?.to_ascii_lowercase();
                match k.as_str() {
                    "ultra-condensed" => Some(50.0),
                    "extra-condensed" => Some(62.5),
                    "condensed" => Some(75.0),
                    "semi-condensed" => Some(87.5),
                    "semi-expanded" => Some(112.5),
                    "expanded" => Some(125.0),
                    "extra-expanded" => Some(150.0),
                    "ultra-expanded" => Some(200.0),
                    _ => None,
                }
            })
        {
            stretch = Some(s);
            continue;
        }
        break;
    }
    let size = parse_font_size(input)?;
    let line_height = if input.delim('/') {
        parse_line_height(input)?
    } else {
        LineHeightSpec::Normal
    };
    let family = parse_font_family(input)?;
    let mut v = vec![
        (
            L::FontStyle,
            V::FontStyle(style.unwrap_or(FontStyle::Normal)),
        ),
        (
            L::FontWeight,
            V::FontWeight(weight.unwrap_or(FontWeightSpec::Absolute(400.0))),
        ),
        (L::FontStretch, V::FontStretch(stretch.unwrap_or(100.0))),
        (L::FontSize, V::FontSize(size)),
        (L::LineHeight, V::LineHeight(line_height)),
        (L::FontFamily, V::FontFamily(family)),
    ];
    v.extend(crate::font_features::font_shorthand_resets(variant));
    Some(v)
}

/// `none | [ <'flex-grow'> <'flex-shrink'>? || <'flex-basis'> ]`.
///
/// <https://www.w3.org/TR/css-flexbox-1/#flex-property>
fn parse_flex_shorthand(input: &mut Input<'_>) -> Option<Parsed> {
    use SpecifiedValue as V;
    let out = |g: f32, s: f32, b: FlexBasisSpec| {
        vec![
            (L::FlexGrow, V::Number(g)),
            (L::FlexShrink, V::Number(s)),
            (L::FlexBasis, V::FlexBasis(b)),
        ]
    };
    let num = |i: &mut Input<'_>| i.try_parse(|i| parse_number(i).filter(|n| *n >= 0.0));
    if input.expect_ident("none") {
        return input
            .is_exhausted()
            .then(|| out(0.0, 0.0, FlexBasisSpec::Size(SizeSpec::Auto)));
    }
    let mut grow = None;
    let mut shrink = None;
    let mut basis = None;
    for _ in 0..2 {
        if grow.is_none()
            && let Some(g) = num(input)
        {
            grow = Some(g);
            shrink = num(input);
            continue;
        }
        if basis.is_none()
            && let Some(b) = input.try_parse(parse_flex_basis)
        {
            basis = Some(b);
            continue;
        }
        break;
    }
    if !input.is_exhausted() || (grow.is_none() && basis.is_none()) {
        return None;
    }
    // Omitted basis is 0% (CSS Flexbox 1 §7.1.1); omitted grow/shrink are 1.
    let basis = basis.unwrap_or_else(|| FlexBasisSpec::Size(SizeSpec::LP(SpecifiedLP::px(0.0))));
    Some(out(grow.unwrap_or(1.0), shrink.unwrap_or(1.0), basis))
}

/// Parses a shorthand value into longhand values.
pub fn parse_shorthand(id: ShorthandId, value: &[ComponentValue]) -> Option<Parsed> {
    use ShorthandId as S;
    use SpecifiedValue as V;
    let mut input = Input::new(value);
    let i = &mut input;
    let zip4 =
        |ids: Four, vals: [SpecifiedValue; 4]| -> Parsed { ids.into_iter().zip(vals).collect() };
    let zip2 = |ids: [LonghandId; 2], vals: [SpecifiedValue; 2]| -> Parsed {
        ids.into_iter().zip(vals).collect()
    };
    Some(match id {
        S::Margin => zip4(
            MARGIN,
            four(i, |i| parse_lp_auto_in(i, AnchorMode::SIZE).map(V::LPAuto))?,
        ),
        S::Inset => zip4(
            INSET,
            four(i, |i| parse_lp_auto_in(i, AnchorMode::INSET).map(V::LPAuto))?,
        ),
        S::Padding => zip4(PADDING, four(i, |i| parse_non_negative_lp(i).map(V::LP))?),
        S::InsetBlock => zip2(
            [L::InsetBlockStart, L::InsetBlockEnd],
            two(i, |i| parse_lp_auto_in(i, AnchorMode::INSET).map(V::LPAuto))?,
        ),
        S::InsetInline => zip2(
            [L::InsetInlineStart, L::InsetInlineEnd],
            two(i, |i| parse_lp_auto_in(i, AnchorMode::INSET).map(V::LPAuto))?,
        ),
        S::MarginBlock => zip2(
            [L::MarginBlockStart, L::MarginBlockEnd],
            two(i, |i| parse_lp_auto_in(i, AnchorMode::SIZE).map(V::LPAuto))?,
        ),
        S::MarginInline => zip2(
            [L::MarginInlineStart, L::MarginInlineEnd],
            two(i, |i| parse_lp_auto_in(i, AnchorMode::SIZE).map(V::LPAuto))?,
        ),
        S::PaddingBlock => zip2(
            [L::PaddingBlockStart, L::PaddingBlockEnd],
            two(i, |i| parse_non_negative_lp(i).map(V::LP))?,
        ),
        S::PaddingInline => zip2(
            [L::PaddingInlineStart, L::PaddingInlineEnd],
            two(i, |i| parse_non_negative_lp(i).map(V::LP))?,
        ),
        S::BorderWidth => zip4(
            BORDER_WIDTH,
            four(i, |i| parse_line_width(i).map(V::LineWidth))?,
        ),
        S::BorderStyle => zip4(
            BORDER_STYLE,
            four(i, |i| parse_border_style(i).map(V::BorderStyle))?,
        ),
        S::BorderColor => zip4(BORDER_COLOR, four(i, |i| parse_color(i).map(V::Color))?),
        S::BorderBlockWidth => zip2(
            [L::BorderBlockStartWidth, L::BorderBlockEndWidth],
            two(i, |i| parse_line_width(i).map(V::LineWidth))?,
        ),
        S::BorderBlockStyle => zip2(
            [L::BorderBlockStartStyle, L::BorderBlockEndStyle],
            two(i, |i| parse_border_style(i).map(V::BorderStyle))?,
        ),
        S::BorderBlockColor => zip2(
            [L::BorderBlockStartColor, L::BorderBlockEndColor],
            two(i, |i| parse_color(i).map(V::Color))?,
        ),
        S::BorderInlineWidth => zip2(
            [L::BorderInlineStartWidth, L::BorderInlineEndWidth],
            two(i, |i| parse_line_width(i).map(V::LineWidth))?,
        ),
        S::BorderInlineStyle => zip2(
            [L::BorderInlineStartStyle, L::BorderInlineEndStyle],
            two(i, |i| parse_border_style(i).map(V::BorderStyle))?,
        ),
        S::BorderInlineColor => zip2(
            [L::BorderInlineStartColor, L::BorderInlineEndColor],
            two(i, |i| parse_color(i).map(V::Color))?,
        ),
        S::Border
        | S::BorderTop
        | S::BorderRight
        | S::BorderBottom
        | S::BorderLeft
        | S::BorderBlock
        | S::BorderInline
        | S::BorderBlockStart
        | S::BorderBlockEnd
        | S::BorderInlineStart
        | S::BorderInlineEnd => {
            let side = parse_border_side(i)?;
            let ids = match id {
                // `border` lists widths, styles, colours; regroup per side.
                S::Border => {
                    let mut v = Vec::new();
                    for k in 0..4 {
                        v.extend([BORDER_WIDTH[k], BORDER_STYLE[k], BORDER_COLOR[k]]);
                    }
                    v
                }
                other => other.longhands(),
            };
            side_values(&ids, side)
        }
        S::BorderRadius => {
            let horizontal = four(&mut Input::new(split_slash(value).0), |i| {
                parse_non_negative_lp(i)
            })?;
            let vertical = match split_slash(value).1 {
                Some(v) => four(&mut Input::new(v), parse_non_negative_lp)?,
                None => horizontal.clone(),
            };
            let ids = [
                L::BorderTopLeftRadius,
                L::BorderTopRightRadius,
                L::BorderBottomRightRadius,
                L::BorderBottomLeftRadius,
            ];
            return Some(
                ids.into_iter()
                    .zip(horizontal.into_iter().zip(vertical))
                    .map(|(id, (h, v))| (id, V::Radius(h, v)))
                    .collect(),
            );
        }
        S::Background => return crate::background::parse_background(value),
        S::BackgroundPosition => return crate::background::parse_background_position(value),
        S::Mask => return crate::background::parse_mask(value, true),
        S::Font => {
            let v = parse_font_shorthand(i)?;
            if !i.is_exhausted() {
                return None;
            }
            v
        }
        S::WhiteSpace => {
            let pair = |c, w| {
                vec![
                    (L::WhiteSpaceCollapse, V::WhiteSpaceCollapse(c)),
                    (L::TextWrapMode, V::TextWrapMode(w)),
                ]
            };
            use TextWrapMode::{Nowrap, Wrap};
            use WhiteSpaceCollapse as C;
            let k = i.ident()?.to_ascii_lowercase();
            let v = match k.as_str() {
                "normal" => pair(C::Collapse, Wrap),
                "pre" => pair(C::Preserve, Nowrap),
                "nowrap" => pair(C::Collapse, Nowrap),
                "pre-wrap" => pair(C::Preserve, Wrap),
                "break-spaces" => pair(C::BreakSpaces, Wrap),
                "pre-line" => pair(C::PreserveBreaks, Wrap),
                _ => {
                    // `<white-space-collapse> || <text-wrap-mode>`.
                    let mut input2 = Input::new(value);
                    let mut c = None;
                    let mut w = None;
                    while !input2.is_exhausted() {
                        if c.is_none()
                            && let Some(SpecifiedValue::WhiteSpaceCollapse(x)) =
                                input2.try_parse(|i| parse_longhand(L::WhiteSpaceCollapse, i))
                        {
                            c = Some(x);
                            continue;
                        }
                        if w.is_none()
                            && let Some(SpecifiedValue::TextWrapMode(x)) =
                                input2.try_parse(|i| parse_longhand(L::TextWrapMode, i))
                        {
                            w = Some(x);
                            continue;
                        }
                        return None;
                    }
                    return Some(pair(c.unwrap_or(C::Collapse), w.unwrap_or(Wrap)));
                }
            };
            if !i.is_exhausted() {
                return None;
            }
            v
        }
        S::TextWrap => {
            let mut mode = None;
            while !i.is_exhausted() {
                if let Some(m) = keyword(
                    i,
                    &[
                        ("wrap", TextWrapMode::Wrap),
                        ("nowrap", TextWrapMode::Nowrap),
                    ],
                ) {
                    mode = Some(m);
                } else if keyword(
                    i,
                    &[
                        ("auto", ()),
                        ("balance", ()),
                        ("stable", ()),
                        ("pretty", ()),
                    ],
                )
                .is_none()
                {
                    return None;
                }
            }
            vec![(
                L::TextWrapMode,
                V::TextWrapMode(mode.unwrap_or(TextWrapMode::Wrap)),
            )]
        }
        S::TextDecoration => {
            let mut line = None;
            let mut style = None;
            let mut color = None;
            while !i.is_exhausted() {
                if line.is_none()
                    && let Some(l) = i.try_parse(parse_text_decoration_line)
                {
                    line = Some(l);
                    continue;
                }
                if style.is_none()
                    && let Some(s) = i.try_parse(parse_text_decoration_style)
                {
                    style = Some(s);
                    continue;
                }
                if color.is_none()
                    && let Some(c) = i.try_parse(parse_color)
                {
                    color = Some(c);
                    continue;
                }
                // Thickness (`auto`, `from-font`, length) is accepted and ignored.
                if i.expect_ident("auto")
                    || i.expect_ident("from-font")
                    || i.try_parse(parse_length_percentage).is_some()
                {
                    continue;
                }
                return None;
            }
            vec![
                (
                    L::TextDecorationLine,
                    V::TextDecorationLine(line.unwrap_or_default()),
                ),
                (
                    L::TextDecorationStyle,
                    V::TextDecorationStyle(style.unwrap_or(TextDecorationStyle::Solid)),
                ),
                (
                    L::TextDecorationColor,
                    V::Color(color.unwrap_or(SpecifiedColor::CurrentColor)),
                ),
            ]
        }
        S::ListStyle => {
            let mut ty = None;
            let mut pos = None;
            let mut image = false;
            let mut image_value = None;
            let mut nones = 0;
            while !i.is_exhausted() {
                if i.expect_ident("none") {
                    nones += 1;
                    continue;
                }
                if pos.is_none()
                    && let Some(SpecifiedValue::ListStylePosition(p)) =
                        i.try_parse(|i| parse_longhand(L::ListStylePosition, i))
                {
                    pos = Some(p);
                    continue;
                }
                if !image && let Some(img) = i.try_parse(crate::background::parse_image) {
                    image = true;
                    image_value = Some(img);
                    continue;
                }
                if ty.is_none()
                    && let Some(t) = i.try_parse(parse_list_style_type)
                {
                    ty = Some(t);
                    continue;
                }
                return None;
            }
            // `none` sets whichever of type/image is otherwise unset.
            let available = usize::from(ty.is_none()) + usize::from(!image);
            if nones > available {
                return None;
            }
            let ty = match ty {
                Some(t) => t,
                None if nones > 0 => ListStyleType::None,
                None => ListStyleType::Disc,
            };
            vec![
                (L::ListStyleType, V::ListStyleType(ty)),
                (
                    L::ListStylePosition,
                    V::ListStylePosition(pos.unwrap_or(ListStylePosition::Outside)),
                ),
                (
                    L::ListStyleImage,
                    V::Background(Box::new(crate::background::BgValue::Images(vec![
                        image_value,
                    ]))),
                ),
            ]
        }
        S::OverscrollBehavior => {
            let x = parse_overscroll_behavior(i)?;
            let y = i.try_parse(parse_overscroll_behavior).unwrap_or(x);
            if !i.is_exhausted() {
                return None;
            }
            vec![
                (L::OverscrollBehaviorX, V::Overscroll(x)),
                (L::OverscrollBehaviorY, V::Overscroll(y)),
            ]
        }
        S::Overflow => {
            let x = parse_overflow(i)?;
            let y = i.try_parse(parse_overflow).unwrap_or(x);
            if !i.is_exhausted() {
                return None;
            }
            vec![
                (L::OverflowX, V::Overflow(x)),
                (L::OverflowY, V::Overflow(y)),
            ]
        }
        S::Flex => parse_flex_shorthand(i)?,
        S::FlexFlow => {
            let mut dir = None;
            let mut wrap = None;
            while !i.is_exhausted() {
                if dir.is_none()
                    && let Some(d) = i.try_parse(parse_flex_direction)
                {
                    dir = Some(d);
                    continue;
                }
                if wrap.is_none()
                    && let Some(w) = i.try_parse(parse_flex_wrap)
                {
                    wrap = Some(w);
                    continue;
                }
                return None;
            }
            if dir.is_none() && wrap.is_none() {
                return None;
            }
            vec![
                (
                    L::FlexDirection,
                    V::FlexDirection(dir.unwrap_or(FlexDirection::Row)),
                ),
                (L::FlexWrap, V::FlexWrap(wrap.unwrap_or(FlexWrap::Nowrap))),
            ]
        }
        S::Gap => {
            let row = parse_gap(i)?;
            let col = i.try_parse(parse_gap).unwrap_or_else(|| row.clone());
            if !i.is_exhausted() {
                return None;
            }
            vec![(L::RowGap, V::Gap(row)), (L::ColumnGap, V::Gap(col))]
        }
        S::PlaceContent => {
            let align = parse_alignment(i, AlignProp::AlignContent)?;
            let justify = match i.try_parse(|i| parse_alignment(i, AlignProp::JustifyContent)) {
                Some(j) => j,
                None => match align.keyword {
                    AlignKeyword::Baseline | AlignKeyword::LastBaseline => {
                        Alignment::new(AlignKeyword::Start)
                    }
                    _ => align,
                },
            };
            if !i.is_exhausted() {
                return None;
            }
            vec![
                (L::AlignContent, V::Alignment(align)),
                (L::JustifyContent, V::Alignment(justify)),
            ]
        }
        S::PlaceItems | S::PlaceSelf => {
            let (prop, id, jprop, jid) = if id == S::PlaceItems {
                (
                    AlignProp::AlignItems,
                    L::AlignItems,
                    AlignProp::JustifyItems,
                    L::JustifyItems,
                )
            } else {
                (
                    AlignProp::AlignSelf,
                    L::AlignSelf,
                    AlignProp::JustifySelf,
                    L::JustifySelf,
                )
            };
            let align = parse_alignment(i, prop)?;
            let justify = match i.try_parse(|i| parse_alignment(i, jprop)) {
                Some(j) => j,
                None => align,
            };
            if !i.is_exhausted() {
                return None;
            }
            vec![(id, V::Alignment(align)), (jid, V::Alignment(justify))]
        }
        S::GridTemplate => return crate::grid::parse_grid_template(value),
        S::Grid => return crate::grid::parse_grid(value),
        S::GridRow => return crate::grid::parse_row_or_column(value, true),
        S::GridColumn => return crate::grid::parse_row_or_column(value, false),
        S::GridArea => return crate::grid::parse_area(value),
        S::Marker => {
            let v = crate::svg::parse_marker_shorthand(i)?;
            vec![
                (L::MarkerStart, v.clone()),
                (L::MarkerMid, v.clone()),
                (L::MarkerEnd, v),
            ]
        }
        S::Animation => return crate::animation::parse_animation_shorthand(value),
        S::AnimationRange | S::ScrollTimeline | S::ViewTimeline => {
            return crate::scroll_timeline::parse_shorthand(id, value);
        }
        S::Transition => return crate::animation::parse_transition_shorthand(value),
        S::Outline => return crate::outline::parse_shorthand(value),
        S::Columns => return crate::multicol::parse_shorthand(true, value),
        S::ColumnRule => return crate::multicol::parse_shorthand(false, value),
        // `<line-width> || <color>`.
        S::WebkitTextStroke => {
            let mut width = None;
            let mut color = None;
            loop {
                if width.is_none()
                    && let Some(w) = i.try_parse(parse_line_width)
                {
                    width = Some(w);
                    continue;
                }
                if color.is_none()
                    && let Some(c) = i.try_parse(parse_color)
                {
                    color = Some(c);
                    continue;
                }
                break;
            }
            if (width.is_none() && color.is_none()) || !i.is_exhausted() {
                return None;
            }
            vec![
                (
                    L::WebkitTextStrokeWidth,
                    V::LineWidth(width.unwrap_or(LineWidth::Length(SpecifiedLP::px(0.0)))),
                ),
                (
                    L::WebkitTextStrokeColor,
                    V::Color(color.unwrap_or(SpecifiedColor::CurrentColor)),
                ),
            ]
        }
        S::PageBreakBefore | S::PageBreakAfter | S::PageBreakInside => {
            let longhand = crate::multicol::legacy_page_break_longhand(id.name())?;
            return crate::multicol::parse_legacy_page_break(longhand, value);
        }
        S::FontVariant | S::FontSynthesis => {
            return crate::font_features::parse_shorthand(id.name(), value).flatten();
        }
        S::ScrollPadding
        | S::ScrollMargin
        | S::ScrollPaddingBlock
        | S::ScrollPaddingInline
        | S::ScrollMarginBlock
        | S::ScrollMarginInline => {
            return crate::scroll_snap::parse_shorthand(&id.longhands(), value);
        }
        S::Container => return crate::container::parse_shorthand(value),
        S::PositionTry => return crate::anchor::parse_position_try(value),
        S::LineClamp => return crate::truncation::parse_line_clamp(value),
        S::WebkitLineClamp => return crate::truncation::parse_webkit_line_clamp(value),
        S::All => return None,
    })
}

fn split_slash(values: &[ComponentValue]) -> (&[ComponentValue], Option<&[ComponentValue]>) {
    match values.iter().position(|v| v.is_delim('/')) {
        Some(p) => (&values[..p], Some(&values[p + 1..])),
        None => (values, None),
    }
}
