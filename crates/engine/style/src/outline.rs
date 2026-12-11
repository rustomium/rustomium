//! Outlines: `outline-style`, `outline-width`, `outline-color`,
//! `outline-offset` and the `outline` shorthand.
//!
//! <https://drafts.csswg.org/css-ui-4/#outline-props>
//!
//! `outline-style: auto` is the focus ring drawn by the embedder (the UA
//! sheet sets it on `:focus-visible`); `outline: none` turns it off. The
//! other styles are painted like a border around the border box.

use rustomium_css_parser::ComponentValue;

use crate::color::{SpecifiedColor, parse_color};
use crate::computed::{BorderStyle, ComputedValues, Rgba};
use crate::input::Input;
use crate::properties::{LineWidth, LonghandId, SpecifiedValue};
use crate::values::{Context, SpecifiedLP, parse_length};

/// Computed `outline-style`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutlineStyle {
    /// `none` (the initial value).
    #[default]
    None,
    /// `auto`: the platform focus ring.
    Auto,
    /// A border style (`solid`, `dashed`, …; `hidden` is invalid).
    Border(BorderStyle),
}

/// Computed outline properties.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Outline {
    /// `outline-style`.
    pub style: OutlineStyle,
    /// `outline-width` in px (as specified; [`Outline::used_width`] is 0
    /// when the style is `none`).
    pub width: f32,
    /// `outline-color` (`None` is `currentcolor` / `auto`).
    pub color: Option<Rgba>,
    /// `outline-offset` in px.
    pub offset: f32,
}

impl Default for Outline {
    fn default() -> Self {
        Outline {
            style: OutlineStyle::None,
            width: 3.0,
            color: None,
            offset: 0.0,
        }
    }
}

impl Outline {
    /// The used width: 0 for `none`.
    pub fn used_width(&self) -> f32 {
        match self.style {
            OutlineStyle::None => 0.0,
            _ => self.width,
        }
    }
}

/// A specified outline longhand.
#[derive(Debug, Clone, PartialEq)]
pub enum OutlineValue {
    /// `outline-style`.
    Style(OutlineStyle),
    /// `outline-width`.
    Width(LineWidth),
    /// `outline-color` (`None` is `auto`).
    Color(Option<SpecifiedColor>),
    /// `outline-offset`.
    Offset(SpecifiedLP),
}

/// Whether `id` is an outline longhand.
pub(crate) fn is_outline_longhand(id: LonghandId) -> bool {
    matches!(
        id,
        LonghandId::OutlineStyle
            | LonghandId::OutlineWidth
            | LonghandId::OutlineColor
            | LonghandId::OutlineOffset
    )
}

/// The `outline` shorthand's longhands.
pub(crate) const OUTLINE_LONGHANDS: &[LonghandId] = &[
    LonghandId::OutlineColor,
    LonghandId::OutlineStyle,
    LonghandId::OutlineWidth,
];

fn parse_style(input: &mut Input<'_>) -> Option<OutlineStyle> {
    input.try_parse(|i| {
        let id = i.ident()?.to_ascii_lowercase();
        Some(match id.as_str() {
            "none" => OutlineStyle::None,
            "auto" => OutlineStyle::Auto,
            "dotted" => OutlineStyle::Border(BorderStyle::Dotted),
            "dashed" => OutlineStyle::Border(BorderStyle::Dashed),
            "solid" => OutlineStyle::Border(BorderStyle::Solid),
            "double" => OutlineStyle::Border(BorderStyle::Double),
            "groove" => OutlineStyle::Border(BorderStyle::Groove),
            "ridge" => OutlineStyle::Border(BorderStyle::Ridge),
            "inset" => OutlineStyle::Border(BorderStyle::Inset),
            "outset" => OutlineStyle::Border(BorderStyle::Outset),
            _ => return None,
        })
    })
}

fn parse_width(input: &mut Input<'_>) -> Option<LineWidth> {
    input.try_parse(|i| {
        if let Some(id) = i.try_parse(|i| i.ident().map(str::to_ascii_lowercase)) {
            return match id.as_str() {
                "thin" => Some(LineWidth::Thin),
                "medium" => Some(LineWidth::Medium),
                "thick" => Some(LineWidth::Thick),
                _ => None,
            };
        }
        parse_length(i)
            .filter(|l| !l.is_negative())
            .map(LineWidth::Length)
    })
}

fn parse_outline_color(input: &mut Input<'_>) -> Option<Option<SpecifiedColor>> {
    if input
        .try_parse(|i| i.expect_ident("auto").then_some(()))
        .is_some()
    {
        return Some(None);
    }
    // `invert` is allowed by CSS 2 and treated as currentcolor.
    if input
        .try_parse(|i| i.expect_ident("invert").then_some(()))
        .is_some()
    {
        return Some(None);
    }
    input.try_parse(parse_color).map(Some)
}

/// Parses an outline longhand.
pub(crate) fn parse_longhand(id: LonghandId, value: &[ComponentValue]) -> Option<OutlineValue> {
    let mut input = Input::new(value);
    let v = match id {
        LonghandId::OutlineStyle => OutlineValue::Style(parse_style(&mut input)?),
        LonghandId::OutlineWidth => OutlineValue::Width(parse_width(&mut input)?),
        LonghandId::OutlineColor => OutlineValue::Color(parse_outline_color(&mut input)?),
        LonghandId::OutlineOffset => OutlineValue::Offset(parse_length(&mut input)?),
        _ => return None,
    };
    input.is_exhausted().then_some(v)
}

/// Parses the `outline` shorthand (`<color> || <style> || <width>`).
pub(crate) fn parse_shorthand(
    value: &[ComponentValue],
) -> Option<Vec<(LonghandId, SpecifiedValue)>> {
    let mut input = Input::new(value);
    let (mut color, mut style, mut width) = (None, None, None);
    while !input.is_exhausted() {
        if style.is_none()
            && let Some(s) = parse_style(&mut input)
        {
            style = Some(s);
            continue;
        }
        if width.is_none()
            && let Some(w) = parse_width(&mut input)
        {
            width = Some(w);
            continue;
        }
        if color.is_none()
            && let Some(c) = parse_outline_color(&mut input)
        {
            color = Some(c);
            continue;
        }
        return None;
    }
    let v = |o: OutlineValue| SpecifiedValue::Outline(Box::new(o));
    Some(vec![
        (
            LonghandId::OutlineColor,
            v(OutlineValue::Color(color.unwrap_or(None))),
        ),
        (
            LonghandId::OutlineStyle,
            v(OutlineValue::Style(style.unwrap_or(OutlineStyle::None))),
        ),
        (
            LonghandId::OutlineWidth,
            v(OutlineValue::Width(width.unwrap_or(LineWidth::Medium))),
        ),
    ])
}

/// Applies a specified value.
pub(crate) fn apply(
    id: LonghandId,
    v: &OutlineValue,
    ctx: &Context,
    scheme: crate::computed::ColorScheme,
    cv: &mut ComputedValues,
) {
    match (id, v) {
        (LonghandId::OutlineStyle, OutlineValue::Style(s)) => cv.outline.style = *s,
        (LonghandId::OutlineWidth, OutlineValue::Width(w)) => {
            cv.outline.width = match w {
                LineWidth::Thin => ctx.zoom,
                LineWidth::Medium => 3.0 * ctx.zoom,
                LineWidth::Thick => 5.0 * ctx.zoom,
                LineWidth::Length(l) => l.compute(ctx).px.max(0.0),
            };
        }
        (LonghandId::OutlineColor, OutlineValue::Color(c)) => {
            cv.outline.color = match c {
                None | Some(SpecifiedColor::CurrentColor) => None,
                Some(c) => Some(c.to_rgba(cv.color, scheme)),
            };
        }
        (LonghandId::OutlineOffset, OutlineValue::Offset(l)) => {
            cv.outline.offset = l.compute(ctx).px;
        }
        _ => {}
    }
}

/// Copies a longhand's computed value (for `inherit` / `initial`).
pub(crate) fn copy_field(id: LonghandId, src: &ComputedValues, dst: &mut ComputedValues) -> bool {
    match id {
        LonghandId::OutlineStyle => dst.outline.style = src.outline.style,
        LonghandId::OutlineWidth => dst.outline.width = src.outline.width,
        LonghandId::OutlineColor => dst.outline.color = src.outline.color,
        LonghandId::OutlineOffset => dst.outline.offset = src.outline.offset,
        _ => return false,
    }
    true
}
