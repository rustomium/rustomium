//! Scrolling properties: CSS Scroll Snap 1 (`scroll-snap-type`,
//! `scroll-snap-align`, `scroll-snap-stop`, `scroll-padding-*`,
//! `scroll-margin-*`) and `scroll-behavior` (CSSOM View 1). They are rare,
//! so their computed values share one allocation ([`ScrollValues`]) until
//! an element sets one.

use std::sync::{Arc, LazyLock};

use rustomium_css_parser::{ComponentValue, Token};

use crate::computed::{ComputedValues, LengthPercentage, LengthPercentageAuto, Sides};
use crate::input::Input;
use crate::properties::{LPAuto, LonghandId, SpecifiedValue};
use crate::values::Context;
use crate::values::{SpecifiedLP, parse_length, parse_non_negative_lp};

/// The axis of `scroll-snap-type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapAxis {
    /// `x`.
    X,
    /// `y`.
    Y,
    /// `block`.
    Block,
    /// `inline`.
    Inline,
    /// `both`.
    Both,
}

/// `scroll-snap-type`: `none` or an axis with a strictness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScrollSnapType {
    /// The axis (`None`: `none`).
    pub axis: Option<SnapAxis>,
    /// `mandatory` (else `proximity`).
    pub mandatory: bool,
}

impl ScrollSnapType {
    /// Whether the container snaps horizontally / vertically (horizontal
    /// writing mode: `inline` is x, `block` is y).
    pub fn axes(self) -> (bool, bool) {
        match self.axis {
            None => (false, false),
            Some(SnapAxis::X | SnapAxis::Inline) => (true, false),
            Some(SnapAxis::Y | SnapAxis::Block) => (false, true),
            Some(SnapAxis::Both) => (true, true),
        }
    }

    /// The CSS text.
    pub fn to_css(self) -> String {
        let Some(axis) = self.axis else {
            return "none".into();
        };
        let a = match axis {
            SnapAxis::X => "x",
            SnapAxis::Y => "y",
            SnapAxis::Block => "block",
            SnapAxis::Inline => "inline",
            SnapAxis::Both => "both",
        };
        if self.mandatory {
            format!("{a} mandatory")
        } else {
            a.to_owned()
        }
    }
}

/// One axis of `scroll-snap-align`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SnapAlign {
    /// `none`.
    #[default]
    None,
    /// `start`.
    Start,
    /// `end`.
    End,
    /// `center`.
    Center,
}

impl SnapAlign {
    fn to_css(self) -> &'static str {
        match self {
            SnapAlign::None => "none",
            SnapAlign::Start => "start",
            SnapAlign::End => "end",
            SnapAlign::Center => "center",
        }
    }
}

/// `scroll-snap-align`: block and inline alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScrollSnapAlign {
    /// Block axis (y).
    pub block: SnapAlign,
    /// Inline axis (x).
    pub inline: SnapAlign,
}

impl ScrollSnapAlign {
    /// Whether the box is a snap area in no axis.
    pub fn is_none(self) -> bool {
        self.block == SnapAlign::None && self.inline == SnapAlign::None
    }

    /// The CSS text.
    pub fn to_css(self) -> String {
        if self.block == self.inline {
            self.block.to_css().to_owned()
        } else {
            format!("{} {}", self.block.to_css(), self.inline.to_css())
        }
    }
}

/// `scroll-behavior`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScrollBehavior {
    /// `auto`: instant.
    #[default]
    Auto,
    /// `smooth`.
    Smooth,
}

/// The computed scrolling values of an element.
#[derive(Debug, Clone, PartialEq)]
pub struct ScrollValues {
    /// `scroll-snap-type`.
    pub snap_type: ScrollSnapType,
    /// `scroll-snap-align`.
    pub snap_align: ScrollSnapAlign,
    /// `scroll-snap-stop: always`.
    pub snap_stop_always: bool,
    /// `scroll-padding-*` (physical; percentages of the scrollport).
    pub padding: Sides<LengthPercentageAuto>,
    /// `scroll-margin-*` (physical), in px.
    pub margin: Sides<f32>,
    /// `scroll-behavior`.
    pub behavior: ScrollBehavior,
    /// `scroll-timeline-*`, `view-timeline-*`, `timeline-scope`.
    pub timelines: crate::scroll_timeline::DeclaredTimelines,
}

impl ScrollValues {
    fn initial() -> Self {
        ScrollValues {
            snap_type: ScrollSnapType::default(),
            snap_align: ScrollSnapAlign::default(),
            snap_stop_always: false,
            padding: Sides {
                top: LengthPercentageAuto::Auto,
                right: LengthPercentageAuto::Auto,
                bottom: LengthPercentageAuto::Auto,
                left: LengthPercentageAuto::Auto,
            },
            margin: Sides {
                top: 0.0,
                right: 0.0,
                bottom: 0.0,
                left: 0.0,
            },
            behavior: ScrollBehavior::Auto,
            timelines: crate::scroll_timeline::DeclaredTimelines::default(),
        }
    }

    /// The `scroll-padding` insets of a scrollport of `width` × `height`
    /// (top, right, bottom, left; `auto` is zero).
    pub fn padding_px(&self, width: f32, height: f32) -> [f32; 4] {
        let r = |v: LengthPercentageAuto, basis: f32| match v {
            LengthPercentageAuto::Auto => 0.0,
            LengthPercentageAuto::LengthPercentage(lp) => lp.resolve(basis).max(0.0),
        };
        [
            r(self.padding.top, height),
            r(self.padding.right, width),
            r(self.padding.bottom, height),
            r(self.padding.left, width),
        ]
    }
}

/// The shared initial [`ScrollValues`].
pub(crate) fn initial() -> Arc<ScrollValues> {
    static INITIAL: LazyLock<Arc<ScrollValues>> =
        LazyLock::new(|| Arc::new(ScrollValues::initial()));
    Arc::clone(&INITIAL)
}

/// A specified scrolling longhand.
#[derive(Debug, Clone, PartialEq)]
pub enum ScrollValue {
    /// `scroll-snap-type`.
    SnapType(ScrollSnapType),
    /// `scroll-snap-align`.
    SnapAlign(ScrollSnapAlign),
    /// `scroll-snap-stop` (`always`).
    SnapStop(bool),
    /// `scroll-padding-*`.
    Padding(LPAuto),
    /// `scroll-margin-*`.
    Margin(SpecifiedLP),
    /// `scroll-behavior`.
    Behavior(ScrollBehavior),
}

use LonghandId as L;

/// Whether `id` is a longhand of this module.
pub(crate) fn is_scroll_longhand(id: LonghandId) -> bool {
    matches!(
        id,
        L::ScrollSnapType
            | L::ScrollSnapAlign
            | L::ScrollSnapStop
            | L::ScrollBehavior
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
            | L::ScrollMarginInlineEnd
    )
}

fn keyword<T: Copy>(input: &mut Input<'_>, table: &[(&str, T)]) -> Option<T> {
    input.try_parse(|i| {
        let id = i.ident()?.to_ascii_lowercase();
        table.iter().find(|(k, _)| *k == id).map(|(_, v)| *v)
    })
}

fn parse_snap_type(input: &mut Input<'_>) -> Option<ScrollSnapType> {
    if keyword(input, &[("none", ())]).is_some() {
        return Some(ScrollSnapType::default());
    }
    let axis = keyword(
        input,
        &[
            ("x", SnapAxis::X),
            ("y", SnapAxis::Y),
            ("block", SnapAxis::Block),
            ("inline", SnapAxis::Inline),
            ("both", SnapAxis::Both),
        ],
    )?;
    let mandatory = keyword(input, &[("mandatory", true), ("proximity", false)]).unwrap_or(false);
    Some(ScrollSnapType {
        axis: Some(axis),
        mandatory,
    })
}

fn parse_align(input: &mut Input<'_>) -> Option<SnapAlign> {
    keyword(
        input,
        &[
            ("none", SnapAlign::None),
            ("start", SnapAlign::Start),
            ("end", SnapAlign::End),
            ("center", SnapAlign::Center),
        ],
    )
}

/// `auto | <length-percentage [0,∞]>`.
pub(crate) fn parse_padding(input: &mut Input<'_>) -> Option<LPAuto> {
    if input.expect_ident("auto") {
        return Some(LPAuto::Auto);
    }
    parse_non_negative_lp(input).map(LPAuto::LP)
}

/// `<length>`.
pub(crate) fn parse_margin(input: &mut Input<'_>) -> Option<SpecifiedLP> {
    parse_length(input)
}

/// Parses a longhand of this module.
pub(crate) fn parse_longhand(id: LonghandId, value: &[ComponentValue]) -> Option<ScrollValue> {
    let mut input = Input::new(value);
    let i = &mut input;
    let v = match id {
        L::ScrollSnapType => ScrollValue::SnapType(parse_snap_type(i)?),
        L::ScrollSnapAlign => {
            let block = parse_align(i)?;
            let inline = parse_align(i).unwrap_or(block);
            ScrollValue::SnapAlign(ScrollSnapAlign { block, inline })
        }
        L::ScrollSnapStop => {
            ScrollValue::SnapStop(keyword(i, &[("normal", false), ("always", true)])?)
        }
        L::ScrollBehavior => ScrollValue::Behavior(keyword(
            i,
            &[
                ("auto", ScrollBehavior::Auto),
                ("smooth", ScrollBehavior::Smooth),
            ],
        )?),
        L::ScrollPaddingTop
        | L::ScrollPaddingRight
        | L::ScrollPaddingBottom
        | L::ScrollPaddingLeft
        | L::ScrollPaddingBlockStart
        | L::ScrollPaddingBlockEnd
        | L::ScrollPaddingInlineStart
        | L::ScrollPaddingInlineEnd => ScrollValue::Padding(parse_padding(i)?),
        _ => ScrollValue::Margin(parse_margin(i)?),
    };
    input.is_exhausted().then_some(v)
}

/// The values of a box shorthand: 1 to 4 values (top, right, bottom, left)
/// or, for a logical pair, 1 or 2 (start, end).
fn sides<T: Clone>(
    value: &[ComponentValue],
    max: usize,
    mut parse: impl FnMut(&mut Input<'_>) -> Option<T>,
) -> Option<Vec<T>> {
    let mut input = Input::new(value);
    let mut v = Vec::new();
    while v.len() < max
        && let Some(x) = input.try_parse(&mut parse)
    {
        v.push(x);
    }
    if !input.is_exhausted() || v.is_empty() {
        return None;
    }
    Some(match (max, v.len()) {
        (2, 1) => vec![v[0].clone(), v[0].clone()],
        (2, _) => v,
        (_, 1) => vec![v[0].clone(); 4],
        (_, 2) => vec![v[0].clone(), v[1].clone(), v[0].clone(), v[1].clone()],
        (_, 3) => vec![v[0].clone(), v[1].clone(), v[2].clone(), v[1].clone()],
        _ => v,
    })
}

/// Parses `scroll-padding`, `scroll-margin` and their logical pairs
/// (`ids`: the longhands in order).
pub(crate) fn parse_shorthand(
    ids: &[LonghandId],
    value: &[ComponentValue],
) -> Option<Vec<(LonghandId, SpecifiedValue)>> {
    let padding = matches!(
        ids.first(),
        Some(L::ScrollPaddingTop | L::ScrollPaddingBlockStart | L::ScrollPaddingInlineStart)
    );
    let vals: Vec<ScrollValue> = if padding {
        sides(value, ids.len(), |i| {
            parse_padding(i).map(ScrollValue::Padding)
        })?
    } else {
        sides(value, ids.len(), |i| {
            parse_margin(i).map(ScrollValue::Margin)
        })?
    };
    Some(
        ids.iter()
            .zip(vals)
            .map(|(id, v)| (*id, SpecifiedValue::Scroll(Box::new(v))))
            .collect(),
    )
}

/// Applies a specified value (logical longhands are physical by now).
pub(crate) fn apply(id: LonghandId, v: &ScrollValue, ctx: &Context, cv: &mut ComputedValues) {
    let s = Arc::make_mut(&mut cv.scroll);
    match (id, v) {
        (L::ScrollSnapType, ScrollValue::SnapType(t)) => s.snap_type = *t,
        (L::ScrollSnapAlign, ScrollValue::SnapAlign(a)) => s.snap_align = *a,
        (L::ScrollSnapStop, ScrollValue::SnapStop(a)) => s.snap_stop_always = *a,
        (L::ScrollBehavior, ScrollValue::Behavior(b)) => s.behavior = *b,
        (_, ScrollValue::Padding(p)) => {
            let v = match p {
                LPAuto::Auto => LengthPercentageAuto::Auto,
                LPAuto::LP(lp) => {
                    // (A negative `calc()` clamps to zero.)
                    let mut v = lp.compute(ctx);
                    if v.fraction == 0.0 {
                        v.px = v.px.max(0.0);
                    }
                    LengthPercentageAuto::LengthPercentage(v)
                }
            };
            match id {
                L::ScrollPaddingTop => s.padding.top = v,
                L::ScrollPaddingRight => s.padding.right = v,
                L::ScrollPaddingBottom => s.padding.bottom = v,
                L::ScrollPaddingLeft => s.padding.left = v,
                _ => {}
            }
        }
        (_, ScrollValue::Margin(m)) => {
            let LengthPercentage { px, .. } = m.compute(ctx);
            match id {
                L::ScrollMarginTop => s.margin.top = px,
                L::ScrollMarginRight => s.margin.right = px,
                L::ScrollMarginBottom => s.margin.bottom = px,
                L::ScrollMarginLeft => s.margin.left = px,
                _ => {}
            }
        }
        _ => {}
    }
}

/// Copies longhand `id` from `src` to `dst` (`inherit` / `initial`).
/// Returns whether `id` belongs to this module.
pub(crate) fn copy_field(id: LonghandId, src: &ComputedValues, dst: &mut ComputedValues) -> bool {
    if !is_scroll_longhand(id) {
        return false;
    }
    if Arc::ptr_eq(&src.scroll, &dst.scroll) {
        return true;
    }
    let s = &src.scroll;
    let d = Arc::make_mut(&mut dst.scroll);
    match id {
        L::ScrollSnapType => d.snap_type = s.snap_type,
        L::ScrollSnapAlign => d.snap_align = s.snap_align,
        L::ScrollSnapStop => d.snap_stop_always = s.snap_stop_always,
        L::ScrollBehavior => d.behavior = s.behavior,
        L::ScrollPaddingTop => d.padding.top = s.padding.top,
        L::ScrollPaddingRight => d.padding.right = s.padding.right,
        L::ScrollPaddingBottom => d.padding.bottom = s.padding.bottom,
        L::ScrollPaddingLeft => d.padding.left = s.padding.left,
        L::ScrollMarginTop => d.margin.top = s.margin.top,
        L::ScrollMarginRight => d.margin.right = s.margin.right,
        L::ScrollMarginBottom => d.margin.bottom = s.margin.bottom,
        L::ScrollMarginLeft => d.margin.left = s.margin.left,
        _ => {}
    }
    true
}

/// The canonical specified value of a declaration of one of this module's
/// properties as `element.style` reports it (`0` is `0px`, repeated sides
/// and the default `proximity` are omitted), or `None` when `property` is
/// not one of them or the value does not parse (`var()`, a CSS-wide
/// keyword: those stay as written).
pub fn specified_value(property: &str, value: &str) -> Option<String> {
    let values = rustomium_css_parser::parse_component_values(value).output;
    // The written components (a unitless zero is `0px`, keywords are
    // lowercase).
    let texts: Vec<String> = values
        .iter()
        .filter(|v| !matches!(v, ComponentValue::Token(Token::Whitespace, _)))
        .map(|v| match v {
            ComponentValue::Token(Token::Number(n), _) if n.f32() == 0.0 => "0px".to_owned(),
            ComponentValue::Token(Token::Ident(i), _) => i.to_ascii_lowercase(),
            v => rustomium_css_parser::serialize_component_values(std::slice::from_ref(v)),
        })
        .collect();
    if let Some(id) = LonghandId::from_name(property) {
        if !is_scroll_longhand(id) {
            return None;
        }
        return Some(match parse_longhand(id, &values)? {
            ScrollValue::SnapType(t) => t.to_css(),
            ScrollValue::SnapAlign(a) => a.to_css(),
            ScrollValue::SnapStop(a) => (if a { "always" } else { "normal" }).into(),
            ScrollValue::Behavior(ScrollBehavior::Auto) => "auto".into(),
            ScrollValue::Behavior(ScrollBehavior::Smooth) => "smooth".into(),
            ScrollValue::Padding(_) | ScrollValue::Margin(_) => texts.join(" "),
        });
    }
    let (count, padding) = match property {
        "scroll-padding" => (4, true),
        "scroll-margin" => (4, false),
        "scroll-padding-block" | "scroll-padding-inline" => (2, true),
        "scroll-margin-block" | "scroll-margin-inline" => (2, false),
        _ => return None,
    };
    if padding {
        sides(&values, count, parse_padding)?;
    } else {
        sides(&values, count, parse_margin)?;
    }
    let n = texts.len();
    if n == 0 || n > count {
        return None;
    }
    let t = |i: usize| texts[i].clone();
    let full: Vec<String> = match (count, n) {
        (2, 1) => vec![t(0), t(0)],
        (2, _) => vec![t(0), t(1)],
        (_, 1) => vec![t(0); 4],
        (_, 2) => vec![t(0), t(1), t(0), t(1)],
        (_, 3) => vec![t(0), t(1), t(2), t(1)],
        _ => vec![t(0), t(1), t(2), t(3)],
    };
    Some(box_text(&full))
}

/// One side of a box shorthand's specified value (`index`: top, right,
/// bottom, left, or start, end), canonical as [`specified_value`].
pub fn specified_side(shorthand: &str, value: &str, index: usize) -> Option<String> {
    let all = specified_value(shorthand, value)?;
    let parts: Vec<&str> = all.split(' ').collect();
    let count = if shorthand.ends_with("-block") || shorthand.ends_with("-inline") {
        2
    } else {
        4
    };
    Some(
        match (count, parts.len()) {
            (_, 1) => parts[0],
            (2, _) => parts[index.min(1)],
            (_, 2) => parts[index % 2],
            (_, 3) => parts[if index == 3 { 1 } else { index }],
            _ => parts[index],
        }
        .to_owned(),
    )
}

/// The shortest box shorthand text for its sides (top, right, bottom,
/// left, or start, end).
pub fn box_text(t: &[String]) -> String {
    if t.len() == 2 {
        return if t[0] == t[1] {
            t[0].clone()
        } else {
            format!("{} {}", t[0], t[1])
        };
    }
    if t[1] == t[3] {
        if t[0] == t[2] {
            if t[0] == t[1] {
                return t[0].clone();
            }
            return format!("{} {}", t[0], t[1]);
        }
        return format!("{} {} {}", t[0], t[1], t[2]);
    }
    t.join(" ")
}
