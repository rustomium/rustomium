//! Compositing effects: Compositing and Blending 1 (`mix-blend-mode`,
//! `isolation`, `background-blend-mode`), Filter Effects 2
//! (`backdrop-filter`), the compositing hint `will-change` (CSS Will
//! Change 1) and `view-transition-name` (CSS View Transitions 1), whose
//! elements are stacking contexts and backdrop roots. They are rare, so their computed values share one
//! allocation ([`CompositingValues`]) until an element sets one.

use std::sync::{Arc, LazyLock};

use rustomium_css_parser::ComponentValue;

use crate::computed::{ColorScheme, ComputedValues};
use crate::input::Input;
use crate::properties::{LonghandId, SpecifiedValue};
use crate::svg::{FilterFunction, SpecifiedFilter};
use crate::values::Context;

/// A `<blend-mode>` (Compositing and Blending 1 §9), or `plus-lighter`
/// (Compositing and Blending 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BlendMode {
    /// `normal`.
    #[default]
    Normal,
    /// `multiply`.
    Multiply,
    /// `screen`.
    Screen,
    /// `overlay`.
    Overlay,
    /// `darken`.
    Darken,
    /// `lighten`.
    Lighten,
    /// `color-dodge`.
    ColorDodge,
    /// `color-burn`.
    ColorBurn,
    /// `hard-light`.
    HardLight,
    /// `soft-light`.
    SoftLight,
    /// `difference`.
    Difference,
    /// `exclusion`.
    Exclusion,
    /// `hue`.
    Hue,
    /// `saturation`.
    Saturation,
    /// `color`.
    Color,
    /// `luminosity`.
    Luminosity,
    /// `plus-lighter`: the sum of the colours (Porter-Duff plus, clamped).
    PlusLighter,
}

const BLEND_MODES: [(&str, BlendMode); 17] = [
    ("normal", BlendMode::Normal),
    ("multiply", BlendMode::Multiply),
    ("screen", BlendMode::Screen),
    ("overlay", BlendMode::Overlay),
    ("darken", BlendMode::Darken),
    ("lighten", BlendMode::Lighten),
    ("color-dodge", BlendMode::ColorDodge),
    ("color-burn", BlendMode::ColorBurn),
    ("hard-light", BlendMode::HardLight),
    ("soft-light", BlendMode::SoftLight),
    ("difference", BlendMode::Difference),
    ("exclusion", BlendMode::Exclusion),
    ("hue", BlendMode::Hue),
    ("saturation", BlendMode::Saturation),
    ("color", BlendMode::Color),
    ("luminosity", BlendMode::Luminosity),
    ("plus-lighter", BlendMode::PlusLighter),
];

impl BlendMode {
    /// The keyword.
    pub fn name(self) -> &'static str {
        BLEND_MODES
            .iter()
            .find(|(_, m)| *m == self)
            .map_or("normal", |(n, _)| n)
    }

    /// The mode of keyword `name` (ASCII case-insensitive).
    pub fn from_name(name: &str) -> Option<BlendMode> {
        BLEND_MODES
            .iter()
            .find(|(n, _)| name.eq_ignore_ascii_case(n))
            .map(|(_, m)| *m)
    }
}

/// The computed compositing values of an element.
#[derive(Debug, Clone, PartialEq)]
pub struct CompositingValues {
    /// `mix-blend-mode`.
    pub mix_blend_mode: BlendMode,
    /// `isolation: isolate`.
    pub isolate: bool,
    /// `background-blend-mode`, as specified (the layers repeat it).
    pub background_blend_mode: Arc<[BlendMode]>,
    /// `backdrop-filter` (`None` = `none`).
    pub backdrop_filter: Option<Arc<[FilterFunction]>>,
    /// `will-change` features as written (empty = `auto`).
    pub will_change: Arc<[Arc<str>]>,
    /// `view-transition-name` (`None` = `none`).
    pub view_transition_name: Option<Arc<str>>,
}

/// Properties whose non-initial values make a stacking context.
const STACKING: &[&str] = &[
    "opacity",
    "transform",
    "translate",
    "rotate",
    "scale",
    "perspective",
    "filter",
    "backdrop-filter",
    "clip-path",
    "mask",
    "mask-image",
    "mask-border",
    "mix-blend-mode",
    "isolation",
    "offset-path",
    "position",
    "contain",
    "view-transition-name",
];

/// Properties whose non-initial values make a containing block for
/// absolutely positioned and fixed descendants.
const CONTAINING: &[&str] = &[
    "transform",
    "translate",
    "rotate",
    "scale",
    "perspective",
    "filter",
    "backdrop-filter",
    "offset-path",
    "contain",
];

/// Properties whose non-initial values make a backdrop root (Filter
/// Effects 2 §3.1).
const BACKDROP_ROOT: &[&str] = &[
    "opacity",
    "filter",
    "backdrop-filter",
    "clip-path",
    "mask",
    "mask-image",
    "mask-border",
    "mix-blend-mode",
];

impl CompositingValues {
    /// Whether `will-change` names `property` (ASCII case-insensitive).
    pub fn will_change(&self, property: &str) -> bool {
        self.will_change
            .iter()
            .any(|f| f.eq_ignore_ascii_case(property))
    }

    /// Whether `will-change` names one of `properties`.
    fn will_change_any(&self, properties: &[&str]) -> bool {
        self.will_change
            .iter()
            .any(|f| properties.iter().any(|p| f.eq_ignore_ascii_case(p)))
    }

    /// Whether `will-change` makes the element a containing block for
    /// absolutely positioned and fixed descendants (CSS Will Change 1 §2).
    pub fn will_change_containing_block(&self) -> bool {
        !self.will_change.is_empty() && self.will_change_any(CONTAINING)
    }

    /// Whether the values make the element a backdrop root (Filter Effects
    /// 2 §3.1): a blend mode, a backdrop filter or a `will-change` hint
    /// of a property that makes one.
    pub fn backdrop_root(&self) -> bool {
        self.mix_blend_mode != BlendMode::Normal
            || self.backdrop_filter.is_some()
            || self.view_transition_name.is_some()
            || (!self.will_change.is_empty() && self.will_change_any(BACKDROP_ROOT))
    }
    fn initial() -> Self {
        CompositingValues {
            mix_blend_mode: BlendMode::Normal,
            isolate: false,
            background_blend_mode: Arc::from([BlendMode::Normal]),
            backdrop_filter: None,
            will_change: Arc::from([]),
            view_transition_name: None,
        }
    }

    /// Whether the values make the element a stacking context (and an
    /// isolated group): a blend mode, `isolation: isolate`, a backdrop
    /// filter or a `will-change` hint of a property that makes one.
    pub fn creates_stacking_context(&self) -> bool {
        self.mix_blend_mode != BlendMode::Normal
            || self.isolate
            || self.backdrop_filter.is_some()
            || self.view_transition_name.is_some()
            || (!self.will_change.is_empty() && self.will_change_any(STACKING))
    }

    /// The blend mode of background layer `i` (the list repeats).
    pub fn background_blend(&self, i: usize) -> BlendMode {
        let l = &self.background_blend_mode;
        if l.is_empty() {
            BlendMode::Normal
        } else {
            l[i % l.len()]
        }
    }
}

/// The shared initial [`CompositingValues`].
pub(crate) fn initial() -> Arc<CompositingValues> {
    static INITIAL: LazyLock<Arc<CompositingValues>> =
        LazyLock::new(|| Arc::new(CompositingValues::initial()));
    Arc::clone(&INITIAL)
}

/// A specified compositing longhand.
#[derive(Debug, Clone, PartialEq)]
pub enum CompositingValue {
    /// `mix-blend-mode`.
    MixBlendMode(BlendMode),
    /// `isolation` (`isolate`).
    Isolation(bool),
    /// `background-blend-mode`.
    BackgroundBlendMode(Vec<BlendMode>),
    /// `backdrop-filter` (`None` = `none`).
    BackdropFilter(Option<Vec<SpecifiedFilter>>),
    /// `will-change` (empty = `auto`).
    WillChange(Vec<Arc<str>>),
    /// `view-transition-name` (`None` = `none`).
    ViewTransitionName(Option<Arc<str>>),
}

use LonghandId as L;

/// Whether `id` is a longhand of this module.
pub(crate) fn is_compositing_longhand(id: LonghandId) -> bool {
    matches!(
        id,
        L::MixBlendMode
            | L::Isolation
            | L::BackgroundBlendMode
            | L::BackdropFilter
            | L::WillChange
            | L::ViewTransitionName
    )
}

fn blend_mode(input: &mut Input<'_>) -> Option<BlendMode> {
    input.try_parse(|i| BlendMode::from_name(i.ident()?))
}

/// Parses a complete longhand value.
pub(crate) fn parse_longhand(id: LonghandId, value: &[ComponentValue]) -> Option<CompositingValue> {
    let mut input = Input::new(value);
    let v = match id {
        L::MixBlendMode => CompositingValue::MixBlendMode(blend_mode(&mut input)?),
        L::Isolation => {
            let k = input.ident()?;
            if k.eq_ignore_ascii_case("auto") {
                CompositingValue::Isolation(false)
            } else if k.eq_ignore_ascii_case("isolate") {
                CompositingValue::Isolation(true)
            } else {
                return None;
            }
        }
        L::BackgroundBlendMode => {
            let mut list = vec![blend_mode(&mut input)?];
            while input.comma() {
                list.push(blend_mode(&mut input)?);
            }
            CompositingValue::BackgroundBlendMode(list)
        }
        L::BackdropFilter => {
            CompositingValue::BackdropFilter(crate::svg::parse_filter_list(&mut input)?)
        }
        L::WillChange => CompositingValue::WillChange(parse_will_change(&mut input)?),
        L::ViewTransitionName => {
            CompositingValue::ViewTransitionName(parse_view_transition_name(&mut input)?)
        }
        _ => return None,
    };
    input.is_exhausted().then_some(v)
}

/// `auto | <animateable-feature>#` (CSS Will Change 1 §2).
fn parse_will_change(input: &mut Input<'_>) -> Option<Vec<Arc<str>>> {
    if input.expect_ident("auto") {
        return Some(Vec::new());
    }
    const EXCLUDED: [&str; 11] = [
        "initial",
        "inherit",
        "unset",
        "revert",
        "revert-layer",
        "revert-rule",
        "default",
        "will-change",
        "none",
        "all",
        "auto",
    ];
    let mut out = Vec::new();
    loop {
        let id = input.ident()?;
        if EXCLUDED.iter().any(|e| id.eq_ignore_ascii_case(e)) {
            return None;
        }
        out.push(Arc::from(id));
        if !input.comma() {
            return Some(out);
        }
    }
}

/// `none | <custom-ident>` (CSS View Transitions 1 §2.1), and the
/// `auto` and `match-element` keywords of level 2 (kept as written).
fn parse_view_transition_name(input: &mut Input<'_>) -> Option<Option<Arc<str>>> {
    let id = input.ident()?;
    if id.eq_ignore_ascii_case("none") {
        return Some(None);
    }
    const EXCLUDED: [&str; 7] = [
        "initial",
        "inherit",
        "unset",
        "revert",
        "revert-layer",
        "revert-rule",
        "default",
    ];
    if EXCLUDED.iter().any(|e| id.eq_ignore_ascii_case(e)) {
        return None;
    }
    // (Keywords are ASCII case-insensitive; other names are case-sensitive.)
    let name = if id.eq_ignore_ascii_case("auto") || id.eq_ignore_ascii_case("match-element") {
        id.to_ascii_lowercase()
    } else {
        id.to_owned()
    };
    Some(Some(Arc::from(name)))
}

/// Wraps a value of this module.
pub(crate) fn value(v: CompositingValue) -> SpecifiedValue {
    SpecifiedValue::Compositing(Box::new(v))
}

/// Applies a specified value.
pub(crate) fn apply(
    id: LonghandId,
    v: &CompositingValue,
    ctx: &Context,
    scheme: ColorScheme,
    cv: &mut ComputedValues,
) {
    let current = cv.color;
    let c = Arc::make_mut(&mut cv.compositing);
    match (id, v) {
        (L::MixBlendMode, CompositingValue::MixBlendMode(m)) => c.mix_blend_mode = *m,
        (L::Isolation, CompositingValue::Isolation(i)) => c.isolate = *i,
        (L::BackgroundBlendMode, CompositingValue::BackgroundBlendMode(l)) => {
            c.background_blend_mode = Arc::from(l.as_slice());
        }
        (L::BackdropFilter, CompositingValue::BackdropFilter(f)) => {
            c.backdrop_filter = f.as_ref().map(|list| {
                list.iter()
                    .map(|f| crate::svg::filter_value(f, ctx, current, scheme))
                    .collect()
            });
        }
        (L::WillChange, CompositingValue::WillChange(w)) => {
            c.will_change = Arc::from(w.as_slice());
        }
        (L::ViewTransitionName, CompositingValue::ViewTransitionName(n)) => {
            c.view_transition_name = n.clone();
        }
        _ => {}
    }
}

/// Copies longhand `id` from `src` to `dst` (`inherit` / `initial`).
/// Returns whether `id` belongs to this module.
pub(crate) fn copy_field(id: LonghandId, src: &ComputedValues, dst: &mut ComputedValues) -> bool {
    if !is_compositing_longhand(id) {
        return false;
    }
    if Arc::ptr_eq(&src.compositing, &dst.compositing) {
        return true;
    }
    let s = &src.compositing;
    let d = Arc::make_mut(&mut dst.compositing);
    match id {
        L::MixBlendMode => d.mix_blend_mode = s.mix_blend_mode,
        L::Isolation => d.isolate = s.isolate,
        L::BackgroundBlendMode => d.background_blend_mode = s.background_blend_mode.clone(),
        L::BackdropFilter => d.backdrop_filter = s.backdrop_filter.clone(),
        L::WillChange => d.will_change = s.will_change.clone(),
        L::ViewTransitionName => d.view_transition_name = s.view_transition_name.clone(),
        _ => {}
    }
    true
}

/// The computed `will-change` as text.
pub fn will_change_text(c: &CompositingValues) -> String {
    if c.will_change.is_empty() {
        return "auto".into();
    }
    let names: Vec<&str> = c.will_change.iter().map(|f| &**f).collect();
    names.join(", ")
}

/// The computed `background-blend-mode` list as text.
pub fn background_blend_text(c: &CompositingValues) -> String {
    let names: Vec<&str> = c.background_blend_mode.iter().map(|m| m.name()).collect();
    names.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(id: LonghandId, s: &str) -> Option<CompositingValue> {
        let values = rustomium_css_parser::parse_component_values(s).output;
        parse_longhand(id, &values)
    }

    #[test]
    fn blend_modes_parse() {
        assert_eq!(
            parse(L::MixBlendMode, "Color-Dodge"),
            Some(CompositingValue::MixBlendMode(BlendMode::ColorDodge))
        );
        assert_eq!(
            parse(L::MixBlendMode, "plus-lighter"),
            Some(CompositingValue::MixBlendMode(BlendMode::PlusLighter))
        );
        assert_eq!(parse(L::MixBlendMode, "auto"), None);
        assert_eq!(parse(L::MixBlendMode, "normal luminosity"), None);
        assert_eq!(parse(L::MixBlendMode, "normal, luminosity"), None);
        assert_eq!(
            parse(L::BackgroundBlendMode, "normal, luminosity"),
            Some(CompositingValue::BackgroundBlendMode(vec![
                BlendMode::Normal,
                BlendMode::Luminosity
            ]))
        );
        assert_eq!(parse(L::BackgroundBlendMode, "normal,"), None);
        assert_eq!(parse(L::BackgroundBlendMode, "normal luminosity"), None);
        for (name, m) in BLEND_MODES {
            assert_eq!(m.name(), name);
        }
    }

    #[test]
    fn isolation_parses() {
        assert_eq!(
            parse(L::Isolation, "isolate"),
            Some(CompositingValue::Isolation(true))
        );
        assert_eq!(
            parse(L::Isolation, "AUTO"),
            Some(CompositingValue::Isolation(false))
        );
        assert_eq!(parse(L::Isolation, "none"), None);
        assert_eq!(parse(L::Isolation, "auto isolate"), None);
    }

    #[test]
    fn backdrop_filter_parses() {
        assert_eq!(
            parse(L::BackdropFilter, "none"),
            Some(CompositingValue::BackdropFilter(None))
        );
        assert!(matches!(
            parse(L::BackdropFilter, "blur(2px) saturate(180%)"),
            Some(CompositingValue::BackdropFilter(Some(l))) if l.len() == 2
        ));
        assert_eq!(parse(L::BackdropFilter, "blur(-1px)"), None);
        assert_eq!(parse(L::BackdropFilter, "none blur(1px)"), None);
        assert_eq!(parse(L::BackdropFilter, ""), None);
    }

    #[test]
    fn will_change_parses_and_hints() {
        let w = |s: &str| match parse(L::WillChange, s) {
            Some(CompositingValue::WillChange(w)) => Some(w),
            _ => None,
        };
        assert_eq!(w("auto"), Some(vec![]));
        assert_eq!(w("TRANSFORM, --var").map(|v| v.len()), Some(2));
        assert_eq!(w("auto, transform"), None);
        assert_eq!(w("contents auto"), None);
        assert_eq!(w("will-change"), None);
        assert_eq!(w("transform, none"), None);
        let mut c = CompositingValues::initial();
        c.will_change = Arc::from([Arc::from("Opacity")].as_slice());
        assert!(c.creates_stacking_context());
        assert!(c.backdrop_root());
        assert!(!c.will_change_containing_block());
        assert_eq!(will_change_text(&c), "Opacity");
        c.will_change = Arc::from([Arc::from("transform")].as_slice());
        assert!(c.will_change_containing_block());
        assert!(!c.backdrop_root());
        c.will_change = Arc::from([Arc::from("background-color")].as_slice());
        assert!(!c.creates_stacking_context());
    }

    #[test]
    fn view_transition_name_is_a_stacking_context_and_backdrop_root() {
        let n = |s: &str| match parse(L::ViewTransitionName, s) {
            Some(CompositingValue::ViewTransitionName(n)) => Some(n),
            _ => None,
        };
        assert_eq!(n("none"), Some(None));
        assert_eq!(n("NONE"), Some(None));
        assert_eq!(n("Shared"), Some(Some(Arc::from("Shared"))));
        assert_eq!(n("Match-Element"), Some(Some(Arc::from("match-element"))));
        assert_eq!(n("inherit x"), None);
        assert_eq!(n("default"), None);
        assert_eq!(n("a b"), None);
        assert_eq!(n("'a'"), None);
        let mut c = CompositingValues::initial();
        assert!(!c.creates_stacking_context() && !c.backdrop_root());
        c.view_transition_name = Some(Arc::from("shared"));
        // CSS View Transitions 1 §2.1.1, at all times.
        assert!(c.creates_stacking_context());
        assert!(c.backdrop_root());
        assert!(!c.will_change_containing_block());
    }

    #[test]
    fn background_blend_repeats() {
        let mut c = CompositingValues::initial();
        c.background_blend_mode = Arc::from([BlendMode::Multiply, BlendMode::Screen].as_slice());
        assert_eq!(c.background_blend(0), BlendMode::Multiply);
        assert_eq!(c.background_blend(3), BlendMode::Screen);
        assert_eq!(background_blend_text(&c), "multiply, screen");
        assert!(!c.creates_stacking_context());
        c.isolate = true;
        assert!(c.creates_stacking_context());
    }
}
