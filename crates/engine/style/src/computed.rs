//! Computed values: the contract between style resolution and layout.
//!
//! The cascade (this crate) produces one [`ComputedValues`] per element (and
//! per generated pseudo-element), shared with `Arc`. Layout and paint read
//! them through [`StyleLookup`] and never parse CSS themselves.
//!
//! Values here are *computed* values in the CSS sense, with a few practical
//! resolutions applied up front so layout stays simple:
//! - all absolute lengths, `em`, `rem`, viewport units are converted to px;
//!   percentages stay percentages (they need the containing block);
//! - `currentcolor` is resolved to an [`Rgba`];
//! - border widths are 0 when the border style is `none` or `hidden`;
//! - `float` / logical keywords are mapped to physical ones where noted.
//!
//! Extending this contract is fine (add fields/variants); renaming or
//! changing the meaning of existing ones needs both sides updated.

use std::sync::Arc;

use rustomium_dom::NodeId;

/// CSS pixels.
pub type Px = f32;

/// A colour in sRGB, components in `0.0..=1.0`, not premultiplied.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rgba {
    /// Red.
    pub r: f32,
    /// Green.
    pub g: f32,
    /// Blue.
    pub b: f32,
    /// Alpha.
    pub a: f32,
}

impl Rgba {
    /// Fully transparent black.
    pub const TRANSPARENT: Rgba = Rgba {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 0.0,
    };
    /// Opaque black.
    pub const BLACK: Rgba = Rgba {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };
    /// Opaque white.
    pub const WHITE: Rgba = Rgba {
        r: 1.0,
        g: 1.0,
        b: 1.0,
        a: 1.0,
    };

    /// Creates an opaque colour from 8-bit components.
    pub fn rgb8(r: u8, g: u8, b: u8) -> Rgba {
        Rgba {
            r: f32::from(r) / 255.0,
            g: f32::from(g) / 255.0,
            b: f32::from(b) / 255.0,
            a: 1.0,
        }
    }

    /// Whether the colour is fully transparent.
    pub fn is_transparent(self) -> bool {
        self.a <= 0.0
    }
}

/// `px + fraction × basis`: a length, a percentage, or a `calc()` mix of both.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LengthPercentage {
    /// Absolute part, in px.
    pub px: Px,
    /// Percentage part as a fraction (`50%` is `0.5`).
    pub fraction: f32,
}

impl LengthPercentage {
    /// Zero.
    pub const ZERO: LengthPercentage = LengthPercentage {
        px: 0.0,
        fraction: 0.0,
    };

    /// A pure length.
    pub fn px(px: Px) -> Self {
        Self { px, fraction: 0.0 }
    }

    /// A pure percentage (`percent(50.0)` is `50%`).
    pub fn percent(percent: f32) -> Self {
        Self {
            px: 0.0,
            fraction: percent / 100.0,
        }
    }

    /// Whether this has a percentage part.
    pub fn has_percentage(self) -> bool {
        self.fraction != 0.0
    }

    /// Resolves against `basis` (the percentage basis, e.g. containing block width).
    pub fn resolve(self, basis: Px) -> Px {
        self.px + self.fraction * basis
    }
}

/// `auto | <length-percentage>` (margins, insets).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LengthPercentageAuto {
    /// `auto`.
    Auto,
    /// A length or percentage.
    LengthPercentage(LengthPercentage),
}

impl LengthPercentageAuto {
    /// Zero length.
    pub const ZERO: LengthPercentageAuto =
        LengthPercentageAuto::LengthPercentage(LengthPercentage::ZERO);
}

/// `width`, `height`, `min-width`, `min-height`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Size {
    /// `auto`.
    Auto,
    /// A length or percentage.
    LengthPercentage(LengthPercentage),
    /// `min-content`.
    MinContent,
    /// `max-content`.
    MaxContent,
    /// `fit-content` (without argument).
    FitContent,
}

/// `max-width`, `max-height`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MaxSize {
    /// `none`.
    None,
    /// A length or percentage.
    LengthPercentage(LengthPercentage),
    /// `min-content`.
    MinContent,
    /// `max-content`.
    MaxContent,
    /// `fit-content` (without argument).
    FitContent,
}

/// Outer display type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayOutside {
    /// Block-level.
    Block,
    /// Inline-level.
    Inline,
}

/// Inner display type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayInside {
    /// Normal flow (block container or inline box).
    Flow,
    /// `flow-root`: establishes a new block formatting context.
    FlowRoot,
    /// Table.
    Table,
    /// Flex container.
    Flex,
    /// Grid container.
    Grid,
    /// Ruby container.
    Ruby,
    /// Legacy `-webkit-box` / `-webkit-inline-box`: laid out as a flex
    /// container (a column one with `-webkit-box-orient: vertical`); with
    /// a line clamp it computes to `flow-root` / `inline-block`.
    WebkitBox,
}

/// Internal table and ruby display types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayInternal {
    /// `table-row-group`.
    TableRowGroup,
    /// `table-header-group`.
    TableHeaderGroup,
    /// `table-footer-group`.
    TableFooterGroup,
    /// `table-row`.
    TableRow,
    /// `table-cell`.
    TableCell,
    /// `table-column-group`.
    TableColumnGroup,
    /// `table-column`.
    TableColumn,
    /// `table-caption`.
    TableCaption,
}

/// The computed `display` (after blockification/inlinification by the cascade,
/// e.g. floats and absolutely positioned boxes are already block-level).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Display {
    /// `none`: no box.
    None,
    /// `contents`: no box, children are laid out in its place.
    Contents,
    /// An outer/inner pair (`block` = Block+Flow, `inline-block` = Inline+FlowRoot, …).
    Normal {
        /// Outer display type.
        outside: DisplayOutside,
        /// Inner display type.
        inside: DisplayInside,
        /// `list-item`: generates a `::marker`.
        list_item: bool,
    },
    /// Internal table display types.
    Internal(DisplayInternal),
}

impl Display {
    /// `display: block`.
    pub const BLOCK: Display = Display::Normal {
        outside: DisplayOutside::Block,
        inside: DisplayInside::Flow,
        list_item: false,
    };
    /// `display: inline` (the initial value).
    pub const INLINE: Display = Display::Normal {
        outside: DisplayOutside::Inline,
        inside: DisplayInside::Flow,
        list_item: false,
    };
}

/// `position`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Position {
    /// `static`.
    Static,
    /// `relative`.
    Relative,
    /// `absolute`.
    Absolute,
    /// `fixed`.
    Fixed,
    /// `sticky`.
    Sticky,
}

/// `float` (logical values are mapped to physical by the cascade).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Float {
    /// `none`.
    None,
    /// `left`.
    Left,
    /// `right`.
    Right,
}

/// `clear` (logical values mapped to physical).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clear {
    /// `none`.
    None,
    /// `left`.
    Left,
    /// `right`.
    Right,
    /// `both`.
    Both,
}

/// `box-sizing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxSizing {
    /// `content-box`.
    ContentBox,
    /// `border-box`.
    BorderBox,
}

/// `overscroll-behavior-x` / `-y` (CSS Overscroll Behavior 1 §3): what
/// happens when scrolling reaches a scroll container's edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverscrollBehavior {
    /// Scroll chaining to the enclosing scroll containers.
    Auto,
    /// No scroll chaining.
    Contain,
    /// No scroll chaining (and no overscroll effects, which we have none
    /// of).
    None,
}

/// `overflow-x` / `overflow-y`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overflow {
    /// `visible`.
    Visible,
    /// `hidden`.
    Hidden,
    /// `clip`.
    Clip,
    /// `scroll`.
    Scroll,
    /// `auto`.
    Auto,
}

/// `visibility`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visibility {
    /// `visible`.
    Visible,
    /// `hidden`.
    Hidden,
    /// `collapse`.
    Collapse,
}

/// `border-*-style`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BorderStyle {
    /// `none`.
    None,
    /// `hidden`.
    Hidden,
    /// `dotted`.
    Dotted,
    /// `dashed`.
    Dashed,
    /// `solid`.
    Solid,
    /// `double`.
    Double,
    /// `groove`.
    Groove,
    /// `ridge`.
    Ridge,
    /// `inset`.
    Inset,
    /// `outset`.
    Outset,
}

/// One side of a border.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BorderSide {
    /// Computed width in px (0 when `style` is `none`/`hidden`).
    pub width: Px,
    /// Style.
    pub style: BorderStyle,
    /// Colour (`currentcolor` resolved).
    pub color: Rgba,
}

impl BorderSide {
    /// No border.
    pub const NONE: BorderSide = BorderSide {
        width: 0.0,
        style: BorderStyle::None,
        color: Rgba::BLACK,
    };
}

/// Four physical sides.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sides<T> {
    /// Top.
    pub top: T,
    /// Right.
    pub right: T,
    /// Bottom.
    pub bottom: T,
    /// Left.
    pub left: T,
}

impl<T: Copy> Sides<T> {
    /// The same value on all sides.
    pub fn all(v: T) -> Self {
        Sides {
            top: v,
            right: v,
            bottom: v,
            left: v,
        }
    }
}

/// Four corners (`border-*-radius`), each `(horizontal, vertical)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Corners {
    /// Top-left.
    pub top_left: (LengthPercentage, LengthPercentage),
    /// Top-right.
    pub top_right: (LengthPercentage, LengthPercentage),
    /// Bottom-right.
    pub bottom_right: (LengthPercentage, LengthPercentage),
    /// Bottom-left.
    pub bottom_left: (LengthPercentage, LengthPercentage),
}

impl Corners {
    /// Square corners.
    pub const ZERO: Corners = Corners {
        top_left: (LengthPercentage::ZERO, LengthPercentage::ZERO),
        top_right: (LengthPercentage::ZERO, LengthPercentage::ZERO),
        bottom_right: (LengthPercentage::ZERO, LengthPercentage::ZERO),
        bottom_left: (LengthPercentage::ZERO, LengthPercentage::ZERO),
    };
}

/// Generic font families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GenericFamily {
    /// `serif`.
    Serif,
    /// `sans-serif`.
    SansSerif,
    /// `monospace`.
    Monospace,
    /// `cursive`.
    Cursive,
    /// `fantasy`.
    Fantasy,
    /// `system-ui`.
    SystemUi,
    /// `ui-monospace`.
    UiMonospace,
    /// `emoji`.
    Emoji,
    /// `math`.
    Math,
}

/// One entry of `font-family`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FontFamily {
    /// A named family, e.g. `"Inter"`.
    Named(Arc<str>),
    /// A generic family.
    Generic(GenericFamily),
}

/// `font-style`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FontStyle {
    /// `normal`.
    Normal,
    /// `italic`.
    Italic,
    /// `oblique <angle>` (degrees; 14 when omitted).
    Oblique(f32),
}

/// The font-related computed values (inherited as a group).
#[derive(Debug, Clone, PartialEq)]
pub struct Font {
    /// `font-family`, in preference order.
    pub family: Arc<[FontFamily]>,
    /// `font-size` in px.
    pub size: Px,
    /// `font-weight`, 1–1000 (`bolder`/`lighter` resolved).
    pub weight: f32,
    /// `font-style`.
    pub style: FontStyle,
    /// `font-stretch` as a percentage (100 = normal).
    pub stretch: f32,
    /// `font-feature-settings`, `font-variant-*`, `font-variation-settings`
    /// and the other OpenType feature properties (shared until set).
    pub features: Arc<crate::font_features::FontFeatures>,
}

/// `line-height`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LineHeight {
    /// `normal` (use font metrics).
    Normal,
    /// A unitless multiplier of the element's font size (inherited as the number).
    Number(f32),
    /// An absolute line height (percentages are already resolved to px).
    Length(Px),
}

/// `text-align` (`match-parent` already resolved by the cascade).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextAlign {
    /// `start`.
    Start,
    /// `end`.
    End,
    /// `left`.
    Left,
    /// `right`.
    Right,
    /// `center`.
    Center,
    /// `justify`.
    Justify,
}

/// `direction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// `ltr`.
    Ltr,
    /// `rtl`.
    Rtl,
}

/// `writing-mode` (CSS Writing Modes 4 §3.1). The SVG 1.1 values compute
/// to these (`lr`, `lr-tb`, `rl`, `rl-tb`: `horizontal-tb`; `tb`,
/// `tb-rl`: `vertical-rl`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum WritingMode {
    /// `horizontal-tb` (the initial value).
    #[default]
    HorizontalTb,
    /// `vertical-rl`.
    VerticalRl,
    /// `vertical-lr`.
    VerticalLr,
    /// `sideways-rl`.
    SidewaysRl,
    /// `sideways-lr`.
    SidewaysLr,
}

impl WritingMode {
    /// Whether the inline axis is vertical.
    pub fn is_vertical(self) -> bool {
        self != WritingMode::HorizontalTb
    }

    /// Whether blocks progress right to left (`vertical-rl`, `sideways-rl`).
    pub fn is_block_rl(self) -> bool {
        matches!(self, WritingMode::VerticalRl | WritingMode::SidewaysRl)
    }

    /// The physical side (0 top, 1 right, 2 bottom, 3 left) of the
    /// flow-relative side `which` (0 block-start, 1 block-end, 2
    /// inline-start, 3 inline-end) for direction `dir`.
    pub fn physical_side(self, dir: Direction, which: u8) -> usize {
        let rtl = dir == Direction::Rtl;
        match self {
            WritingMode::HorizontalTb => match which {
                0 => 0,
                1 => 2,
                2 => {
                    if rtl {
                        1
                    } else {
                        3
                    }
                }
                _ => {
                    if rtl {
                        3
                    } else {
                        1
                    }
                }
            },
            _ => {
                let (bs, be) = if self.is_block_rl() { (1, 3) } else { (3, 1) };
                // Inline-start is the top, except for `sideways-lr` (bottom);
                // `rtl` swaps.
                let top_first = (self != WritingMode::SidewaysLr) != rtl;
                match which {
                    0 => bs,
                    1 => be,
                    2 => {
                        if top_first {
                            0
                        } else {
                            2
                        }
                    }
                    _ => {
                        if top_first {
                            2
                        } else {
                            0
                        }
                    }
                }
            }
        }
    }
}

/// `text-orientation` (CSS Writing Modes 4 §5.1; `sideways-right` parses
/// as `sideways`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum TextOrientation {
    /// `mixed` (the initial value).
    #[default]
    Mixed,
    /// `upright`.
    Upright,
    /// `sideways`.
    Sideways,
}

/// `text-combine-upright` (CSS Writing Modes 4 §9.1; `digits` is not
/// supported).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum TextCombineUpright {
    /// `none` (the initial value).
    #[default]
    None,
    /// `all`.
    All,
}

/// `white-space-collapse` (longhand of `white-space`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhiteSpaceCollapse {
    /// `collapse`.
    Collapse,
    /// `preserve`.
    Preserve,
    /// `preserve-breaks`.
    PreserveBreaks,
    /// `preserve-spaces`.
    PreserveSpaces,
    /// `break-spaces`.
    BreakSpaces,
}

/// `text-wrap-mode` (longhand of `white-space` / `text-wrap`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextWrapMode {
    /// `wrap`.
    Wrap,
    /// `nowrap`.
    Nowrap,
}

/// `overflow-wrap` (alias `word-wrap`).
///
/// <https://drafts.csswg.org/css-text-3/#overflow-wrap-property>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverflowWrap {
    /// `normal`.
    Normal,
    /// `break-word`.
    BreakWord,
    /// `anywhere`.
    Anywhere,
}

/// `text-transform`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextTransform {
    /// `none`.
    None,
    /// `uppercase`.
    Uppercase,
    /// `lowercase`.
    Lowercase,
    /// `capitalize`.
    Capitalize,
}

/// `text-decoration-line`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TextDecorationLine {
    /// `underline`.
    pub underline: bool,
    /// `overline`.
    pub overline: bool,
    /// `line-through`.
    pub line_through: bool,
}

/// `text-decoration-style`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextDecorationStyle {
    /// `solid`.
    Solid,
    /// `double`.
    Double,
    /// `dotted`.
    Dotted,
    /// `dashed`.
    Dashed,
    /// `wavy`.
    Wavy,
}

/// `vertical-align` (the `baseline-shift`/`alignment-baseline` shorthand).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VerticalAlign {
    /// `baseline`.
    Baseline,
    /// `sub`.
    Sub,
    /// `super`.
    Super,
    /// `text-top`.
    TextTop,
    /// `text-bottom`.
    TextBottom,
    /// `middle`.
    Middle,
    /// `top`.
    Top,
    /// `bottom`.
    Bottom,
    /// A length or percentage (of `line-height`) shift.
    LengthPercentage(LengthPercentage),
}

/// `list-style-type` (common predefined counter styles; others fall back to `Disc`/`Decimal`).
#[derive(Debug, Clone, PartialEq)]
pub enum ListStyleType {
    /// `none`.
    None,
    /// `disc`.
    Disc,
    /// `circle`.
    Circle,
    /// `square`.
    Square,
    /// `decimal`.
    Decimal,
    /// `decimal-leading-zero`.
    DecimalLeadingZero,
    /// `lower-alpha` / `lower-latin`.
    LowerAlpha,
    /// `upper-alpha` / `upper-latin`.
    UpperAlpha,
    /// `lower-roman`.
    LowerRoman,
    /// `upper-roman`.
    UpperRoman,
    /// `lower-greek`.
    LowerGreek,
    /// A `<string>` marker.
    String(Arc<str>),
    /// An anonymous counter style, `symbols()` (CSS Counter Styles 3 §6.1).
    Symbols(Arc<CounterSymbols>),
}

/// The `<symbols-type>` of `symbols()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolsType {
    /// `cyclic`.
    Cyclic,
    /// `numeric`.
    Numeric,
    /// `alphabetic`.
    Alphabetic,
    /// `symbolic` (the default).
    Symbolic,
    /// `fixed`.
    Fixed,
}

/// `symbols(<symbols-type>? <string>+)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CounterSymbols {
    /// The counter system.
    pub kind: SymbolsType,
    /// The symbols (two or more for `numeric` and `alphabetic`).
    pub symbols: Vec<Arc<str>>,
}

/// `list-style-position`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListStylePosition {
    /// `outside`.
    Outside,
    /// `inside`.
    Inside,
}

/// One item of `content` on `::before`/`::after`.
#[derive(Debug, Clone, PartialEq)]
pub enum ContentItem {
    /// A string.
    String(Arc<str>),
    /// `attr(name)`, already resolved by the cascade into its string value.
    Attr(Arc<str>),
    /// `open-quote`.
    OpenQuote,
    /// `close-quote`.
    CloseQuote,
    /// `counter(name, style)`, resolved at box construction.
    Counter(Arc<str>, ListStyleType),
    /// `counters(name, separator, style)`, resolved at box construction.
    Counters(Arc<str>, Arc<str>, ListStyleType),
}

/// `content`.
#[derive(Debug, Clone, PartialEq)]
pub enum Content {
    /// `normal`.
    Normal,
    /// `none`.
    None,
    /// A list of items.
    Items(Arc<[ContentItem]>),
}

/// `flex-direction`.
///
/// <https://www.w3.org/TR/css-flexbox-1/#flex-direction-property>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlexDirection {
    /// `row`.
    Row,
    /// `row-reverse`.
    RowReverse,
    /// `column`.
    Column,
    /// `column-reverse`.
    ColumnReverse,
}

impl FlexDirection {
    /// Whether the main axis is the inline (horizontal) axis.
    pub fn is_row(self) -> bool {
        matches!(self, FlexDirection::Row | FlexDirection::RowReverse)
    }

    /// Whether main-start and main-end are swapped.
    pub fn is_reverse(self) -> bool {
        matches!(
            self,
            FlexDirection::RowReverse | FlexDirection::ColumnReverse
        )
    }
}

/// `flex-wrap`.
///
/// <https://www.w3.org/TR/css-flexbox-1/#flex-wrap-property>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlexWrap {
    /// `nowrap`.
    Nowrap,
    /// `wrap`.
    Wrap,
    /// `wrap-reverse`.
    WrapReverse,
}

/// `flex-basis`.
///
/// <https://www.w3.org/TR/css-flexbox-1/#flex-basis-property>
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FlexBasis {
    /// `content`.
    Content,
    /// `auto` ([`Size::Auto`]: use the main size property) or a `width`-like value.
    Size(Size),
}

/// `<overflow-position>` of an alignment value.
///
/// <https://www.w3.org/TR/css-align-3/#overflow-values>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverflowPosition {
    /// Neither keyword given.
    Default,
    /// `safe`.
    Safe,
    /// `unsafe`.
    Unsafe,
}

/// Keywords of `justify-content`, `align-content`, `align-items` and
/// `align-self` (each property accepts a subset; the parser enforces it).
///
/// <https://www.w3.org/TR/css-align-3/>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlignKeyword {
    /// `auto` (`align-self` only).
    Auto,
    /// `normal`.
    Normal,
    /// `stretch`.
    Stretch,
    /// `baseline` / `first baseline`.
    Baseline,
    /// `last baseline`.
    LastBaseline,
    /// `center`.
    Center,
    /// `start`.
    Start,
    /// `end`.
    End,
    /// `self-start`.
    SelfStart,
    /// `self-end`.
    SelfEnd,
    /// `flex-start`.
    FlexStart,
    /// `flex-end`.
    FlexEnd,
    /// `left` (`justify-content` only).
    Left,
    /// `right` (`justify-content` only).
    Right,
    /// `space-between`.
    SpaceBetween,
    /// `space-around`.
    SpaceAround,
    /// `space-evenly`.
    SpaceEvenly,
    /// `anchor-center` (`align-self` / `justify-self` only): centers an
    /// absolutely positioned box on its default anchor box; without one
    /// (we implement no anchor positioning, so always) it behaves as
    /// `center`. Layout reads it through [`Alignment::used`].
    /// <https://drafts.csswg.org/css-anchor-position-1/#anchor-center>
    AnchorCenter,
}

/// A computed alignment value: keyword plus overflow position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Alignment {
    /// The alignment keyword.
    pub keyword: AlignKeyword,
    /// `safe` / `unsafe`.
    pub overflow: OverflowPosition,
}

impl Alignment {
    /// `normal`.
    pub const NORMAL: Alignment = Alignment::new(AlignKeyword::Normal);
    /// `auto`.
    pub const AUTO: Alignment = Alignment::new(AlignKeyword::Auto);

    /// An alignment without `safe`/`unsafe`.
    pub const fn new(keyword: AlignKeyword) -> Alignment {
        Alignment {
            keyword,
            overflow: OverflowPosition::Default,
        }
    }

    /// The alignment layout applies: `anchor-center` without a default
    /// anchor box behaves as `center` (CSS Anchor Positioning 1 §5.3).
    pub const fn used(self) -> Alignment {
        match self.keyword {
            AlignKeyword::AnchorCenter => Alignment {
                keyword: AlignKeyword::Center,
                overflow: self.overflow,
            },
            _ => self,
        }
    }
}

// ----- CSS Grid Layout 2 -----

/// A `<track-breadth>` (or `<inflexible-breadth>`) of a grid track size.
///
/// Generic over the length type so the cascade can share it for specified
/// values; the contract uses [`LengthPercentage`].
///
/// <https://www.w3.org/TR/css-grid-2/#typedef-track-breadth>
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TrackBreadth<L = LengthPercentage> {
    /// A non-negative length or percentage (of the grid container's content box).
    Length(L),
    /// A flexible length (`<flex>`, the number of `fr`).
    Flex(f32),
    /// `min-content`.
    MinContent,
    /// `max-content`.
    MaxContent,
    /// `auto`.
    Auto,
}

/// A `<track-size>`.
///
/// <https://www.w3.org/TR/css-grid-2/#typedef-track-size>
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TrackSize<L = LengthPercentage> {
    /// A single breadth (`1fr`, `100px`, `auto`, …); a flexible breadth
    /// alone means `minmax(auto, <flex>)`.
    Breadth(TrackBreadth<L>),
    /// `minmax(<min>, <max>)` (the min is never flexible).
    MinMax(TrackBreadth<L>, TrackBreadth<L>),
    /// `fit-content(<length-percentage>)`.
    FitContent(L),
}

impl<L: Copy> TrackSize<L> {
    /// The min track sizing function (CSS Grid 2 §12.1).
    pub fn min(&self) -> TrackBreadth<L> {
        match *self {
            TrackSize::Breadth(TrackBreadth::Flex(_)) => TrackBreadth::Auto,
            TrackSize::Breadth(b) => b,
            TrackSize::MinMax(min, _) => min,
            TrackSize::FitContent(_) => TrackBreadth::Auto,
        }
    }

    /// The max track sizing function (`fit-content()` reports `max-content`).
    pub fn max(&self) -> TrackBreadth<L> {
        match *self {
            TrackSize::Breadth(b) => b,
            TrackSize::MinMax(_, max) => max,
            TrackSize::FitContent(_) => TrackBreadth::MaxContent,
        }
    }
}

/// The repetition count of a `repeat()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatCount {
    /// An explicit count (at least 1).
    Count(u32),
    /// `auto-fill`.
    AutoFill,
    /// `auto-fit`.
    AutoFit,
}

/// A `repeat()` in a track list.
///
/// <https://www.w3.org/TR/css-grid-2/#repeat-notation>
#[derive(Debug, Clone, PartialEq)]
pub struct TrackRepeat<L = LengthPercentage> {
    /// How often the tracks repeat.
    pub count: RepeatCount,
    /// The repeated tracks (never empty).
    pub tracks: Vec<TrackSize<L>>,
    /// Line names: `line_names[i]` precede `tracks[i]`; the last entry
    /// follows the last track (`tracks.len() + 1` entries).
    pub line_names: Vec<Vec<Arc<str>>>,
}

/// One component of a track list: a track or a `repeat()`.
#[derive(Debug, Clone, PartialEq)]
pub enum TrackListComponent<L = LengthPercentage> {
    /// A single track.
    Track(TrackSize<L>),
    /// A `repeat()`.
    Repeat(TrackRepeat<L>),
}

/// A `<track-list>` / `<auto-track-list>` with its line names.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackList<L = LengthPercentage> {
    /// Tracks and repeats in order.
    pub components: Vec<TrackListComponent<L>>,
    /// Line names: `line_names[i]` precede `components[i]`; the last entry
    /// follows the last component (`components.len() + 1` entries).
    pub line_names: Vec<Vec<Arc<str>>>,
}

/// `grid-template-rows` / `grid-template-columns`.
///
/// <https://www.w3.org/TR/css-grid-2/#track-sizing>
#[derive(Debug, Clone, PartialEq)]
pub enum GridTemplate<L = LengthPercentage> {
    /// `none`.
    None,
    /// An explicit track list.
    Tracks(TrackList<L>),
    /// `subgrid <line-name-list>?` (CSS Grid 2 §9), `repeat()` kept.
    Subgrid(Vec<SubgridNames>),
}

/// One component of a subgrid's `<line-name-list>`.
#[derive(Debug, Clone, PartialEq)]
pub enum SubgridNames {
    /// One `<line-names>` (possibly empty `[]`).
    Names(Vec<Arc<str>>),
    /// `repeat( [ <integer> | auto-fill ], <line-names>+ )` (the count is
    /// `RepeatCount::Count` or `RepeatCount::AutoFill`).
    Repeat(RepeatCount, Vec<Vec<Arc<str>>>),
}

/// The line name lists of a subgrid's `<line-name-list>` for `lines`
/// lines: fixed repetitions expanded, the `auto-fill` one repeated as many
/// times as fit in the lines the others leave (CSS Grid 2 §9.4); extra
/// lists beyond `lines` are dropped.
pub fn expand_subgrid_names(list: &[SubgridNames], lines: usize) -> Vec<Vec<Arc<str>>> {
    let fixed: usize = list
        .iter()
        .map(|c| match c {
            SubgridNames::Names(_) => 1,
            SubgridNames::Repeat(RepeatCount::Count(n), g) => *n as usize * g.len(),
            SubgridNames::Repeat(_, _) => 0,
        })
        .sum();
    let mut out = Vec::new();
    for c in list {
        match c {
            SubgridNames::Names(n) => out.push(n.clone()),
            SubgridNames::Repeat(RepeatCount::Count(n), g) => {
                for _ in 0..*n {
                    out.extend(g.iter().cloned());
                    if out.len() >= lines {
                        break;
                    }
                }
            }
            SubgridNames::Repeat(_, g) => {
                let room = lines.saturating_sub(fixed);
                let times = room.checked_div(g.len()).unwrap_or(0);
                for _ in 0..times {
                    out.extend(g.iter().cloned());
                }
            }
        }
        if out.len() >= lines {
            break;
        }
    }
    out.truncate(lines);
    out
}

/// A named area of `grid-template-areas` (0-based line indices into the
/// explicit grid; ends are exclusive).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedArea {
    /// The area name.
    pub name: Arc<str>,
    /// First row (0-based).
    pub row_start: u32,
    /// Row after the last one.
    pub row_end: u32,
    /// First column (0-based).
    pub column_start: u32,
    /// Column after the last one.
    pub column_end: u32,
}

/// `grid-template-areas` (`none` has no rows or columns).
///
/// <https://www.w3.org/TR/css-grid-2/#grid-template-areas-property>
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GridTemplateAreas {
    /// Number of rows.
    pub rows: u32,
    /// Number of columns.
    pub columns: u32,
    /// The named areas (rectangles; validated by the parser).
    pub areas: Vec<NamedArea>,
}

/// `grid-auto-flow`.
///
/// <https://www.w3.org/TR/css-grid-2/#grid-auto-flow-property>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GridAutoFlow {
    /// `column` (otherwise `row`).
    pub column: bool,
    /// `dense`.
    pub dense: bool,
}

/// A `<grid-line>` (`grid-row-start` etc.).
///
/// <https://www.w3.org/TR/css-grid-2/#typedef-grid-row-start-grid-line>
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GridLine {
    /// `auto`.
    Auto,
    /// `<custom-ident>` alone: a named area's implicit line or a named line.
    Ident(Arc<str>),
    /// `<integer> [<custom-ident>]` (the integer is never 0).
    Line {
        /// The (1-based, possibly negative) line number.
        index: i32,
        /// The line name to count, if any.
        name: Option<Arc<str>>,
    },
    /// `span [<integer>] [<custom-ident>]`.
    Span {
        /// The span count (at least 1).
        count: u32,
        /// The line name to count, if any.
        name: Option<Arc<str>>,
    },
}

/// The grid computed values, grouped and shared by `Arc` (most elements
/// use the initial values).
#[derive(Debug, Clone, PartialEq)]
pub struct GridValues {
    /// `grid-template-rows`.
    pub template_rows: GridTemplate,
    /// `grid-template-columns`.
    pub template_columns: GridTemplate,
    /// `grid-template-areas`.
    pub template_areas: Arc<GridTemplateAreas>,
    /// `grid-auto-rows` (never empty).
    pub auto_rows: Vec<TrackSize>,
    /// `grid-auto-columns` (never empty).
    pub auto_columns: Vec<TrackSize>,
    /// `grid-auto-flow`.
    pub auto_flow: GridAutoFlow,
    /// `grid-row-start`.
    pub row_start: GridLine,
    /// `grid-row-end`.
    pub row_end: GridLine,
    /// `grid-column-start`.
    pub column_start: GridLine,
    /// `grid-column-end`.
    pub column_end: GridLine,
}

impl GridValues {
    /// Initial values.
    pub fn initial() -> GridValues {
        GridValues {
            template_rows: GridTemplate::None,
            template_columns: GridTemplate::None,
            template_areas: Arc::new(GridTemplateAreas::default()),
            auto_rows: vec![TrackSize::Breadth(TrackBreadth::Auto)],
            auto_columns: vec![TrackSize::Breadth(TrackBreadth::Auto)],
            auto_flow: GridAutoFlow::default(),
            row_start: GridLine::Auto,
            row_end: GridLine::Auto,
            column_start: GridLine::Auto,
            column_end: GridLine::Auto,
        }
    }
}

/// The shared initial [`GridValues`].
fn initial_grid() -> Arc<GridValues> {
    static INITIAL: std::sync::LazyLock<Arc<GridValues>> =
        std::sync::LazyLock::new(|| Arc::new(GridValues::initial()));
    Arc::clone(&INITIAL)
}

// ----- CSS Transforms 1/2 -----

/// One `<transform-function>`. Angles are in degrees; translations keep
/// percentages (of the reference box).
///
/// <https://www.w3.org/TR/css-transforms-1/#transform-functions>,
/// <https://www.w3.org/TR/css-transforms-2/#transform-functions>
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TransformFunction<L = LengthPercentage> {
    /// `matrix(a, b, c, d, e, f)`.
    Matrix([f32; 6]),
    /// `matrix3d(…)`, column-major as written.
    Matrix3d([f32; 16]),
    /// `translate()`, `translateX/Y/Z()`, `translate3d()` (x, y, z; z is a
    /// length without percentage part).
    Translate(L, L, L),
    /// `scale()`, `scaleX/Y/Z()`, `scale3d()`.
    Scale(f32, f32, f32),
    /// `rotate()` / `rotateZ()` (degrees, clockwise).
    Rotate(f32),
    /// `rotateX/Y()`, `rotate3d(x, y, z, angle)`.
    Rotate3d(f32, f32, f32, f32),
    /// `skew()`, `skewX/Y()` (degrees).
    Skew(f32, f32),
    /// `perspective()` (`None` = `none`).
    Perspective(Option<L>),
}

/// `rotate` (individual transform property).
///
/// <https://www.w3.org/TR/css-transforms-2/#individual-transforms>
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rotate {
    /// Axis x.
    pub x: f32,
    /// Axis y.
    pub y: f32,
    /// Axis z (`1` for a 2D rotation).
    pub z: f32,
    /// Angle in degrees.
    pub angle: f32,
}

/// `transform-box`.
///
/// <https://www.w3.org/TR/css-transforms-1/#transform-box>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransformBox {
    /// `content-box`.
    ContentBox,
    /// `border-box`.
    BorderBox,
    /// `fill-box` (CSS boxes use the content box).
    FillBox,
    /// `stroke-box` (CSS boxes use the border box).
    StrokeBox,
    /// `view-box`, the initial value (CSS boxes use the border box).
    ViewBox,
}

/// The transform computed values, grouped and shared by `Arc`.
#[derive(Debug, Clone, PartialEq)]
pub struct TransformValues {
    /// `transform` (empty = `none`).
    pub transform: Vec<TransformFunction>,
    /// `translate` (`None` = `none`): x, y, z.
    pub translate: Option<(LengthPercentage, LengthPercentage, Px)>,
    /// `rotate` (`None` = `none`).
    pub rotate: Option<Rotate>,
    /// `scale` (`None` = `none`): x, y, z.
    pub scale: Option<(f32, f32, f32)>,
    /// `transform-origin`: x, y (offsets from the reference box's top-left), z.
    pub origin: (LengthPercentage, LengthPercentage, Px),
    /// `transform-box`.
    pub transform_box: TransformBox,
}

impl TransformValues {
    /// Initial values (no transform, origin `50% 50% 0`).
    pub fn initial() -> TransformValues {
        TransformValues {
            transform: Vec::new(),
            translate: None,
            rotate: None,
            scale: None,
            origin: (
                LengthPercentage::percent(50.0),
                LengthPercentage::percent(50.0),
                0.0,
            ),
            transform_box: TransformBox::ViewBox,
        }
    }

    /// Whether any transform applies (`transform` or an individual
    /// transform property is not `none`).
    pub fn is_transformed(&self) -> bool {
        !self.transform.is_empty()
            || self.translate.is_some()
            || self.rotate.is_some()
            || self.scale.is_some()
    }
}

/// The shared initial [`TransformValues`].
fn initial_transforms() -> Arc<TransformValues> {
    static INITIAL: std::sync::LazyLock<Arc<TransformValues>> =
        std::sync::LazyLock::new(|| Arc::new(TransformValues::initial()));
    Arc::clone(&INITIAL)
}

// ----- sizing / replaced content -----

/// `aspect-ratio`.
///
/// <https://www.w3.org/TR/css-sizing-4/#aspect-ratio>
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AspectRatio {
    /// `auto` is present (alone, or as `auto && <ratio>`).
    pub auto: bool,
    /// The `<ratio>` as width / height (`None` without one; a degenerate
    /// ratio such as `0 / 1` is stored as `None` and behaves as `auto`).
    pub ratio: Option<f32>,
}

impl AspectRatio {
    /// `auto`.
    pub const AUTO: AspectRatio = AspectRatio {
        auto: true,
        ratio: None,
    };
}

/// `object-fit`.
///
/// <https://www.w3.org/TR/css-images-3/#the-object-fit>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectFit {
    /// `fill`.
    Fill,
    /// `contain`.
    Contain,
    /// `cover`.
    Cover,
    /// `none`.
    None,
    /// `scale-down`.
    ScaleDown,
}

/// `clip: rect(…)` (CSS 2 §11.1.2, absolutely positioned boxes only):
/// offsets from the border box's top-left corner; `None` is `auto` (the
/// corresponding border edge).
///
/// <https://www.w3.org/TR/CSS2/visufx.html#clipping>
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClipRect {
    /// Top edge offset.
    pub top: Option<Px>,
    /// Right edge offset (from the left border edge).
    pub right: Option<Px>,
    /// Bottom edge offset (from the top border edge).
    pub bottom: Option<Px>,
    /// Left edge offset.
    pub left: Option<Px>,
}

/// `table-layout`.
///
/// <https://www.w3.org/TR/CSS2/tables.html#width-layout>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableLayout {
    /// `auto`.
    Auto,
    /// `fixed`.
    Fixed,
}

/// `border-collapse`.
///
/// <https://www.w3.org/TR/CSS2/tables.html#borders>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BorderCollapse {
    /// `separate`.
    Separate,
    /// `collapse`.
    Collapse,
}

/// `caption-side` (logical values mapped for horizontal writing modes).
///
/// <https://www.w3.org/TR/css-tables-3/#caption-side>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptionSide {
    /// `top` / `block-start`.
    Top,
    /// `bottom` / `block-end`.
    Bottom,
}

/// `empty-cells`.
///
/// <https://www.w3.org/TR/CSS2/tables.html#empty-and-nonempty-cells>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmptyCells {
    /// `show`.
    Show,
    /// `hide`.
    Hide,
}

// ----- backgrounds, gradients, masks, shadows (CSS Backgrounds 3, Images 3/4, Masking 1) -----

/// A computed `<image>` (CSS Images 3 §2).
#[derive(Debug, Clone, PartialEq)]
pub enum CssImage {
    /// `url(…)`, resolved against the stylesheet's base URL when it had one
    /// (style attributes and `var()` substitutions keep the URL as written;
    /// the embedder resolves those against the document base URL).
    Url(Arc<str>),
    /// A gradient function.
    Gradient(Arc<Gradient>),
}

impl CssImage {
    /// The URL, for `url()` images.
    pub fn url(&self) -> Option<&Arc<str>> {
        match self {
            CssImage::Url(u) => Some(u),
            CssImage::Gradient(_) => None,
        }
    }
}

/// A computed gradient (CSS Images 3 §3, CSS Images 4 §3).
#[derive(Debug, Clone, PartialEq)]
pub struct Gradient {
    /// Linear, radial or conic, with its geometry.
    pub kind: GradientKind,
    /// `repeating-*-gradient()`.
    pub repeating: bool,
    /// Colour stops and transition hints, in order. Positions of linear and
    /// radial gradients are lengths/percentages along the gradient line;
    /// positions of conic gradients are fractions of a full turn in
    /// [`LengthPercentage::fraction`] (angles and percentages both map there).
    pub items: Vec<GradientItem>,
    /// The `<color-interpolation-method>` (`in <space> [<hue> hue]`).
    pub interpolation: ColorInterpolation,
}

/// Geometry of a [`Gradient`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GradientKind {
    /// `linear-gradient()`.
    Linear(LineDirection),
    /// `radial-gradient()`.
    Radial {
        /// `circle` or `ellipse`.
        shape: RadialShape,
        /// The ending shape's size.
        size: RadialSize,
        /// Centre (`at <position>`), offsets from the top-left corner.
        position: (LengthPercentage, LengthPercentage),
    },
    /// `conic-gradient()`.
    Conic {
        /// `from <angle>` in degrees (clockwise from up).
        from: f32,
        /// Centre (`at <position>`), offsets from the top-left corner.
        position: (LengthPercentage, LengthPercentage),
    },
}

/// Direction of a linear gradient.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LineDirection {
    /// An angle in degrees (0 = towards the top, clockwise); `to top`,
    /// `to right`, … are mapped to 0, 90, 180, 270.
    Angle(f32),
    /// `to <corner>`: the angle depends on the box's aspect ratio.
    Corner {
        /// `right` (`true`) or `left`.
        right: bool,
        /// `bottom` (`true`) or `top`.
        bottom: bool,
    },
}

/// `circle` / `ellipse`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RadialShape {
    /// `circle`.
    Circle,
    /// `ellipse`.
    Ellipse,
}

/// The size of a radial gradient's ending shape.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RadialSize {
    /// `closest-side`.
    ClosestSide,
    /// `farthest-side`.
    FarthestSide,
    /// `closest-corner`.
    ClosestCorner,
    /// `farthest-corner` (the default).
    FarthestCorner,
    /// An explicit circle radius in px.
    Circle(Px),
    /// Explicit ellipse radii (percentages of the gradient box).
    Ellipse(LengthPercentage, LengthPercentage),
}

/// A colour stop or transition hint.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GradientItem {
    /// `<color> [<position>]` (two-position stops are expanded to two stops).
    Stop {
        /// The colour (`currentcolor` resolved).
        color: Rgba,
        /// The colour with its space when it is not a legacy sRGB colour
        /// (CSS Color 4 computed value, for serialization).
        exact: Option<crate::color::AbsoluteColor>,
        /// The position, `None` when omitted (fixed up at paint time).
        position: Option<LengthPercentage>,
    },
    /// A transition hint (midpoint) between two stops.
    Hint(LengthPercentage),
}

/// The colour space gradients interpolate in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterpolationSpace {
    /// `srgb` (the default for legacy colours).
    Srgb,
    /// `srgb-linear`.
    SrgbLinear,
    /// `display-p3`, `a98-rgb`, `prophoto-rgb`, `rec2020` (approximated as sRGB).
    OtherRgb,
    /// `lab`.
    Lab,
    /// `oklab`.
    Oklab,
    /// `xyz`, `xyz-d65`.
    Xyz,
    /// `xyz-d50`.
    XyzD50,
    /// `hsl`.
    Hsl,
    /// `hwb`.
    Hwb,
    /// `lch`.
    Lch,
    /// `oklch`.
    Oklch,
}

/// `<hue-interpolation-method>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HueInterpolation {
    /// `shorter` (default).
    Shorter,
    /// `longer`.
    Longer,
    /// `increasing`.
    Increasing,
    /// `decreasing`.
    Decreasing,
}

/// `<color-interpolation-method>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorInterpolation {
    /// The space.
    pub space: InterpolationSpace,
    /// Hue interpolation for polar spaces.
    pub hue: HueInterpolation,
}

impl ColorInterpolation {
    /// Interpolation in sRGB (premultiplied), the legacy default.
    pub const SRGB: ColorInterpolation = ColorInterpolation {
        space: InterpolationSpace::Srgb,
        hue: HueInterpolation::Shorter,
    };
}

/// `background-size` / `mask-size` of one layer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BackgroundSize {
    /// `cover`.
    Cover,
    /// `contain`.
    Contain,
    /// `<width> <height>`, each `None` for `auto`.
    Explicit(Option<LengthPercentage>, Option<LengthPercentage>),
}

impl BackgroundSize {
    /// `auto auto`.
    pub const AUTO: BackgroundSize = BackgroundSize::Explicit(None, None);
}

/// One axis of `background-repeat` / `mask-repeat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundRepeat {
    /// `repeat`.
    Repeat,
    /// `space`.
    Space,
    /// `round`.
    Round,
    /// `no-repeat`.
    NoRepeat,
}

/// `background-attachment`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundAttachment {
    /// `scroll`.
    Scroll,
    /// `fixed`.
    Fixed,
    /// `local`.
    Local,
}

/// A box edge for `background-origin` / `background-clip` / `mask-*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxArea {
    /// `border-box`.
    BorderBox,
    /// `padding-box`.
    PaddingBox,
    /// `content-box`.
    ContentBox,
    /// `text` (`background-clip` only).
    Text,
    /// `border-area` (`background-clip` only): where the borders are.
    BorderArea,
    /// `no-clip` (`mask-clip` only).
    NoClip,
}

/// `mask-mode` of one layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaskMode {
    /// `match-source` (alpha for images, as all supported sources are images).
    MatchSource,
    /// `alpha`.
    Alpha,
    /// `luminance`.
    Luminance,
}

/// `mask-composite` of one layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaskComposite {
    /// `add`.
    Add,
    /// `subtract`.
    Subtract,
    /// `intersect`.
    Intersect,
    /// `exclude`.
    Exclude,
}

/// The layered image properties shared by backgrounds and masks. Each list
/// is kept as specified; layer `i` uses `list[i % list.len()]` (CSS
/// Backgrounds 3 §2.2), and the number of layers is `images.len()`.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageLayers {
    /// `*-image` (`None` = `none`). Never empty.
    pub images: Vec<Option<CssImage>>,
    /// `*-position-x`, as an offset from the left edge (`right 10px` is
    /// `calc(100% - 10px)`).
    pub position_x: Vec<LengthPercentage>,
    /// `*-position-y`, as an offset from the top edge.
    pub position_y: Vec<LengthPercentage>,
    /// `*-size`.
    pub size: Vec<BackgroundSize>,
    /// `*-repeat` (horizontal, vertical).
    pub repeat: Vec<(BackgroundRepeat, BackgroundRepeat)>,
    /// `background-attachment` (always `scroll` for masks).
    pub attachment: Vec<BackgroundAttachment>,
    /// `*-origin`.
    pub origin: Vec<BoxArea>,
    /// `*-clip`.
    pub clip: Vec<BoxArea>,
}

/// One resolved layer of [`ImageLayers`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImageLayer<'a> {
    /// The image (`None` = `none`).
    pub image: Option<&'a CssImage>,
    /// Horizontal position.
    pub position_x: LengthPercentage,
    /// Vertical position.
    pub position_y: LengthPercentage,
    /// Size.
    pub size: BackgroundSize,
    /// Repeat (horizontal, vertical).
    pub repeat: (BackgroundRepeat, BackgroundRepeat),
    /// Attachment.
    pub attachment: BackgroundAttachment,
    /// Origin box.
    pub origin: BoxArea,
    /// Clip box.
    pub clip: BoxArea,
}

fn cycle<T: Copy>(list: &[T], i: usize, default: T) -> T {
    if list.is_empty() {
        default
    } else {
        list[i % list.len()]
    }
}

impl ImageLayers {
    /// The initial background layers (`none`, `0% 0%`, `auto`, `repeat`,
    /// `scroll`, `padding-box` origin, `border-box` clip).
    pub fn initial_background() -> ImageLayers {
        ImageLayers {
            images: vec![None],
            position_x: vec![LengthPercentage::ZERO],
            position_y: vec![LengthPercentage::ZERO],
            size: vec![BackgroundSize::AUTO],
            repeat: vec![(BackgroundRepeat::Repeat, BackgroundRepeat::Repeat)],
            attachment: vec![BackgroundAttachment::Scroll],
            origin: vec![BoxArea::PaddingBox],
            clip: vec![BoxArea::BorderBox],
        }
    }

    /// The initial mask layers (as backgrounds, but `border-box` origin).
    pub fn initial_mask() -> ImageLayers {
        ImageLayers {
            origin: vec![BoxArea::BorderBox],
            ..ImageLayers::initial_background()
        }
    }

    /// Whether every layer's image is `none`.
    pub fn is_none(&self) -> bool {
        self.images.iter().all(Option::is_none)
    }

    /// Whether a layer is fixed to the viewport.
    pub fn any_fixed(&self) -> bool {
        self.attachment.contains(&BackgroundAttachment::Fixed)
    }

    /// Number of layers.
    pub fn len(&self) -> usize {
        self.images.len()
    }

    /// Whether there are no layers (never true for computed values).
    pub fn is_empty(&self) -> bool {
        self.images.is_empty()
    }

    /// Layer `i` (0 is the top-most layer, painted last).
    pub fn layer(&self, i: usize) -> ImageLayer<'_> {
        ImageLayer {
            image: self.images.get(i).and_then(Option::as_ref),
            position_x: cycle(&self.position_x, i, LengthPercentage::ZERO),
            position_y: cycle(&self.position_y, i, LengthPercentage::ZERO),
            size: cycle(&self.size, i, BackgroundSize::AUTO),
            repeat: cycle(
                &self.repeat,
                i,
                (BackgroundRepeat::Repeat, BackgroundRepeat::Repeat),
            ),
            attachment: cycle(&self.attachment, i, BackgroundAttachment::Scroll),
            origin: cycle(&self.origin, i, BoxArea::PaddingBox),
            clip: cycle(&self.clip, i, BoxArea::BorderBox),
        }
    }
}

/// Mask properties (`mask-*`, `-webkit-mask-*`).
#[derive(Debug, Clone, PartialEq)]
pub struct Mask {
    /// Image, position, size, repeat, origin and clip lists.
    pub layers: ImageLayers,
    /// `mask-mode` list.
    pub mode: Vec<MaskMode>,
    /// `mask-composite` list.
    pub composite: Vec<MaskComposite>,
}

impl Mask {
    /// The initial value (no mask).
    pub fn initial() -> Mask {
        Mask {
            layers: ImageLayers::initial_mask(),
            mode: vec![MaskMode::MatchSource],
            composite: vec![MaskComposite::Add],
        }
    }

    /// `mask-mode` of layer `i`.
    pub fn mode(&self, i: usize) -> MaskMode {
        cycle(&self.mode, i, MaskMode::MatchSource)
    }

    /// `mask-composite` of layer `i`.
    pub fn composite(&self, i: usize) -> MaskComposite {
        cycle(&self.composite, i, MaskComposite::Add)
    }
}

/// One `box-shadow`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shadow {
    /// Horizontal offset.
    pub offset_x: Px,
    /// Vertical offset.
    pub offset_y: Px,
    /// Blur radius (non-negative).
    pub blur: Px,
    /// Spread distance.
    pub spread: Px,
    /// Colour (`currentcolor` resolved).
    pub color: Rgba,
    /// `inset`.
    pub inset: bool,
    /// The colour was `currentcolor` (or omitted): when the shadow is
    /// inherited it follows the inheriting element's `color` (CSS Color 4
    /// §4.4: `currentcolor` computes to itself).
    pub current_color: bool,
}

/// `cursor` (the keyword; `url()` images are skipped in favour of the fallback).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum Cursor {
    Auto,
    Default,
    None,
    ContextMenu,
    Help,
    Pointer,
    Progress,
    Wait,
    Cell,
    Crosshair,
    Text,
    VerticalText,
    Alias,
    Copy,
    Move,
    NoDrop,
    NotAllowed,
    Grab,
    Grabbing,
    EResize,
    NResize,
    NeResize,
    NwResize,
    SResize,
    SeResize,
    SwResize,
    WResize,
    EwResize,
    NsResize,
    NeswResize,
    NwseResize,
    ColResize,
    RowResize,
    AllScroll,
    ZoomIn,
    ZoomOut,
}

/// `image-rendering`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageRendering {
    /// `auto`.
    Auto,
    /// `smooth` / `high-quality`.
    Smooth,
    /// `crisp-edges` (also `-webkit-optimize-contrast`, `optimizeSpeed`).
    CrispEdges,
    /// `pixelated`.
    Pixelated,
}

/// The background/mask/shadow computed values, grouped so they are shared
/// between elements by `Arc` (most elements have none).
#[derive(Debug, Clone, PartialEq)]
pub struct BackgroundValues {
    /// `background-image`, `-position-*`, `-size`, `-repeat`,
    /// `-attachment`, `-origin`, `-clip`.
    pub background: ImageLayers,
    /// `mask-*`.
    pub mask: Mask,
    /// `box-shadow`, in specified order (the first is on top).
    pub box_shadow: Vec<Shadow>,
    /// `box-decoration-break: clone` (otherwise `slice`).
    pub decoration_break_clone: bool,
}

impl BackgroundValues {
    /// Initial values: no images, no mask, no shadows.
    pub fn initial() -> BackgroundValues {
        BackgroundValues {
            background: ImageLayers::initial_background(),
            mask: Mask::initial(),
            box_shadow: Vec::new(),
            decoration_break_clone: false,
        }
    }
}

/// The shared initial [`BackgroundValues`].
fn initial_backgrounds() -> Arc<BackgroundValues> {
    static INITIAL: std::sync::LazyLock<Arc<BackgroundValues>> =
        std::sync::LazyLock::new(|| Arc::new(BackgroundValues::initial()));
    Arc::clone(&INITIAL)
}

/// All computed values of one element or pseudo-element.
///
/// Fields marked *(inherited)* are inherited properties; the rest are not.
#[derive(Debug, Clone, PartialEq)]
pub struct ComputedValues {
    // ----- box -----
    /// `display`.
    pub display: Display,
    /// `position`.
    pub position: Position,
    /// `float`.
    pub float: Float,
    /// `clear`.
    pub clear: Clear,
    /// `box-sizing`.
    pub box_sizing: BoxSizing,
    /// `overflow-x`.
    pub overflow_x: Overflow,
    /// `overflow-y`.
    pub overflow_y: Overflow,
    /// `overscroll-behavior-x` and `-y`.
    pub overscroll_behavior: (OverscrollBehavior, OverscrollBehavior),
    /// Scroll snapping, `scroll-padding`, `scroll-margin` and
    /// `scroll-behavior` (shared until set).
    pub scroll: Arc<crate::scroll_snap::ScrollValues>,
    /// Blend modes, `isolation` and `backdrop-filter` (shared until set).
    pub compositing: Arc<crate::compositing::CompositingValues>,
    /// `top` / `right` / `bottom` / `left`.
    pub inset: Sides<LengthPercentageAuto>,
    /// `z-index` (`None` = `auto`).
    pub z_index: Option<i32>,
    /// `width`.
    pub width: Size,
    /// `height`.
    pub height: Size,
    /// `width: stretch` (`width` is then `auto`): fills the containing
    /// block where `auto` would not (CSS Sizing 4 §6.1).
    pub width_stretch: bool,
    /// `height: stretch`, as `width_stretch`.
    pub height_stretch: bool,
    /// `min-width`.
    pub min_width: Size,
    /// `min-height`.
    pub min_height: Size,
    /// `max-width`.
    pub max_width: MaxSize,
    /// `max-height`.
    pub max_height: MaxSize,
    /// `margin-*`.
    pub margin: Sides<LengthPercentageAuto>,
    /// `padding-*`.
    pub padding: Sides<LengthPercentage>,
    /// `border-*`.
    pub border: Sides<BorderSide>,
    /// `border-*-radius`.
    pub border_radius: Corners,
    /// `vertical-align`.
    pub vertical_align: VerticalAlign,

    // ----- painting -----
    /// `background-color`.
    pub background_color: Rgba,
    /// Like [`color_exact`](Self::color_exact), for `background-color`.
    pub background_color_exact: Option<Arc<crate::color::AbsoluteColor>>,
    /// `opacity`.
    pub opacity: f32,
    /// `zoom` (the element's own factor).
    pub zoom: f32,
    /// The effective zoom: the product of the `zoom` of the element and
    /// its ancestors *(inherited)*. Computed lengths are multiplied by it
    /// (CSS Viewport §4).
    pub effective_zoom: f32,
    /// `text-decoration-line` (applies to the box; propagation to descendants is layout's job).
    pub text_decoration_line: TextDecorationLine,
    /// `text-decoration-style`.
    pub text_decoration_style: TextDecorationStyle,
    /// `text-decoration-color` (`currentcolor` resolved).
    pub text_decoration_color: Rgba,
    /// `content` (meaningful on `::before`/`::after`/`::marker`).
    pub content: Content,
    /// Background images, masks and box shadows (shared; see [`BackgroundValues`]).
    pub backgrounds: Arc<BackgroundValues>,
    /// `cursor` *(inherited)*.
    pub cursor: Cursor,
    /// `image-rendering` *(inherited)*.
    pub image_rendering: ImageRendering,
    /// `list-style-image` (`None` = `none`) *(inherited)*.
    pub list_style_image: Option<CssImage>,
    /// `text-shadow`, first on top (`spread` 0, never `inset`) *(inherited)*.
    pub text_shadow: Arc<[Shadow]>,
    /// `-webkit-text-stroke-width` in px *(inherited)*.
    pub text_stroke_width: f32,
    /// `-webkit-text-stroke-color` (`None` = `currentcolor`, which
    /// inherits as the keyword) *(inherited)*.
    pub text_stroke_color: Option<Rgba>,

    // ----- inherited -----
    /// `color` *(inherited)*.
    pub color: Rgba,
    /// The computed `color` when it is not a legacy sRGB colour (its
    /// colour space and `none` components kept for serialization and for
    /// `currentcolor` in relative colours); `None` otherwise, and stale
    /// unless it converts to [`color`](Self::color) (see
    /// [`ComputedValues::color_exact`]) *(inherited)*.
    pub color_exact: Option<Arc<crate::color::AbsoluteColor>>,
    /// Font properties *(inherited)*.
    pub font: Arc<Font>,
    /// `line-height` *(inherited)*.
    pub line_height: LineHeight,
    /// `text-align` *(inherited)*.
    pub text_align: TextAlign,
    /// `text-indent` *(inherited)*.
    pub text_indent: LengthPercentage,
    /// `direction` *(inherited)*.
    pub direction: Direction,
    /// `writing-mode` *(inherited)*.
    pub writing_mode: WritingMode,
    /// `text-orientation` *(inherited)*.
    pub text_orientation: TextOrientation,
    /// `text-combine-upright` *(inherited)*.
    pub text_combine_upright: TextCombineUpright,
    /// `white-space-collapse` *(inherited)*.
    pub white_space_collapse: WhiteSpaceCollapse,
    /// `text-wrap-mode` *(inherited)*.
    pub text_wrap_mode: TextWrapMode,
    /// `overflow-wrap` *(inherited)*.
    pub overflow_wrap: OverflowWrap,
    /// `text-transform` *(inherited)*.
    pub text_transform: TextTransform,
    /// `letter-spacing` in px, `normal` = 0 *(inherited)*.
    pub letter_spacing: Px,
    /// `word-spacing` in px, `normal` = 0 *(inherited)*.
    pub word_spacing: Px,
    /// `visibility` *(inherited)*.
    pub visibility: Visibility,
    /// `list-style-type` *(inherited)*.
    pub list_style_type: ListStyleType,
    /// `list-style-position` *(inherited)*.
    pub list_style_position: ListStylePosition,

    // ----- flexbox / box alignment -----
    /// `flex-direction`.
    pub flex_direction: FlexDirection,
    /// `flex-wrap`.
    pub flex_wrap: FlexWrap,
    /// `flex-grow`.
    pub flex_grow: f32,
    /// `flex-shrink`.
    pub flex_shrink: f32,
    /// `flex-basis`.
    pub flex_basis: FlexBasis,
    /// `order`.
    pub order: i32,
    /// `justify-content`.
    pub justify_content: Alignment,
    /// `align-content`.
    pub align_content: Alignment,
    /// `align-items`.
    pub align_items: Alignment,
    /// `align-self`.
    pub align_self: Alignment,
    /// `row-gap` (`None` = `normal`).
    pub row_gap: Option<LengthPercentage>,
    /// `column-gap` (`None` = `normal`).
    pub column_gap: Option<LengthPercentage>,
    /// `justify-items` (`legacy` combinations map to their alignment).
    pub justify_items: Alignment,
    /// `justify-self`.
    pub justify_self: Alignment,
    /// Legacy `-webkit-box-align` (`None` when not set): flex layout aligns
    /// every item with it, ignoring `align-self`, as engines do for
    /// `display: -webkit-box` (<https://compat.spec.whatwg.org/#propdef--webkit-box-align>).
    pub webkit_box_align: Option<Alignment>,

    // ----- grid -----
    /// Grid templates, auto tracks, auto flow and item placement.
    pub grid: Arc<GridValues>,

    // ----- transforms -----
    /// `transform`, individual transforms, `transform-origin`, `transform-box`.
    pub transforms: Arc<TransformValues>,

    // ----- sizing / replaced content -----
    /// `aspect-ratio`.
    pub aspect_ratio: AspectRatio,
    /// `object-fit`.
    pub object_fit: ObjectFit,
    /// `object-position` (offsets from the content box's top-left).
    pub object_position: (LengthPercentage, LengthPercentage),
    /// `clip` (`None` = `auto`).
    pub clip: Option<ClipRect>,

    // ----- tables -----
    /// `table-layout`.
    pub table_layout: TableLayout,
    /// `border-collapse` *(inherited)*.
    pub border_collapse: BorderCollapse,
    /// `border-spacing` (horizontal, vertical) in px *(inherited)*.
    pub border_spacing: (Px, Px),
    /// `caption-side` *(inherited)*.
    pub caption_side: CaptionSide,
    /// `empty-cells` *(inherited)*.
    pub empty_cells: EmptyCells,

    // ----- user interface (form controls) -----
    /// `appearance`.
    pub appearance: crate::ui::Appearance,
    /// `accent-color` (`None` = `auto`) *(inherited)*.
    pub accent_color: Option<Rgba>,
    /// `caret-color` (`None` = `auto`) *(inherited)*.
    pub caret_color: Option<Rgba>,
    /// `color-scheme` *(inherited)*.
    pub color_scheme: crate::ui::ColorSchemes,
    /// `scrollbar-width`.
    pub scrollbar_width: crate::ui::ScrollbarWidth,
    /// `scrollbar-color`: thumb and track (`None` = `auto`) *(inherited)*.
    pub scrollbar_color: Option<(Rgba, Rgba)>,
    /// `hyphens` *(inherited)*.
    pub hyphens: crate::ui::Hyphens,
    /// `word-break` *(inherited)*.
    pub word_break: crate::ui::WordBreak,
    /// `line-break` *(inherited)*.
    pub line_break: crate::ui::LineBreak,
    /// `wrap-inside`.
    pub wrap_inside: crate::ui::WrapInside,
    /// `contain`.
    pub contain: crate::ui::Contain,
    /// `content-visibility`.
    pub content_visibility: crate::ui::ContentVisibility,
    /// `counter-reset`.
    pub counter_reset: crate::counters::Counters,
    /// `counter-increment`.
    pub counter_increment: crate::counters::Counters,
    /// `counter-set`.
    pub counter_set: crate::counters::Counters,
    /// `text-overflow` (`None` = `clip`).
    pub text_overflow: Option<Arc<crate::truncation::TextOverflow>>,
    /// `max-lines`.
    pub max_lines: crate::truncation::MaxLines,
    /// `block-ellipsis` *(inherited)*.
    pub block_ellipsis: crate::truncation::BlockEllipsis,
    /// `continue`.
    pub continue_: crate::truncation::Continue,
    /// Legacy `-webkit-box-orient`.
    pub webkit_box_orient: crate::truncation::BoxOrient,
    /// The used line clamp (see [`ComputedValues::line_clamp`]): the
    /// number of lines, 0 for none. Set by the cascade.
    pub clamp_lines: u32,
    /// `user-select` (`auto` resolves against the parent when used).
    pub user_select: crate::ui::UserSelect,
    /// `pointer-events` *(inherited)*.
    pub pointer_events: crate::ui::PointerEvents,
    /// `touch-action`.
    pub touch_action: crate::ui::TouchAction,
    /// `scrollbar-gutter`.
    pub scrollbar_gutter: crate::ui::ScrollbarGutter,
    /// `field-sizing`.
    pub field_sizing: crate::ui::FieldSizing,

    // --- SVG ---
    /// SVG painting, marker, stop and geometry properties (shared; see
    /// [`crate::svg::SvgValues`]).
    pub svg: Arc<crate::svg::SvgValues>,
    /// Animation longhands (see [`crate::animation`]).
    pub animations: Arc<crate::animation::AnimationValues>,
    /// Outline longhands (see [`crate::outline`]).
    pub outline: crate::outline::Outline,
    /// Multi-column and break properties (see [`crate::multicol`]).
    pub multicol: crate::multicol::Multicol,
    /// `container-type` / `container-name` (see [`crate::container`]).
    pub container: crate::container::ContainerValues,
    /// Anchor positioning properties and the anchor functions of insets,
    /// sizes and margins (see [`crate::anchor`]).
    pub anchor: Arc<crate::anchor::AnchorValues>,
}

/// `exact` when it is still the colour of `rgba` (an animation, for
/// one, sets the colour alone), else `rgba` as a legacy colour.
pub(crate) fn exact_or(
    rgba: Rgba,
    exact: Option<&crate::color::AbsoluteColor>,
) -> crate::color::AbsoluteColor {
    match exact {
        Some(e) if e.to_rgba() == rgba => *e,
        _ => crate::color::AbsoluteColor::from_rgba(rgba),
    }
}

impl ComputedValues {
    /// Initial values of every property (as used for the root's parent).
    /// The initial font is 16px `serif`, weight 400.
    pub fn initial() -> ComputedValues {
        Self::initial_ref().clone()
    }

    /// The initial values, built once (each [`ComputedValues::initial`]
    /// is a clone: shared parts are reference-counted).
    pub fn initial_ref() -> &'static ComputedValues {
        static INITIAL: std::sync::LazyLock<ComputedValues> =
            std::sync::LazyLock::new(ComputedValues::build_initial);
        &INITIAL
    }

    fn build_initial() -> ComputedValues {
        ComputedValues {
            display: Display::INLINE,
            position: Position::Static,
            float: Float::None,
            clear: Clear::None,
            box_sizing: BoxSizing::ContentBox,
            overflow_x: Overflow::Visible,
            overflow_y: Overflow::Visible,
            overscroll_behavior: (OverscrollBehavior::Auto, OverscrollBehavior::Auto),
            scroll: crate::scroll_snap::initial(),
            compositing: crate::compositing::initial(),
            inset: Sides::all(LengthPercentageAuto::Auto),
            z_index: None,
            width: Size::Auto,
            height: Size::Auto,
            width_stretch: false,
            height_stretch: false,
            min_width: Size::Auto,
            min_height: Size::Auto,
            max_width: MaxSize::None,
            max_height: MaxSize::None,
            margin: Sides::all(LengthPercentageAuto::ZERO),
            padding: Sides::all(LengthPercentage::ZERO),
            border: Sides::all(BorderSide::NONE),
            border_radius: Corners::ZERO,
            vertical_align: VerticalAlign::Baseline,
            background_color: Rgba::TRANSPARENT,
            background_color_exact: None,
            opacity: 1.0,
            zoom: 1.0,
            effective_zoom: 1.0,
            text_decoration_line: TextDecorationLine::default(),
            text_decoration_style: TextDecorationStyle::Solid,
            text_decoration_color: Rgba::BLACK,
            content: Content::Normal,
            backgrounds: initial_backgrounds(),
            cursor: Cursor::Auto,
            image_rendering: ImageRendering::Auto,
            list_style_image: None,
            text_shadow: Arc::from([]),
            text_stroke_width: 0.0,
            text_stroke_color: None,
            color: Rgba::BLACK,
            color_exact: None,
            font: Arc::new(Font {
                family: Arc::from([FontFamily::Generic(GenericFamily::Serif)]),
                size: 16.0,
                weight: 400.0,
                style: FontStyle::Normal,
                stretch: 100.0,
                features: crate::font_features::initial(),
            }),
            line_height: LineHeight::Normal,
            text_align: TextAlign::Start,
            text_indent: LengthPercentage::ZERO,
            direction: Direction::Ltr,
            writing_mode: WritingMode::HorizontalTb,
            text_orientation: TextOrientation::Mixed,
            text_combine_upright: TextCombineUpright::None,
            white_space_collapse: WhiteSpaceCollapse::Collapse,
            text_wrap_mode: TextWrapMode::Wrap,
            overflow_wrap: OverflowWrap::Normal,
            text_transform: TextTransform::None,
            letter_spacing: 0.0,
            word_spacing: 0.0,
            visibility: Visibility::Visible,
            list_style_type: ListStyleType::Disc,
            list_style_position: ListStylePosition::Outside,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::Nowrap,
            flex_grow: 0.0,
            flex_shrink: 1.0,
            flex_basis: FlexBasis::Size(Size::Auto),
            order: 0,
            justify_content: Alignment::NORMAL,
            align_content: Alignment::NORMAL,
            align_items: Alignment::NORMAL,
            align_self: Alignment::AUTO,
            row_gap: None,
            column_gap: None,
            justify_items: Alignment::NORMAL,
            justify_self: Alignment::AUTO,
            webkit_box_align: None,
            clip: None,
            grid: initial_grid(),
            transforms: initial_transforms(),
            aspect_ratio: AspectRatio::AUTO,
            object_fit: ObjectFit::Fill,
            object_position: (
                LengthPercentage::percent(50.0),
                LengthPercentage::percent(50.0),
            ),
            table_layout: TableLayout::Auto,
            border_collapse: BorderCollapse::Separate,
            border_spacing: (0.0, 0.0),
            caption_side: CaptionSide::Top,
            empty_cells: EmptyCells::Show,
            appearance: crate::ui::Appearance::None,
            accent_color: None,
            caret_color: None,
            color_scheme: crate::ui::ColorSchemes {
                light: false,
                dark: false,
                only: false,
            },
            scrollbar_width: crate::ui::ScrollbarWidth::Auto,
            hyphens: crate::ui::Hyphens::Manual,
            word_break: crate::ui::WordBreak::Normal,
            line_break: crate::ui::LineBreak::Auto,
            wrap_inside: crate::ui::WrapInside::Auto,
            contain: crate::ui::Contain::default(),
            content_visibility: crate::ui::ContentVisibility::Visible,
            counter_reset: None,
            counter_increment: None,
            counter_set: None,
            text_overflow: None,
            max_lines: crate::truncation::MaxLines::default(),
            block_ellipsis: crate::truncation::BlockEllipsis::NoEllipsis,
            continue_: crate::truncation::Continue::Normal,
            webkit_box_orient: crate::truncation::BoxOrient::Horizontal,
            clamp_lines: 0,
            scrollbar_color: None,
            user_select: crate::ui::UserSelect::Auto,
            touch_action: crate::ui::TouchAction::AUTO,
            scrollbar_gutter: crate::ui::ScrollbarGutter::Auto,
            field_sizing: crate::ui::FieldSizing::Fixed,
            pointer_events: crate::ui::PointerEvents::Auto,
            svg: crate::svg::initial_svg(),
            animations: crate::animation::initial_animations(),
            container: crate::container::ContainerValues::default(),
            anchor: crate::anchor::initial(),
            outline: crate::outline::Outline {
                style: crate::outline::OutlineStyle::None,
                width: 3.0,
                color: None,
                offset: 0.0,
            },
            multicol: crate::multicol::Multicol::default(),
        }
    }

    /// Values for a box that only inherits from `parent`: inherited properties
    /// are copied, all others are initial. Used for anonymous boxes and as the
    /// cascade's starting point.
    pub fn inherited_from(parent: &ComputedValues) -> ComputedValues {
        ComputedValues {
            color: parent.color,
            color_exact: parent.color_exact.clone(),
            font: Arc::clone(&parent.font),
            line_height: parent.line_height,
            text_align: parent.text_align,
            text_indent: parent.text_indent,
            direction: parent.direction,
            writing_mode: parent.writing_mode,
            text_orientation: parent.text_orientation,
            text_combine_upright: parent.text_combine_upright,
            white_space_collapse: parent.white_space_collapse,
            text_wrap_mode: parent.text_wrap_mode,
            overflow_wrap: parent.overflow_wrap,
            text_transform: parent.text_transform,
            letter_spacing: parent.letter_spacing,
            word_spacing: parent.word_spacing,
            visibility: parent.visibility,
            list_style_type: parent.list_style_type.clone(),
            list_style_position: parent.list_style_position,
            border_collapse: parent.border_collapse,
            border_spacing: parent.border_spacing,
            caption_side: parent.caption_side,
            empty_cells: parent.empty_cells,
            accent_color: parent.accent_color,
            caret_color: parent.caret_color,
            color_scheme: parent.color_scheme,
            scrollbar_color: parent.scrollbar_color,
            hyphens: parent.hyphens,
            word_break: parent.word_break,
            line_break: parent.line_break,
            block_ellipsis: parent.block_ellipsis.clone(),
            pointer_events: parent.pointer_events,
            effective_zoom: parent.effective_zoom,
            multicol: crate::multicol::Multicol::inherit(&parent.multicol),
            svg: crate::svg::SvgValues::inherit(&parent.svg),
            cursor: parent.cursor,
            image_rendering: parent.image_rendering,
            list_style_image: parent.list_style_image.clone(),
            text_shadow: Arc::clone(&parent.text_shadow),
            text_stroke_width: parent.text_stroke_width,
            text_stroke_color: parent.text_stroke_color,
            // `currentcolor` initial values follow the inherited colour.
            text_decoration_color: parent.color,
            border: Sides::all(BorderSide {
                color: parent.color,
                ..BorderSide::NONE
            }),
            ..ComputedValues::initial()
        }
    }

    /// A copy with the computed lengths multiplied by `f` (for an element
    /// whose effective zoom differs from the one these values were
    /// computed at: explicit inheritance, initial values).
    pub fn rezoomed(&self, f: f32) -> ComputedValues {
        let mut c = self.clone();
        if f == 1.0 {
            return c;
        }
        c.text_stroke_width *= f;
        let lp = |l: &mut LengthPercentage| l.px *= f;
        let lpa = |l: &mut LengthPercentageAuto| {
            if let LengthPercentageAuto::LengthPercentage(l) = l {
                l.px *= f;
            }
        };
        let size = |s: &mut Size| {
            if let Size::LengthPercentage(l) = s {
                l.px *= f;
            }
        };
        let max = |s: &mut MaxSize| {
            if let MaxSize::LengthPercentage(l) = s {
                l.px *= f;
            }
        };
        for s in [
            &mut c.inset.top,
            &mut c.inset.right,
            &mut c.inset.bottom,
            &mut c.inset.left,
        ] {
            lpa(s);
        }
        for s in [
            &mut c.margin.top,
            &mut c.margin.right,
            &mut c.margin.bottom,
            &mut c.margin.left,
        ] {
            lpa(s);
        }
        for s in [
            &mut c.padding.top,
            &mut c.padding.right,
            &mut c.padding.bottom,
            &mut c.padding.left,
        ] {
            lp(s);
        }
        for s in [
            &mut c.border.top,
            &mut c.border.right,
            &mut c.border.bottom,
            &mut c.border.left,
        ] {
            s.width *= f;
        }
        for (x, y) in [
            &mut c.border_radius.top_left,
            &mut c.border_radius.top_right,
            &mut c.border_radius.bottom_right,
            &mut c.border_radius.bottom_left,
        ] {
            lp(x);
            lp(y);
        }
        size(&mut c.width);
        size(&mut c.height);
        size(&mut c.min_width);
        size(&mut c.min_height);
        max(&mut c.max_width);
        max(&mut c.max_height);
        if let FlexBasis::Size(s) = &mut c.flex_basis {
            size(s);
        }
        if let Some(g) = &mut c.row_gap {
            lp(g);
        }
        if let Some(g) = &mut c.column_gap {
            lp(g);
        }
        lp(&mut c.text_indent);
        lp(&mut c.object_position.0);
        lp(&mut c.object_position.1);
        c.letter_spacing *= f;
        c.word_spacing *= f;
        c.border_spacing = (c.border_spacing.0 * f, c.border_spacing.1 * f);
        if let LineHeight::Length(l) = &mut c.line_height {
            *l *= f;
        }
        c.outline.width *= f;
        c.outline.offset *= f;
        {
            let sc = Arc::make_mut(&mut c.scroll);
            for s in [
                &mut sc.padding.top,
                &mut sc.padding.right,
                &mut sc.padding.bottom,
                &mut sc.padding.left,
            ] {
                lpa(s);
            }
            for s in [
                &mut sc.margin.top,
                &mut sc.margin.right,
                &mut sc.margin.bottom,
                &mut sc.margin.left,
            ] {
                *s *= f;
            }
        }
        {
            let t = Arc::make_mut(&mut c.transforms);
            for tf in &mut t.transform {
                match tf {
                    TransformFunction::Translate(x, y, z) => {
                        lp(x);
                        lp(y);
                        lp(z);
                    }
                    TransformFunction::Matrix(m) => {
                        m[4] *= f;
                        m[5] *= f;
                    }
                    TransformFunction::Perspective(Some(l)) => lp(l),
                    _ => {}
                }
            }
            if let Some((x, y, z)) = &mut t.translate {
                lp(x);
                lp(y);
                *z *= f;
            }
            lp(&mut t.origin.0);
            lp(&mut t.origin.1);
            t.origin.2 *= f;
        }
        let shadows = |list: &mut [Shadow]| {
            for s in list {
                s.offset_x *= f;
                s.offset_y *= f;
                s.blur *= f;
                s.spread *= f;
            }
        };
        if !c.backgrounds.box_shadow.is_empty() {
            shadows(&mut Arc::make_mut(&mut c.backgrounds).box_shadow);
        }
        if !c.text_shadow.is_empty() {
            let mut t = c.text_shadow.to_vec();
            shadows(&mut t);
            c.text_shadow = Arc::from(t);
        }
        let filters =
            |list: &Arc<[crate::svg::FilterFunction]>| -> Arc<[crate::svg::FilterFunction]> {
                use crate::svg::FilterFunction as F;
                list.iter()
                    .map(|x| match *x {
                        F::Blur(b) => F::Blur(b * f),
                        F::DropShadow {
                            color,
                            dx,
                            dy,
                            blur,
                        } => F::DropShadow {
                            color,
                            dx: dx * f,
                            dy: dy * f,
                            blur: blur * f,
                        },
                        ref other => other.clone(),
                    })
                    .collect()
            };
        if let Some(l) = c.svg.filter.as_ref().map(filters) {
            Arc::make_mut(&mut c.svg).filter = Some(l);
        }
        if let Some(l) = c.compositing.backdrop_filter.as_ref().map(filters) {
            Arc::make_mut(&mut c.compositing).backdrop_filter = Some(l);
        }
        {
            let track = |t: &mut TrackSize| {
                let b = |b: &mut TrackBreadth| {
                    if let TrackBreadth::Length(l) = b {
                        l.px *= f;
                    }
                };
                match t {
                    TrackSize::Breadth(x) => b(x),
                    TrackSize::MinMax(x, y) => {
                        b(x);
                        b(y);
                    }
                    TrackSize::FitContent(l) => l.px *= f,
                }
            };
            let g = Arc::make_mut(&mut c.grid);
            for t in [&mut g.template_rows, &mut g.template_columns] {
                if let GridTemplate::Tracks(list) = t {
                    for comp in &mut list.components {
                        match comp {
                            TrackListComponent::Track(t) => track(t),
                            TrackListComponent::Repeat(r) => r.tracks.iter_mut().for_each(track),
                        }
                    }
                }
            }
            g.auto_rows.iter_mut().for_each(track);
            g.auto_columns.iter_mut().for_each(track);
        }
        c.multicol.rule_width *= f;
        if let Some(w) = &mut c.multicol.width {
            *w *= f;
        }
        if let Some(h) = &mut c.multicol.height {
            *h *= f;
        }
        c
    }

    /// The computed `color` with its colour space (CSS Color 4 §4.4),
    /// for `currentcolor`.
    pub fn color_exact(&self) -> crate::color::AbsoluteColor {
        exact_or(self.color, self.color_exact.as_deref())
    }

    /// The resolved value of `color` (`getComputedStyle()`).
    pub fn color_css(&self) -> String {
        crate::color::serialize_computed(&self.color_exact())
    }

    /// The resolved value of `background-color` (`getComputedStyle()`).
    pub fn background_color_css(&self) -> String {
        crate::color::serialize_computed(&exact_or(
            self.background_color,
            self.background_color_exact.as_deref(),
        ))
    }

    /// The used line height in px for this element's own font, given the
    /// font's `normal` line height (ascent + descent + line gap) in px.
    pub fn line_height_px(&self, normal: Px) -> Px {
        match self.line_height {
            LineHeight::Normal => normal,
            LineHeight::Number(n) => n * self.font.size,
            LineHeight::Length(px) => px,
        }
    }

    /// The used line clamp of a block container: the number of lines
    /// kept and the ellipsis ending the last one (CSS Overflow 4 §4).
    /// `None` when its lines are not clamped.
    pub fn line_clamp(&self) -> Option<crate::truncation::LineClamp> {
        use crate::truncation::{BlockEllipsis, ELLIPSIS, LineClamp};
        if self.clamp_lines == 0 {
            return None;
        }
        Some(LineClamp {
            lines: self.clamp_lines,
            ellipsis: match &self.block_ellipsis {
                BlockEllipsis::NoEllipsis => None,
                BlockEllipsis::Ellipsis => Some(Arc::from(ELLIPSIS)),
                BlockEllipsis::String(s) => Some(s.clone()),
            },
        })
    }

    /// The used `flex-direction`: a legacy `-webkit-box` lays its children
    /// out along `-webkit-box-orient` instead.
    pub fn used_flex_direction(&self) -> FlexDirection {
        match self.display {
            Display::Normal {
                inside: DisplayInside::WebkitBox,
                ..
            } => match self.webkit_box_orient {
                crate::truncation::BoxOrient::Vertical => FlexDirection::Column,
                crate::truncation::BoxOrient::Horizontal => FlexDirection::Row,
            },
            _ => self.flex_direction,
        }
    }
}

/// Styles of one element: its own, plus generated pseudo-elements.
#[derive(Debug, Clone)]
pub struct ElementStyles {
    /// The element's computed values.
    pub primary: Arc<ComputedValues>,
    /// `::before`, if it generates a box (`content` is not `normal`/`none`).
    pub before: Option<Arc<ComputedValues>>,
    /// `::after`, if it generates a box.
    pub after: Option<Arc<ComputedValues>>,
    /// `::marker` for list items.
    pub marker: Option<Arc<ComputedValues>>,
    /// `::selection`, if any rule applies (highlight colours).
    pub selection: Option<Arc<ComputedValues>>,
    /// `::backdrop` of a top-layer element.
    pub backdrop: Option<Arc<ComputedValues>>,
    /// `::highlight(name)` styles by name id
    /// ([`crate::selectors::highlight_name_id`]), for the names that rules
    /// style.
    pub highlights: Vec<(u16, Arc<ComputedValues>)>,
}

/// Equal values, the same allocation first (comparing every computed value
/// of the many elements an incremental restyle visits was a large part of
/// it).
fn same_values(a: &Arc<ComputedValues>, b: &Arc<ComputedValues>) -> bool {
    Arc::ptr_eq(a, b) || **a == **b
}

impl PartialEq for ElementStyles {
    fn eq(&self, o: &Self) -> bool {
        let opt = |a: &Option<Arc<ComputedValues>>, b: &Option<Arc<ComputedValues>>| match (a, b) {
            (Some(a), Some(b)) => same_values(a, b),
            (None, None) => true,
            _ => false,
        };
        same_values(&self.primary, &o.primary)
            && opt(&self.before, &o.before)
            && opt(&self.after, &o.after)
            && opt(&self.marker, &o.marker)
            && opt(&self.selection, &o.selection)
            && opt(&self.backdrop, &o.backdrop)
            && self.highlights.len() == o.highlights.len()
            && self
                .highlights
                .iter()
                .zip(&o.highlights)
                .all(|(a, b)| a.0 == b.0 && same_values(&a.1, &b.1))
    }
}

/// Read access to the result of style resolution, used by layout.
///
/// Text nodes have no styles of their own: layout uses their parent element's
/// `primary` values. Elements with `display: none` (or inside one) may have
/// no entry.
pub trait StyleLookup {
    /// Styles of `element`, if it was styled.
    fn element_styles(&self, element: NodeId) -> Option<&ElementStyles>;

    /// An identity of these styles as they are, if they have one (see
    /// `ComputedStyles::seal`): equal identities, equal styles.
    fn styles_epoch(&self) -> Option<u64> {
        None
    }

    /// The elements whose styles may differ between the styles of identity
    /// `epoch` and these (`None`: not known; every element may differ).
    fn touched_since(&self, epoch: u64) -> Option<Vec<NodeId>> {
        let _ = epoch;
        None
    }
}

/// The environment styles are resolved against (media queries, viewport units).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Device {
    /// Viewport width in CSS px.
    pub viewport_width: Px,
    /// Viewport height in CSS px.
    pub viewport_height: Px,
    /// Device pixels per CSS px.
    pub device_pixel_ratio: f32,
    /// Preferred colour scheme (`prefers-color-scheme`).
    pub color_scheme: ColorScheme,
}

/// `prefers-color-scheme`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorScheme {
    /// Light.
    Light,
    /// Dark.
    Dark,
}
