//! Text truncation: `text-overflow`, line clamping (`max-lines`,
//! `block-ellipsis`, `continue` and the `line-clamp` /
//! `-webkit-line-clamp` shorthands) and the legacy `-webkit-box-orient`.
//!
//! - <https://drafts.csswg.org/css-overflow-4/#text-overflow>
//! - <https://drafts.csswg.org/css-overflow-4/#line-clamp>
//! - <https://drafts.csswg.org/css-overflow-4/#webkit-line-clamp>
//! - <https://compat.spec.whatwg.org/#propdef--webkit-box-orient>
//!
//! Every value here computes as specified; [`LineClamp`] in
//! [`crate::computed::ComputedValues::line_clamp`] is the used result
//! layout reads.

use std::sync::Arc;

use rustomium_css_parser::ComponentValue;

use crate::input::Input;
use crate::properties::{LonghandId, SpecifiedValue};
use crate::ui::UiValue;
use crate::values::parse_integer;

/// One side of `text-overflow`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum OverflowSide {
    /// `clip` (the initial value).
    #[default]
    Clip,
    /// `ellipsis`: U+2026 (or `...` when the font lacks it).
    Ellipsis,
    /// A `<string>` rendered in place of the hidden content.
    String(Arc<str>),
}

/// Computed `text-overflow`: one value (the line's end side) or two (the
/// line-left and the line-right side).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TextOverflow {
    /// The first value.
    pub first: OverflowSide,
    /// The second value, if two were given.
    pub second: Option<OverflowSide>,
}

impl TextOverflow {
    /// The `(line-left, line-right)` sides for a block of the given
    /// direction (one value applies to the end side only).
    pub fn sides(&self, rtl: bool) -> (&OverflowSide, &OverflowSide) {
        const CLIP: &OverflowSide = &OverflowSide::Clip;
        match &self.second {
            Some(second) => (&self.first, second),
            None if rtl => (&self.first, CLIP),
            None => (CLIP, &self.first),
        }
    }
}

/// Computed `max-lines`: `auto || <integer [1,∞]>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaxLines {
    /// The integer, if given.
    pub lines: Option<u32>,
    /// `auto` was given (or nothing else: the initial value).
    pub auto: bool,
}

impl Default for MaxLines {
    fn default() -> Self {
        MaxLines {
            lines: None,
            auto: true,
        }
    }
}

/// Computed `block-ellipsis` *(inherited)*.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum BlockEllipsis {
    /// `no-ellipsis` (the initial value).
    #[default]
    NoEllipsis,
    /// `ellipsis`.
    Ellipsis,
    /// A `<string>`.
    String(Arc<str>),
}

/// Computed `continue`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Continue {
    /// `normal` (the initial value).
    #[default]
    Normal,
    /// `discard`.
    Discard,
    /// `collapse`.
    Collapse,
    /// `-webkit-legacy` (what `-webkit-line-clamp` sets): clamps only
    /// `display: -webkit-box` boxes with `-webkit-box-orient: vertical`.
    WebkitLegacy,
}

/// Computed `-webkit-box-orient`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BoxOrient {
    /// `horizontal` / `inline-axis` (the initial value).
    #[default]
    Horizontal,
    /// `vertical` / `block-axis`.
    Vertical,
}

/// The used line clamp of a block container (see
/// [`crate::computed::ComputedValues::line_clamp`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineClamp {
    /// Lines kept (at least 1).
    pub lines: u32,
    /// What the last kept line ends with (`None`: nothing).
    pub ellipsis: Option<Arc<str>>,
}

/// The `…` of `ellipsis` values.
pub const ELLIPSIS: &str = "\u{2026}";

/// Whether `id` is one of this module's longhands.
pub(crate) fn is_truncation_longhand(id: LonghandId) -> bool {
    matches!(
        id,
        LonghandId::TextOverflow
            | LonghandId::MaxLines
            | LonghandId::BlockEllipsis
            | LonghandId::Continue
            | LonghandId::WebkitBoxOrient
    )
}

/// The longhands of `line-clamp` and `-webkit-line-clamp`.
pub(crate) const LINE_CLAMP_LONGHANDS: &[LonghandId] = &[
    LonghandId::MaxLines,
    LonghandId::BlockEllipsis,
    LonghandId::Continue,
];

fn keyword<'a>(input: &mut Input<'a>, names: &[&str]) -> Option<String> {
    input.try_parse(|i| {
        let id = i.ident()?.to_ascii_lowercase();
        names.contains(&id.as_str()).then_some(id)
    })
}

fn parse_side(input: &mut Input<'_>) -> Option<OverflowSide> {
    if let Some(s) = input.string() {
        return Some(OverflowSide::String(Arc::from(s)));
    }
    Some(match keyword(input, &["clip", "ellipsis"])?.as_str() {
        "clip" => OverflowSide::Clip,
        _ => OverflowSide::Ellipsis,
    })
}

fn parse_positive_integer(input: &mut Input<'_>) -> Option<u32> {
    input.try_parse(|i| {
        let n = parse_integer(i)?;
        u32::try_from(n).ok().filter(|&n| n >= 1)
    })
}

/// `no-ellipsis | ellipsis | <string>`.
fn parse_block_ellipsis(input: &mut Input<'_>) -> Option<BlockEllipsis> {
    if let Some(s) = input.string() {
        return Some(BlockEllipsis::String(Arc::from(s)));
    }
    Some(
        match keyword(input, &["no-ellipsis", "ellipsis"])?.as_str() {
            "no-ellipsis" => BlockEllipsis::NoEllipsis,
            _ => BlockEllipsis::Ellipsis,
        },
    )
}

fn value(v: UiValue) -> SpecifiedValue {
    SpecifiedValue::Ui(v)
}

/// Parses one of this module's longhands (the whole value).
pub(crate) fn parse_longhand(id: LonghandId, values: &[ComponentValue]) -> Option<UiValue> {
    let mut input = Input::new(values);
    let i = &mut input;
    let v = match id {
        LonghandId::TextOverflow => {
            let first = parse_side(i)?;
            let second = i.try_parse(parse_side);
            UiValue::TextOverflow(Arc::new(TextOverflow { first, second }))
        }
        LonghandId::MaxLines => {
            let (mut lines, mut auto) = (None, false);
            loop {
                if lines.is_none()
                    && let Some(n) = parse_positive_integer(i)
                {
                    lines = Some(n);
                    continue;
                }
                if !auto && keyword(i, &["auto"]).is_some() {
                    auto = true;
                    continue;
                }
                break;
            }
            if lines.is_none() && !auto {
                return None;
            }
            UiValue::MaxLines(MaxLines { lines, auto })
        }
        LonghandId::BlockEllipsis => UiValue::BlockEllipsis(parse_block_ellipsis(i)?),
        LonghandId::Continue => UiValue::Continue(
            match keyword(i, &["normal", "discard", "collapse", "-webkit-legacy"])?.as_str() {
                "normal" => Continue::Normal,
                "discard" => Continue::Discard,
                "collapse" => Continue::Collapse,
                _ => Continue::WebkitLegacy,
            },
        ),
        LonghandId::WebkitBoxOrient => UiValue::BoxOrient(
            match keyword(i, &["horizontal", "vertical", "inline-axis", "block-axis"])?.as_str() {
                "vertical" | "block-axis" => BoxOrient::Vertical,
                _ => BoxOrient::Horizontal,
            },
        ),
        _ => return None,
    };
    input.is_exhausted().then_some(v)
}

fn clamp_longhands(
    max_lines: MaxLines,
    ellipsis: BlockEllipsis,
    cont: Continue,
) -> Vec<(LonghandId, SpecifiedValue)> {
    vec![
        (LonghandId::MaxLines, value(UiValue::MaxLines(max_lines))),
        (
            LonghandId::BlockEllipsis,
            value(UiValue::BlockEllipsis(ellipsis)),
        ),
        (LonghandId::Continue, value(UiValue::Continue(cont))),
    ]
}

/// Parses `line-clamp`: `none | [<integer [1,∞]> || auto ||
/// <'block-ellipsis'>] -webkit-legacy?`.
pub(crate) fn parse_line_clamp(
    values: &[ComponentValue],
) -> Option<Vec<(LonghandId, SpecifiedValue)>> {
    let mut input = Input::new(values);
    let i = &mut input;
    if keyword(i, &["none"]).is_some() {
        return i.is_exhausted().then(|| {
            clamp_longhands(
                MaxLines::default(),
                BlockEllipsis::NoEllipsis,
                Continue::Normal,
            )
        });
    }
    let (mut lines, mut auto, mut ellipsis) = (None, false, None);
    loop {
        if lines.is_none()
            && let Some(n) = parse_positive_integer(i)
        {
            lines = Some(n);
            continue;
        }
        if !auto && keyword(i, &["auto"]).is_some() {
            auto = true;
            continue;
        }
        if ellipsis.is_none()
            && let Some(e) = i.try_parse(parse_block_ellipsis)
        {
            ellipsis = Some(e);
            continue;
        }
        break;
    }
    if lines.is_none() && !auto && ellipsis.is_none() {
        return None;
    }
    let legacy = keyword(i, &["-webkit-legacy"]).is_some();
    if !i.is_exhausted() {
        return None;
    }
    Some(clamp_longhands(
        MaxLines {
            lines,
            auto: auto || lines.is_none(),
        },
        ellipsis.unwrap_or(BlockEllipsis::Ellipsis),
        if legacy {
            Continue::WebkitLegacy
        } else {
            Continue::Collapse
        },
    ))
}

/// Parses `-webkit-line-clamp`: `none | <integer [1,∞]>`.
pub(crate) fn parse_webkit_line_clamp(
    values: &[ComponentValue],
) -> Option<Vec<(LonghandId, SpecifiedValue)>> {
    let mut input = Input::new(values);
    let i = &mut input;
    let v = if keyword(i, &["none"]).is_some() {
        clamp_longhands(
            MaxLines::default(),
            BlockEllipsis::NoEllipsis,
            Continue::Normal,
        )
    } else {
        let n = parse_positive_integer(i)?;
        clamp_longhands(
            MaxLines {
                lines: Some(n),
                auto: false,
            },
            BlockEllipsis::Ellipsis,
            Continue::WebkitLegacy,
        )
    };
    i.is_exhausted().then_some(v)
}

fn serialize_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\0'..='\x1f' | '\x7f' => out.push_str(&format!("\\{:x} ", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

impl OverflowSide {
    /// The value as CSS text.
    pub fn to_css(&self) -> String {
        match self {
            OverflowSide::Clip => "clip".into(),
            OverflowSide::Ellipsis => "ellipsis".into(),
            OverflowSide::String(s) => serialize_string(s),
        }
    }

    /// The text that replaces hidden content (`None` for `clip`).
    pub fn text(&self) -> Option<&str> {
        match self {
            OverflowSide::Clip => None,
            OverflowSide::Ellipsis => Some(ELLIPSIS),
            OverflowSide::String(s) => Some(s),
        }
    }
}

impl TextOverflow {
    /// The value as CSS text.
    pub fn to_css(&self) -> String {
        match &self.second {
            Some(s) => format!("{} {}", self.first.to_css(), s.to_css()),
            None => self.first.to_css(),
        }
    }
}

impl MaxLines {
    /// The value as CSS text.
    pub fn to_css(&self) -> String {
        match (self.lines, self.auto) {
            (Some(n), true) => format!("{n} auto"),
            (Some(n), false) => n.to_string(),
            (None, _) => "auto".into(),
        }
    }
}

impl BlockEllipsis {
    /// The value as CSS text.
    pub fn to_css(&self) -> String {
        match self {
            BlockEllipsis::NoEllipsis => "no-ellipsis".into(),
            BlockEllipsis::Ellipsis => "ellipsis".into(),
            BlockEllipsis::String(s) => serialize_string(s),
        }
    }
}

impl Continue {
    /// The value as CSS text.
    pub fn to_css(self) -> &'static str {
        match self {
            Continue::Normal => "normal",
            Continue::Discard => "discard",
            Continue::Collapse => "collapse",
            Continue::WebkitLegacy => "-webkit-legacy",
        }
    }
}

/// The `line-clamp` shorthand serialized from its longhands.
pub fn line_clamp_to_css(m: MaxLines, e: &BlockEllipsis, c: Continue) -> String {
    if c == Continue::Normal {
        return if m == MaxLines::default() && *e == BlockEllipsis::NoEllipsis {
            "none".into()
        } else {
            String::new()
        };
    }
    if c != Continue::Collapse && c != Continue::WebkitLegacy {
        return String::new();
    }
    let mut parts = vec![m.to_css()];
    if *e != BlockEllipsis::Ellipsis {
        parts.push(e.to_css());
    }
    if c == Continue::WebkitLegacy {
        parts.push("-webkit-legacy".into());
    }
    parts.join(" ")
}

/// The `-webkit-line-clamp` shorthand serialized from its longhands
/// (empty when they hold no value it can set).
pub fn webkit_line_clamp_to_css(m: MaxLines, e: &BlockEllipsis, c: Continue) -> String {
    match (m.lines, m.auto, e, c) {
        (None, true, BlockEllipsis::NoEllipsis, Continue::Normal) => "none".into(),
        (Some(n), false, BlockEllipsis::Ellipsis, Continue::WebkitLegacy) => n.to_string(),
        _ => String::new(),
    }
}

/// Applies a computed (= specified) value.
pub(crate) fn apply(id: LonghandId, v: &UiValue, cv: &mut crate::computed::ComputedValues) {
    match (id, v) {
        (LonghandId::TextOverflow, UiValue::TextOverflow(t)) => {
            // (`None` is a single `clip`, the initial value.)
            cv.text_overflow =
                (t.first != OverflowSide::Clip || t.second.is_some()).then(|| t.clone());
        }
        (LonghandId::MaxLines, UiValue::MaxLines(m)) => cv.max_lines = *m,
        (LonghandId::BlockEllipsis, UiValue::BlockEllipsis(e)) => cv.block_ellipsis = e.clone(),
        (LonghandId::Continue, UiValue::Continue(c)) => cv.continue_ = *c,
        (LonghandId::WebkitBoxOrient, UiValue::BoxOrient(o)) => cv.webkit_box_orient = *o,
        _ => {}
    }
}

/// Copies a longhand's computed value (for `inherit` / `initial`).
pub(crate) fn copy_field(
    id: LonghandId,
    src: &crate::computed::ComputedValues,
    dst: &mut crate::computed::ComputedValues,
) -> bool {
    match id {
        LonghandId::TextOverflow => dst.text_overflow = src.text_overflow.clone(),
        LonghandId::MaxLines => dst.max_lines = src.max_lines,
        LonghandId::BlockEllipsis => dst.block_ellipsis = src.block_ellipsis.clone(),
        LonghandId::Continue => dst.continue_ = src.continue_,
        LonghandId::WebkitBoxOrient => dst.webkit_box_orient = src.webkit_box_orient,
        _ => return false,
    }
    true
}
