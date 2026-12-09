//! CSS Basic User Interface and Color Adjustment properties used by form
//! controls: `appearance`, `accent-color`, `caret-color` and
//! `color-scheme`; and CSS Scrollbars 1 (`scrollbar-width`,
//! `scrollbar-color`).
//!
//! - <https://drafts.csswg.org/css-ui-4/#appearance-switching>
//! - <https://drafts.csswg.org/css-ui-4/#widget-accent>
//! - <https://drafts.csswg.org/css-ui-4/#caret-color>
//! - <https://drafts.csswg.org/css-color-adjust-1/#color-scheme-prop>

use crate::color::{SpecifiedColor, parse_color};
use crate::computed::{ColorScheme, Rgba};
use crate::input::Input;

/// `appearance` (computed). `auto` and the compat keywords
/// (`textfield`, `menulist-button`, …) all give the native look.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Appearance {
    /// `none` (the initial value): the control is drawn as an ordinary box.
    #[default]
    None,
    /// `auto` (and every non-`none` keyword): the native look.
    Auto,
    /// `base-select` / `base`: treated like `auto` for now.
    Base,
}

/// `color-scheme` (computed): which schemes the element supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ColorSchemes {
    /// `light` was listed.
    pub light: bool,
    /// `dark` was listed.
    pub dark: bool,
    /// `only` was given.
    pub only: bool,
}

impl ColorSchemes {
    /// The used colour scheme given the user's preference: dark only if
    /// the element supports it and the user prefers it (or it supports
    /// nothing else).
    pub fn used(&self, preferred: ColorScheme) -> ColorScheme {
        match (self.light, self.dark) {
            (_, false) => ColorScheme::Light,
            (false, true) => ColorScheme::Dark,
            (true, true) => preferred,
        }
    }
}

/// `user-select` (CSS UI 4 §6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UserSelect {
    /// `auto` (the initial value).
    #[default]
    Auto,
    /// `text`.
    Text,
    /// `none`.
    None,
    /// `contain`.
    Contain,
    /// `all`.
    All,
}

/// Parses `user-select` (and its prefixed aliases).
pub fn parse_user_select(input: &mut Input<'_>) -> Option<UiValue> {
    let id = input.ident()?.to_ascii_lowercase();
    Some(UiValue::UserSelect(match id.as_str() {
        "auto" => UserSelect::Auto,
        "text" => UserSelect::Text,
        "none" => UserSelect::None,
        "contain" | "element" => UserSelect::Contain,
        "all" => UserSelect::All,
        _ => return None,
    }))
}

/// `pointer-events` (the SVG keywords other than `none` act as `auto`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PointerEvents {
    /// `auto` (the initial value).
    #[default]
    Auto,
    /// `none`: the element is not the target of pointer events (its
    /// descendants still can be).
    None,
}

/// Parses `pointer-events`.
pub fn parse_pointer_events(input: &mut Input<'_>) -> Option<UiValue> {
    let id = input.ident()?.to_ascii_lowercase();
    Some(UiValue::PointerEvents(match id.as_str() {
        "none" => PointerEvents::None,
        "auto" | "visiblepainted" | "visiblefill" | "visiblestroke" | "visible" | "painted"
        | "fill" | "stroke" | "all" | "bounding-box" => PointerEvents::Auto,
        _ => return None,
    }))
}

/// A specified value of one of the properties of this module.
#[derive(Debug, Clone, PartialEq)]
pub enum UiValue {
    /// `user-select`.
    UserSelect(UserSelect),
    /// `pointer-events`.
    PointerEvents(PointerEvents),
    /// `appearance`.
    Appearance(Appearance),
    /// `accent-color` / `caret-color`: `None` is `auto`.
    AutoColor(Option<SpecifiedColor>),
    /// `color-scheme`.
    ColorScheme(ColorSchemes),
    /// `scrollbar-width`.
    ScrollbarWidth(ScrollbarWidth),
    /// `scrollbar-color`: the thumb's and the track's colours (`None`:
    /// `auto`).
    ScrollbarColor(Option<Box<(SpecifiedColor, SpecifiedColor)>>),
    /// `hyphens` (and `-webkit-hyphens`).
    Hyphens(Hyphens),
    /// `text-overflow` (see [`crate::truncation`]).
    TextOverflow(std::sync::Arc<crate::truncation::TextOverflow>),
    /// `max-lines`.
    MaxLines(crate::truncation::MaxLines),
    /// `block-ellipsis`.
    BlockEllipsis(crate::truncation::BlockEllipsis),
    /// `continue`.
    Continue(crate::truncation::Continue),
    /// `-webkit-box-orient`.
    BoxOrient(crate::truncation::BoxOrient),
}

/// `hyphens` (CSS Text 3 §5.4). Parsed and computed; line breaking does
/// not hyphenate (`auto` breaks like `manual`, at soft hyphens only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Hyphens {
    /// `none`.
    None,
    /// `manual` (the initial value).
    #[default]
    Manual,
    /// `auto`.
    Auto,
}

/// Parses `hyphens`: `none | manual | auto`.
pub fn parse_hyphens(input: &mut Input<'_>) -> Option<UiValue> {
    let id = input.ident()?.to_ascii_lowercase();
    Some(UiValue::Hyphens(match id.as_str() {
        "none" => Hyphens::None,
        "manual" => Hyphens::Manual,
        "auto" => Hyphens::Auto,
        _ => return None,
    }))
}

/// `scrollbar-width` (CSS Scrollbars 1 §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScrollbarWidth {
    /// `auto` (the initial value).
    #[default]
    Auto,
    /// `thin`.
    Thin,
    /// `none`: no scrollbar (the box still scrolls).
    None,
}

/// Parses `scrollbar-width`.
pub fn parse_scrollbar_width(input: &mut Input<'_>) -> Option<UiValue> {
    let id = input.ident()?.to_ascii_lowercase();
    Some(UiValue::ScrollbarWidth(match id.as_str() {
        "auto" => ScrollbarWidth::Auto,
        "thin" => ScrollbarWidth::Thin,
        "none" => ScrollbarWidth::None,
        _ => return None,
    }))
}

/// Parses `scrollbar-color`: `auto | <color>{2}` (thumb, then track).
pub fn parse_scrollbar_color(input: &mut Input<'_>) -> Option<UiValue> {
    if input.expect_ident("auto") {
        return Some(UiValue::ScrollbarColor(None));
    }
    let thumb = parse_color(input)?;
    let track = parse_color(input)?;
    Some(UiValue::ScrollbarColor(Some(Box::new((thumb, track)))))
}

/// Parses `appearance` (and `-webkit-appearance`).
pub fn parse_appearance(input: &mut Input<'_>) -> Option<UiValue> {
    let id = input.ident()?.to_ascii_lowercase();
    let a = match id.as_str() {
        "none" => Appearance::None,
        "base" | "base-select" => Appearance::Base,
        "auto" | "menulist-button" | "textfield" | "searchfield" | "textarea" | "push-button"
        | "slider-horizontal" | "checkbox" | "radio" | "square-button" | "menulist" | "listbox"
        | "meter" | "progress-bar" | "button" => Appearance::Auto,
        _ => return None,
    };
    Some(UiValue::Appearance(a))
}

/// Parses `accent-color` / `caret-color`: `auto | <color>`.
pub fn parse_auto_color(input: &mut Input<'_>) -> Option<UiValue> {
    if input.expect_ident("auto") {
        return Some(UiValue::AutoColor(None));
    }
    Some(UiValue::AutoColor(Some(parse_color(input)?)))
}

/// Parses `color-scheme`: `normal | [ light | dark | <custom-ident> ]+ && only?`.
pub fn parse_color_scheme(input: &mut Input<'_>) -> Option<UiValue> {
    let mut s = ColorSchemes::default();
    let mut any = false;
    if input.expect_ident("normal") {
        return Some(UiValue::ColorScheme(s));
    }
    while let Some(id) = input.ident() {
        match id.to_ascii_lowercase().as_str() {
            "light" => s.light = true,
            "dark" => s.dark = true,
            "only" => {
                if s.only {
                    return None;
                }
                s.only = true;
                continue;
            }
            "normal" | "inherit" | "initial" | "unset" | "default" => return None,
            _ => {}
        }
        any = true;
    }
    any.then_some(UiValue::ColorScheme(s))
}

/// Resolves an `auto | <color>` value.
pub fn resolve_auto_color(
    c: &Option<SpecifiedColor>,
    current: Rgba,
    scheme: ColorScheme,
) -> Option<Rgba> {
    c.as_ref().map(|c| c.to_rgba(current, scheme))
}
