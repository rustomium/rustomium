//! Multi-column layout and fragmentation properties: `column-count`,
//! `column-width`, `column-height`, `column-rule-*`, `column-span`,
//! `column-fill`, the `columns` and `column-rule` shorthands, and the
//! break controls `break-before`, `break-after`, `break-inside`,
//! `orphans` and `widows`.
//!
//! - <https://drafts.csswg.org/css-multicol-1/>
//! - <https://drafts.csswg.org/css-multicol-2/#column-height> (`columns`'
//!   `/ <column-height>`)
//! - <https://drafts.csswg.org/css-break-3/#breaking-controls>
//!
//! `column-gap` is the shared gap property (`normal` is `1em` in a
//! multi-column container).

use rustomium_css_parser::{ComponentValue, Token};

use crate::color::{SpecifiedColor, parse_color};
use crate::computed::{BorderStyle, ComputedValues, Rgba};
use crate::input::Input;
use crate::properties::{LineWidth, LonghandId, SpecifiedValue};
use crate::values::{
    Context, SpecifiedInteger, SpecifiedLP, parse_integer, parse_length, parse_specified_integer,
};

use LonghandId as L;

/// `column-span`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColumnSpan {
    /// `none` (the initial value).
    #[default]
    None,
    /// `all`: a spanner across all columns.
    All,
    /// `auto` (css-multicol-2; laid out as `none`).
    Auto,
}

/// `column-fill`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColumnFill {
    /// `balance` (the initial value).
    #[default]
    Balance,
    /// `auto`: columns are filled in order.
    Auto,
    /// `balance-all`.
    BalanceAll,
}

/// `break-before` / `break-after`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub enum BreakBetween {
    #[default]
    Auto,
    Avoid,
    Always,
    All,
    AvoidPage,
    Page,
    Left,
    Right,
    Recto,
    Verso,
    AvoidColumn,
    Column,
    AvoidRegion,
    Region,
}

/// `break-inside`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub enum BreakInside {
    #[default]
    Auto,
    Avoid,
    AvoidPage,
    AvoidColumn,
    AvoidRegion,
}

const BETWEEN: &[(&str, BreakBetween)] = &[
    ("auto", BreakBetween::Auto),
    ("avoid", BreakBetween::Avoid),
    ("always", BreakBetween::Always),
    ("all", BreakBetween::All),
    ("avoid-page", BreakBetween::AvoidPage),
    ("page", BreakBetween::Page),
    ("left", BreakBetween::Left),
    ("right", BreakBetween::Right),
    ("recto", BreakBetween::Recto),
    ("verso", BreakBetween::Verso),
    ("avoid-column", BreakBetween::AvoidColumn),
    ("column", BreakBetween::Column),
    ("avoid-region", BreakBetween::AvoidRegion),
    ("region", BreakBetween::Region),
];

const INSIDE: &[(&str, BreakInside)] = &[
    ("auto", BreakInside::Auto),
    ("avoid", BreakInside::Avoid),
    ("avoid-page", BreakInside::AvoidPage),
    ("avoid-column", BreakInside::AvoidColumn),
    ("avoid-region", BreakInside::AvoidRegion),
];

const RULE_STYLES: &[(&str, BorderStyle)] = &[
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
];

fn name_of<T: PartialEq + Copy>(table: &[(&'static str, T)], v: T) -> &'static str {
    table
        .iter()
        .find(|(_, x)| *x == v)
        .map_or("auto", |(n, _)| n)
}

impl BreakBetween {
    /// The keyword.
    pub fn name(self) -> &'static str {
        name_of(BETWEEN, self)
    }

    /// A forced break between columns (`column`, and the page values,
    /// which break columns too, css-break-3 §3.1).
    pub fn forces_column_break(self) -> bool {
        matches!(
            self,
            BreakBetween::Column
                | BreakBetween::Always
                | BreakBetween::All
                | BreakBetween::Page
                | BreakBetween::Left
                | BreakBetween::Right
                | BreakBetween::Recto
                | BreakBetween::Verso
        )
    }

    /// Breaks between columns are avoided here.
    pub fn avoids_column_break(self) -> bool {
        matches!(self, BreakBetween::Avoid | BreakBetween::AvoidColumn)
    }

    /// A forced break between pages (paged media without columns:
    /// `always` and `all` break the page, css-break-3 §3.1; `column`
    /// does not).
    pub fn forces_page_break(self) -> bool {
        matches!(
            self,
            BreakBetween::Always
                | BreakBetween::All
                | BreakBetween::Page
                | BreakBetween::Left
                | BreakBetween::Right
                | BreakBetween::Recto
                | BreakBetween::Verso
        )
    }

    /// Breaks between pages are avoided here.
    pub fn avoids_page_break(self) -> bool {
        matches!(self, BreakBetween::Avoid | BreakBetween::AvoidPage)
    }
}

impl BreakInside {
    /// The keyword.
    pub fn name(self) -> &'static str {
        name_of(INSIDE, self)
    }

    /// Breaks between columns inside the box are avoided.
    pub fn avoids_column_break(self) -> bool {
        matches!(self, BreakInside::Avoid | BreakInside::AvoidColumn)
    }

    /// Breaks between pages inside the box are avoided.
    pub fn avoids_page_break(self) -> bool {
        matches!(self, BreakInside::Avoid | BreakInside::AvoidPage)
    }
}

/// Computed multi-column and break properties.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Multicol {
    /// `column-count` (`None` is `auto`).
    pub count: Option<u32>,
    /// `column-width` in px (`None` is `auto`).
    pub width: Option<f32>,
    /// `column-height` in px (`None` is `auto`).
    pub height: Option<f32>,
    /// `column-rule-style`.
    pub rule_style: BorderStyle,
    /// `column-rule-width` in px, as specified (see
    /// [`Multicol::used_rule_width`]).
    pub rule_width: f32,
    /// `column-rule-color` (`None` is `currentcolor`).
    pub rule_color: Option<Rgba>,
    /// `column-span`.
    pub span: ColumnSpan,
    /// `column-fill`.
    pub fill: ColumnFill,
    /// `break-before`.
    pub break_before: BreakBetween,
    /// `break-after`.
    pub break_after: BreakBetween,
    /// `break-inside`.
    pub break_inside: BreakInside,
    /// `orphans` *(inherited)*.
    pub orphans: u32,
    /// `widows` *(inherited)*.
    pub widows: u32,
}

impl Default for Multicol {
    fn default() -> Self {
        Multicol {
            count: None,
            width: None,
            height: None,
            rule_style: BorderStyle::None,
            rule_width: 3.0,
            rule_color: None,
            span: ColumnSpan::None,
            fill: ColumnFill::Balance,
            break_before: BreakBetween::Auto,
            break_after: BreakBetween::Auto,
            break_inside: BreakInside::Auto,
            orphans: 2,
            widows: 2,
        }
    }
}

impl Multicol {
    /// Initial values, with the inherited ones of `parent`.
    pub fn inherit(parent: &Multicol) -> Multicol {
        Multicol {
            orphans: parent.orphans,
            widows: parent.widows,
            ..Multicol::default()
        }
    }

    /// Whether the element is a multi-column container (when it is a
    /// block container): `column-count` or `column-width` is not `auto`.
    pub fn is_multicol(&self) -> bool {
        self.count.is_some() || self.width.is_some()
    }

    /// The used rule width: 0 for `none` and `hidden`.
    pub fn used_rule_width(&self) -> f32 {
        match self.rule_style {
            BorderStyle::None | BorderStyle::Hidden => 0.0,
            _ => self.rule_width,
        }
    }
}

/// A specified multi-column or break longhand.
#[derive(Debug, Clone, PartialEq)]
pub enum MulticolValue {
    /// `column-count` (`None` is `auto`).
    Count(Option<u32>),
    /// `column-width` / `column-height` (`None` is `auto`).
    Length(Option<SpecifiedLP>),
    /// `column-rule-style`.
    RuleStyle(BorderStyle),
    /// `column-rule-width`.
    RuleWidth(LineWidth),
    /// `column-rule-color`.
    RuleColor(SpecifiedColor),
    /// `column-span`.
    Span(ColumnSpan),
    /// `column-fill`.
    Fill(ColumnFill),
    /// `break-before` / `break-after`.
    Between(BreakBetween),
    /// `break-inside`.
    Inside(BreakInside),
    /// `orphans` / `widows` (`<integer [1,∞]>`).
    Lines(SpecifiedInteger),
}

/// Whether `id` is parsed here.
pub(crate) fn is_multicol_longhand(id: LonghandId) -> bool {
    matches!(
        id,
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
            | L::Widows
    )
}

/// The `columns` shorthand's longhands.
pub(crate) const COLUMNS_LONGHANDS: &[LonghandId] =
    &[L::ColumnWidth, L::ColumnCount, L::ColumnHeight];

/// The `column-rule` shorthand's longhands.
pub(crate) const COLUMN_RULE_LONGHANDS: &[LonghandId] =
    &[L::ColumnRuleWidth, L::ColumnRuleStyle, L::ColumnRuleColor];

fn keyword<T: Copy>(input: &mut Input<'_>, table: &[(&str, T)]) -> Option<T> {
    input.try_parse(|i| {
        let id = i.ident()?;
        table
            .iter()
            .find(|(n, _)| id.eq_ignore_ascii_case(n))
            .map(|(_, v)| *v)
    })
}

fn parse_auto(input: &mut Input<'_>) -> bool {
    input
        .try_parse(|i| i.expect_ident("auto").then_some(()))
        .is_some()
}

/// `<integer [1,∞]>`.
fn parse_count(input: &mut Input<'_>) -> Option<u32> {
    input.try_parse(|i| u32::try_from(parse_integer(i)?).ok().filter(|&n| n >= 1))
}

/// A non-negative `<length>`.
fn parse_column_length(input: &mut Input<'_>) -> Option<SpecifiedLP> {
    input.try_parse(|i| parse_length(i).filter(|l| !l.is_negative()))
}

fn parse_rule_width(input: &mut Input<'_>) -> Option<LineWidth> {
    if let Some(k) = keyword(input, &[("thin", 0u8), ("medium", 1), ("thick", 2)]) {
        return Some(match k {
            0 => LineWidth::Thin,
            1 => LineWidth::Medium,
            _ => LineWidth::Thick,
        });
    }
    parse_column_length(input).map(LineWidth::Length)
}

/// Parses a longhand.
pub(crate) fn parse_longhand(id: LonghandId, value: &[ComponentValue]) -> Option<MulticolValue> {
    let mut input = Input::new(value);
    let i = &mut input;
    let v = match id {
        L::ColumnCount => {
            if parse_auto(i) {
                MulticolValue::Count(None)
            } else {
                MulticolValue::Count(Some(parse_count(i)?))
            }
        }
        L::ColumnWidth | L::ColumnHeight => {
            if parse_auto(i) {
                MulticolValue::Length(None)
            } else {
                MulticolValue::Length(Some(parse_column_length(i)?))
            }
        }
        L::ColumnRuleStyle => MulticolValue::RuleStyle(keyword(i, RULE_STYLES)?),
        L::ColumnRuleWidth => MulticolValue::RuleWidth(parse_rule_width(i)?),
        L::ColumnRuleColor => MulticolValue::RuleColor(i.try_parse(parse_color)?),
        L::ColumnSpan => MulticolValue::Span(keyword(
            i,
            &[
                ("none", ColumnSpan::None),
                ("all", ColumnSpan::All),
                ("auto", ColumnSpan::Auto),
            ],
        )?),
        L::ColumnFill => MulticolValue::Fill(keyword(
            i,
            &[
                ("balance", ColumnFill::Balance),
                ("auto", ColumnFill::Auto),
                ("balance-all", ColumnFill::BalanceAll),
            ],
        )?),
        L::BreakBefore | L::BreakAfter => MulticolValue::Between(keyword(i, BETWEEN)?),
        L::BreakInside => MulticolValue::Inside(keyword(i, INSIDE)?),
        L::Orphans | L::Widows => MulticolValue::Lines(i.try_parse(|i| {
            parse_specified_integer(i)
                .filter(|v| !matches!(v, SpecifiedInteger::Value(n) if *n < 1))
        })?),
        _ => return None,
    };
    input.is_exhausted().then_some(v)
}

/// The parts of a `columns` value: width, count and height (each `None`
/// when `auto` or omitted).
type ColumnsParts = (Option<SpecifiedLP>, Option<u32>, Option<SpecifiedLP>);

/// Parses `columns`: `<'column-width'> || <'column-count'> [ /
/// <'column-height'> ]?`.
fn parse_columns(value: &[ComponentValue]) -> Option<ColumnsParts> {
    let mut input = Input::new(value);
    let (mut width, mut count) = (None, None);
    // How many of the two were given (`auto` counts as either).
    let mut given = 0;
    while given < 2 && !input.is_exhausted() {
        if input.peek().is_some_and(|v| v.is_delim('/')) {
            break;
        }
        let ok = parse_auto(&mut input)
            || (width.is_none()
                && parse_column_length(&mut input)
                    .map(|w| width = Some(w))
                    .is_some())
            || (count.is_none() && parse_count(&mut input).map(|c| count = Some(c)).is_some());
        if !ok {
            return None;
        }
        given += 1;
    }
    if given == 0 {
        return None;
    }
    let mut height = None;
    if input.delim('/') && !parse_auto(&mut input) {
        height = Some(parse_column_length(&mut input)?);
    }
    input.is_exhausted().then_some((width, count, height))
}

/// Parses `column-rule`: `<'column-rule-width'> || <'column-rule-style'>
/// || <'column-rule-color'>`.
fn parse_column_rule(
    value: &[ComponentValue],
) -> Option<(
    Option<LineWidth>,
    Option<BorderStyle>,
    Option<SpecifiedColor>,
)> {
    let mut input = Input::new(value);
    let (mut width, mut style, mut color) = (None, None, None);
    while !input.is_exhausted() {
        if width.is_none()
            && let Some(w) = parse_rule_width(&mut input)
        {
            width = Some(w);
            continue;
        }
        if style.is_none()
            && let Some(s) = keyword(&mut input, RULE_STYLES)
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
        return None;
    }
    (width.is_some() || style.is_some() || color.is_some()).then_some((width, style, color))
}

fn value(v: MulticolValue) -> SpecifiedValue {
    SpecifiedValue::Multicol(Box::new(v))
}

/// Parses the `columns` or `column-rule` shorthand.
pub(crate) fn parse_shorthand(
    columns: bool,
    value: &[ComponentValue],
) -> Option<Vec<(LonghandId, SpecifiedValue)>> {
    if columns {
        let (w, c, h) = parse_columns(value)?;
        return Some(vec![
            (L::ColumnWidth, self::value(MulticolValue::Length(w))),
            (L::ColumnCount, self::value(MulticolValue::Count(c))),
            (L::ColumnHeight, self::value(MulticolValue::Length(h))),
        ]);
    }
    let (w, s, c) = parse_column_rule(value)?;
    Some(vec![
        (
            L::ColumnRuleWidth,
            self::value(MulticolValue::RuleWidth(w.unwrap_or(LineWidth::Medium))),
        ),
        (
            L::ColumnRuleStyle,
            self::value(MulticolValue::RuleStyle(s.unwrap_or(BorderStyle::None))),
        ),
        (
            L::ColumnRuleColor,
            self::value(MulticolValue::RuleColor(
                c.unwrap_or(SpecifiedColor::CurrentColor),
            )),
        ),
    ])
}

/// Applies a specified value.
pub(crate) fn apply(
    id: LonghandId,
    v: &MulticolValue,
    ctx: &Context,
    scheme: crate::computed::ColorScheme,
    cv: &mut ComputedValues,
) {
    let m = &mut cv.multicol;
    match (id, v) {
        (L::ColumnCount, MulticolValue::Count(c)) => m.count = *c,
        (L::ColumnWidth, MulticolValue::Length(l)) => {
            m.width = l.as_ref().map(|l| l.compute(ctx).px.max(0.0));
        }
        (L::ColumnHeight, MulticolValue::Length(l)) => {
            m.height = l.as_ref().map(|l| l.compute(ctx).px.max(0.0));
        }
        (L::ColumnRuleStyle, MulticolValue::RuleStyle(s)) => m.rule_style = *s,
        (L::ColumnRuleWidth, MulticolValue::RuleWidth(w)) => {
            m.rule_width = match w {
                LineWidth::Thin => ctx.zoom,
                LineWidth::Medium => 3.0 * ctx.zoom,
                LineWidth::Thick => 5.0 * ctx.zoom,
                LineWidth::Length(l) => l.compute(ctx).px.max(0.0),
            };
        }
        (L::ColumnRuleColor, MulticolValue::RuleColor(c)) => {
            cv.multicol.rule_color = match c {
                SpecifiedColor::CurrentColor => None,
                c => Some(c.to_rgba(cv.color, scheme)),
            };
        }
        (L::ColumnSpan, MulticolValue::Span(s)) => m.span = *s,
        (L::ColumnFill, MulticolValue::Fill(f)) => m.fill = *f,
        (L::BreakBefore, MulticolValue::Between(b)) => m.break_before = *b,
        (L::BreakAfter, MulticolValue::Between(b)) => m.break_after = *b,
        (L::BreakInside, MulticolValue::Inside(b)) => m.break_inside = *b,
        // (A math function out of the range is clamped into it.)
        (L::Orphans, MulticolValue::Lines(n)) => m.orphans = n.compute(ctx).max(1) as u32,
        (L::Widows, MulticolValue::Lines(n)) => m.widows = n.compute(ctx).max(1) as u32,
        _ => {}
    }
}

/// Copies a longhand's computed value (for `inherit` / `initial`).
pub(crate) fn copy_field(id: LonghandId, src: &ComputedValues, dst: &mut ComputedValues) -> bool {
    let (s, d) = (&src.multicol, &mut dst.multicol);
    match id {
        L::ColumnCount => d.count = s.count,
        L::ColumnWidth => d.width = s.width,
        L::ColumnHeight => d.height = s.height,
        L::ColumnRuleStyle => d.rule_style = s.rule_style,
        L::ColumnRuleWidth => d.rule_width = s.rule_width,
        L::ColumnRuleColor => d.rule_color = s.rule_color,
        L::ColumnSpan => d.span = s.span,
        L::ColumnFill => d.fill = s.fill,
        L::BreakBefore => d.break_before = s.break_before,
        L::BreakAfter => d.break_after = s.break_after,
        L::BreakInside => d.break_inside = s.break_inside,
        L::Orphans => d.orphans = s.orphans,
        L::Widows => d.widows = s.widows,
        _ => return false,
    }
    true
}

fn px(v: f32) -> String {
    let r = (crate::values::unzoom(v) * 100.0).round() / 100.0;
    if r == r.trunc() && r.abs() < 1e9 {
        format!("{}px", r as i64)
    } else {
        format!("{r}px")
    }
}

fn style_name(s: BorderStyle) -> &'static str {
    name_of(RULE_STYLES, s)
}

/// The resolved values (`getComputedStyle()`) of the properties here.
pub fn serialize_computed(cv: &ComputedValues, p: &mut impl FnMut(&str, String)) {
    let m = &cv.multicol;
    let count = m.count.map_or("auto".to_owned(), |c| c.to_string());
    let width = m.width.map_or("auto".to_owned(), px);
    let height = m.height.map(px);
    p("column-count", count.clone());
    p("column-width", width.clone());
    p(
        "column-height",
        height.clone().unwrap_or_else(|| "auto".into()),
    );
    let mut columns = match (m.width, m.count) {
        (None, None) => "auto".to_owned(),
        (Some(_), None) => width,
        (None, Some(_)) => count,
        (Some(_), Some(_)) => format!("{width} {count}"),
    };
    if let Some(h) = height {
        columns = format!("{columns} / {h}");
    }
    p("columns", columns);
    let color = crate::color::serialize_computed(&crate::color::AbsoluteColor::from_rgba(
        m.rule_color.unwrap_or(cv.color),
    ));
    let width = px(m.rule_width);
    p("column-rule-width", width.clone());
    p("column-rule-style", style_name(m.rule_style).into());
    p("column-rule-color", color.clone());
    p(
        "column-rule",
        if m.rule_style == BorderStyle::None {
            format!("{width} {color}")
        } else {
            format!("{width} {} {color}", style_name(m.rule_style))
        },
    );
    p(
        "column-span",
        match m.span {
            ColumnSpan::None => "none",
            ColumnSpan::All => "all",
            ColumnSpan::Auto => "auto",
        }
        .into(),
    );
    p(
        "column-fill",
        match m.fill {
            ColumnFill::Balance => "balance",
            ColumnFill::Auto => "auto",
            ColumnFill::BalanceAll => "balance-all",
        }
        .into(),
    );
    p("break-before", m.break_before.name().into());
    p("break-after", m.break_after.name().into());
    p("break-inside", m.break_inside.name().into());
    for (name, value) in [
        ("page-break-before", m.break_before.name()),
        ("page-break-after", m.break_after.name()),
        ("page-break-inside", m.break_inside.name()),
    ] {
        p(
            name,
            legacy_page_break_from(value).unwrap_or_default().into(),
        );
    }
    p("orphans", m.orphans.to_string());
    p("widows", m.widows.to_string());
}

/// The longhand of legacy shorthand `page-break-before`/`-after`/`-inside`
/// (CSS Fragmentation 3 §3.4).
pub fn legacy_page_break_longhand(name: &str) -> Option<LonghandId> {
    match name {
        "page-break-before" => Some(L::BreakBefore),
        "page-break-after" => Some(L::BreakAfter),
        "page-break-inside" => Some(L::BreakInside),
        _ => None,
    }
}

/// The longhand value a legacy `page-break-*` keyword sets (`always` is
/// `page`); `None` for keywords it does not take.
pub fn legacy_page_break_to(longhand: LonghandId, keyword: &str) -> Option<&'static str> {
    let k = keyword.trim().to_ascii_lowercase();
    match (longhand, k.as_str()) {
        (L::BreakInside, "auto") => Some("auto"),
        (L::BreakInside, "avoid") => Some("avoid"),
        (L::BreakInside, _) => None,
        (_, "always") => Some("page"),
        (_, "auto") => Some("auto"),
        (_, "avoid") => Some("avoid"),
        (_, "left") => Some("left"),
        (_, "right") => Some("right"),
        _ => None,
    }
}

/// The legacy `page-break-*` value of a `break-*` value (`page` is
/// `always`); `None` when the legacy shorthand cannot express it.
pub fn legacy_page_break_from(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "page" => Some("always"),
        "auto" => Some("auto"),
        "avoid" => Some("avoid"),
        "left" => Some("left"),
        "right" => Some("right"),
        _ => None,
    }
}

/// Parses legacy shorthand `page-break-*` (for `longhand`).
pub(crate) fn parse_legacy_page_break(
    longhand: LonghandId,
    value: &[ComponentValue],
) -> Option<Vec<(LonghandId, SpecifiedValue)>> {
    let t = texts(value);
    let [(k, ComponentValue::Token(Token::Ident(_), _))] = t.as_slice() else {
        return None;
    };
    let mapped = legacy_page_break_to(longhand, k)?;
    let v = if longhand == L::BreakInside {
        MulticolValue::Inside(INSIDE.iter().find(|(n, _)| *n == mapped)?.1)
    } else {
        MulticolValue::Between(BETWEEN.iter().find(|(n, _)| *n == mapped)?.1)
    };
    Some(vec![(longhand, self::value(v))])
}

/// The written components of a value (a unitless zero is `0px`, keywords
/// are lowercase), without white space.
fn texts(values: &[ComponentValue]) -> Vec<(String, &ComponentValue)> {
    values
        .iter()
        .filter(|v| !matches!(v, ComponentValue::Token(Token::Whitespace, _)))
        .map(|v| {
            let t = match v {
                ComponentValue::Token(Token::Ident(i), _) => i.to_ascii_lowercase(),
                v => rustomium_css_parser::serialize_component_values(std::slice::from_ref(v)),
            };
            (t, v)
        })
        .collect()
}

/// The canonical specified value (CSSOM) of `property` written as
/// `value`, for the shorthands and longhands here whose serialization is
/// not the text as written; `None` for other properties and values that
/// do not parse (`var()`, CSS-wide keywords stay as written).
pub fn specified_value(property: &str, value: &str) -> Option<String> {
    let values = rustomium_css_parser::parse_component_values(value).output;
    match property {
        "columns" => {
            parse_columns(&values)?;
            let (mut width, mut count, mut height) = (None, None, None);
            let mut after_slash = false;
            for (t, v) in texts(&values) {
                if t == "/" {
                    after_slash = true;
                    continue;
                }
                if t == "auto" {
                    continue;
                }
                let is_count = {
                    let one = [v.clone()];
                    let mut i = Input::new(&one);
                    !after_slash && parse_count(&mut i).is_some() && i.is_exhausted()
                };
                let t = if matches!(v, ComponentValue::Token(Token::Number(n), _) if n.f32() == 0.0)
                    && !is_count
                {
                    "0px".to_owned()
                } else {
                    t
                };
                if after_slash {
                    height = Some(t);
                } else if is_count && count.is_none() {
                    count = Some(t);
                } else {
                    width = Some(t);
                }
            }
            let mut parts: Vec<String> = [width, count].into_iter().flatten().collect();
            if parts.is_empty() {
                parts.push("auto".into());
            }
            if let Some(h) = height {
                parts.push("/".into());
                parts.push(h);
            }
            Some(parts.join(" "))
        }
        "column-rule" => {
            let (w, s, c) = parse_column_rule(&values)?;
            let mut parts = Vec::new();
            let (mut wt, mut st, mut ct) = (None, None, None);
            for (t, v) in texts(&values) {
                let one = [v.clone()];
                if parse_rule_width(&mut Input::new(&one)).is_some() && wt.is_none() {
                    wt = Some(if matches!(v, ComponentValue::Token(Token::Number(_), _)) {
                        "0px".to_owned()
                    } else {
                        t
                    });
                } else if keyword(&mut Input::new(&one), RULE_STYLES).is_some() && st.is_none() {
                    st = Some(t);
                } else {
                    ct = Some(t);
                }
            }
            if !matches!(w, None | Some(LineWidth::Medium)) {
                parts.extend(wt);
            }
            if !matches!(s, None | Some(BorderStyle::None)) {
                parts.extend(st);
            }
            if !matches!(c, None | Some(SpecifiedColor::CurrentColor)) {
                parts.extend(ct.map(|t| {
                    crate::color::specified_color_value("column-rule-color", &t).unwrap_or(t)
                }));
            }
            if parts.is_empty() {
                parts.push("medium".into());
            }
            Some(parts.join(" "))
        }
        _ => {
            let id = LonghandId::from_name(property).filter(|&id| is_multicol_longhand(id))?;
            let v = parse_longhand(id, &values)?;
            let t: Vec<String> = texts(&values).into_iter().map(|(t, _)| t).collect();
            Some(match v {
                // A unitless zero is `0px`.
                MulticolValue::Length(Some(_)) | MulticolValue::RuleWidth(LineWidth::Length(_))
                    if t.len() == 1 && t[0] == "0" =>
                {
                    "0px".into()
                }
                MulticolValue::RuleColor(_) => {
                    crate::color::specified_color_value(property, value)?
                }
                _ => t.join(" "),
            })
        }
    }
}

/// The value of longhand `name` of a `columns` or `column-rule`
/// declaration (read with `decl`), as CSSOM serializes it.
pub fn cssom_value(
    name: &str,
    decl: impl Fn(&str) -> Option<(String, bool)>,
) -> Option<(String, bool)> {
    let id = LonghandId::from_name(name)?;
    let (sh, columns) = if COLUMNS_LONGHANDS.contains(&id) {
        ("columns", true)
    } else if COLUMN_RULE_LONGHANDS.contains(&id) {
        ("column-rule", false)
    } else {
        return None;
    };
    let (text, important) = decl(sh)?;
    if crate::properties::CssWide::from_ident(text.trim()).is_some() {
        return Some((text.trim().to_ascii_lowercase(), important));
    }
    let values = rustomium_css_parser::parse_component_values(&text).output;
    if columns {
        parse_columns(&values)?;
        let canon = specified_value("columns", &text)?;
        let (main, height) = match canon.split_once(" / ") {
            Some((m, h)) => (m.to_owned(), Some(h.to_owned())),
            None => (canon, None),
        };
        let parts: Vec<&str> = main.split(' ').filter(|p| *p != "auto").collect();
        let is_count = |p: &str| p.parse::<u32>().is_ok();
        let v = match id {
            L::ColumnCount => parts.iter().find(|p| is_count(p)).map(|s| s.to_string()),
            L::ColumnWidth => parts.iter().find(|p| !is_count(p)).map(|s| s.to_string()),
            _ => height,
        };
        return Some((v.unwrap_or_else(|| "auto".into()), important));
    }
    let (w, s, c) = parse_column_rule(&values)?;
    let mut width = "medium".to_owned();
    let mut color = "currentcolor".to_owned();
    for (t, v) in texts(&values) {
        let one = [v.clone()];
        if parse_rule_width(&mut Input::new(&one)).is_some() && w.is_some() {
            width = if matches!(v, ComponentValue::Token(Token::Number(_), _)) {
                "0px".into()
            } else {
                t
            };
        } else if keyword(&mut Input::new(&one), RULE_STYLES).is_none() && c.is_some() {
            color = crate::color::specified_color_value("column-rule-color", &t).unwrap_or(t);
        }
    }
    let v = match id {
        L::ColumnRuleWidth => width,
        L::ColumnRuleStyle => style_name(s.unwrap_or(BorderStyle::None)).into(),
        _ => color,
    };
    Some((v, important))
}
