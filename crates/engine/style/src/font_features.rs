//! OpenType font feature properties (CSS Fonts 4): `font-feature-settings`,
//! `font-variation-settings`, the `font-variant-*` longhands and the
//! `font-variant` shorthand, `font-kerning`, `font-optical-sizing`,
//! `font-synthesis-*` and its shorthand, and `font-language-override`.
//!
//! They are inherited and rare, so their computed values share one
//! allocation ([`FontFeatures`], in [`Font`](crate::computed::Font)) until
//! an element sets one. [`FontFeatures::shaping_features`] resolves them to
//! the OpenType features a shaper applies (CSS Fonts 4 §7.2).

use std::sync::{Arc, LazyLock};

use rustomium_css_parser::{ComponentValue, serialize_identifier, serialize_string};

use crate::computed::ComputedValues;
use crate::input::{Input, split_commas};
use crate::properties::{LonghandId, SpecifiedValue};
use crate::values::{parse_integer, parse_number};

use LonghandId as L;

/// An OpenType tag (four bytes in U+20–U+7E).
pub type Tag = [u8; 4];

/// `font-variant-caps`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub enum Caps {
    #[default]
    Normal,
    SmallCaps,
    AllSmallCaps,
    PetiteCaps,
    AllPetiteCaps,
    Unicase,
    TitlingCaps,
}

const CAPS: &[(&str, Caps)] = &[
    ("normal", Caps::Normal),
    ("small-caps", Caps::SmallCaps),
    ("all-small-caps", Caps::AllSmallCaps),
    ("petite-caps", Caps::PetiteCaps),
    ("all-petite-caps", Caps::AllPetiteCaps),
    ("unicase", Caps::Unicase),
    ("titling-caps", Caps::TitlingCaps),
];

/// `font-variant-position`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub enum VariantPosition {
    #[default]
    Normal,
    Sub,
    Super,
}

const POSITION: &[(&str, VariantPosition)] = &[
    ("normal", VariantPosition::Normal),
    ("sub", VariantPosition::Sub),
    ("super", VariantPosition::Super),
];

/// `font-variant-emoji`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub enum Emoji {
    #[default]
    Normal,
    Text,
    Emoji,
    Unicode,
}

const EMOJI: &[(&str, Emoji)] = &[
    ("normal", Emoji::Normal),
    ("text", Emoji::Text),
    ("emoji", Emoji::Emoji),
    ("unicode", Emoji::Unicode),
];

/// `font-kerning`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub enum Kerning {
    #[default]
    Auto,
    Normal,
    None,
}

const KERNING: &[(&str, Kerning)] = &[
    ("auto", Kerning::Auto),
    ("normal", Kerning::Normal),
    ("none", Kerning::None),
];

/// A `font-synthesis-*` longhand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub enum Synthesis {
    #[default]
    Auto,
    None,
    /// `oblique-only` (`font-synthesis-style` only).
    ObliqueOnly,
}

/// A set of keywords from exclusive groups (`font-variant-ligatures`,
/// `-numeric`, `-east-asian`): `(keyword, bit, group mask)`, in canonical
/// order.
type FlagTable = &'static [(&'static str, u16, u16)];

/// `font-variant-ligatures` bits (`0`: `normal`).
pub mod lig {
    /// `none`.
    pub const NONE: u16 = 1;
    /// `common-ligatures`.
    pub const COMMON: u16 = 2;
    /// `no-common-ligatures`.
    pub const NO_COMMON: u16 = 4;
    /// `discretionary-ligatures`.
    pub const DISCRETIONARY: u16 = 8;
    /// `no-discretionary-ligatures`.
    pub const NO_DISCRETIONARY: u16 = 16;
    /// `historical-ligatures`.
    pub const HISTORICAL: u16 = 32;
    /// `no-historical-ligatures`.
    pub const NO_HISTORICAL: u16 = 64;
    /// `contextual`.
    pub const CONTEXTUAL: u16 = 128;
    /// `no-contextual`.
    pub const NO_CONTEXTUAL: u16 = 256;
}

const LIGATURES: FlagTable = &[
    (
        "common-ligatures",
        lig::COMMON,
        lig::COMMON | lig::NO_COMMON,
    ),
    (
        "no-common-ligatures",
        lig::NO_COMMON,
        lig::COMMON | lig::NO_COMMON,
    ),
    (
        "discretionary-ligatures",
        lig::DISCRETIONARY,
        lig::DISCRETIONARY | lig::NO_DISCRETIONARY,
    ),
    (
        "no-discretionary-ligatures",
        lig::NO_DISCRETIONARY,
        lig::DISCRETIONARY | lig::NO_DISCRETIONARY,
    ),
    (
        "historical-ligatures",
        lig::HISTORICAL,
        lig::HISTORICAL | lig::NO_HISTORICAL,
    ),
    (
        "no-historical-ligatures",
        lig::NO_HISTORICAL,
        lig::HISTORICAL | lig::NO_HISTORICAL,
    ),
    (
        "contextual",
        lig::CONTEXTUAL,
        lig::CONTEXTUAL | lig::NO_CONTEXTUAL,
    ),
    (
        "no-contextual",
        lig::NO_CONTEXTUAL,
        lig::CONTEXTUAL | lig::NO_CONTEXTUAL,
    ),
];

/// `font-variant-numeric` bits (`0`: `normal`).
pub mod num {
    /// `lining-nums`.
    pub const LINING: u16 = 1;
    /// `oldstyle-nums`.
    pub const OLDSTYLE: u16 = 2;
    /// `proportional-nums`.
    pub const PROPORTIONAL: u16 = 4;
    /// `tabular-nums`.
    pub const TABULAR: u16 = 8;
    /// `diagonal-fractions`.
    pub const DIAGONAL: u16 = 16;
    /// `stacked-fractions`.
    pub const STACKED: u16 = 32;
    /// `ordinal`.
    pub const ORDINAL: u16 = 64;
    /// `slashed-zero`.
    pub const SLASHED_ZERO: u16 = 128;
}

const NUMERIC: FlagTable = &[
    ("lining-nums", num::LINING, num::LINING | num::OLDSTYLE),
    ("oldstyle-nums", num::OLDSTYLE, num::LINING | num::OLDSTYLE),
    (
        "proportional-nums",
        num::PROPORTIONAL,
        num::PROPORTIONAL | num::TABULAR,
    ),
    (
        "tabular-nums",
        num::TABULAR,
        num::PROPORTIONAL | num::TABULAR,
    ),
    (
        "diagonal-fractions",
        num::DIAGONAL,
        num::DIAGONAL | num::STACKED,
    ),
    (
        "stacked-fractions",
        num::STACKED,
        num::DIAGONAL | num::STACKED,
    ),
    ("ordinal", num::ORDINAL, num::ORDINAL),
    ("slashed-zero", num::SLASHED_ZERO, num::SLASHED_ZERO),
];

/// `font-variant-east-asian` bits (`0`: `normal`).
pub mod ea {
    /// `jis78`.
    pub const JIS78: u16 = 1;
    /// `jis83`.
    pub const JIS83: u16 = 2;
    /// `jis90`.
    pub const JIS90: u16 = 4;
    /// `jis04`.
    pub const JIS04: u16 = 8;
    /// `simplified`.
    pub const SIMPLIFIED: u16 = 16;
    /// `traditional`.
    pub const TRADITIONAL: u16 = 32;
    /// `full-width`.
    pub const FULL_WIDTH: u16 = 64;
    /// `proportional-width`.
    pub const PROPORTIONAL_WIDTH: u16 = 128;
    /// `ruby`.
    pub const RUBY: u16 = 256;
    pub(super) const VARIANT: u16 = JIS78 | JIS83 | JIS90 | JIS04 | SIMPLIFIED | TRADITIONAL;
    pub(super) const WIDTH: u16 = FULL_WIDTH | PROPORTIONAL_WIDTH;
}

const EAST_ASIAN: FlagTable = &[
    ("jis78", ea::JIS78, ea::VARIANT),
    ("jis83", ea::JIS83, ea::VARIANT),
    ("jis90", ea::JIS90, ea::VARIANT),
    ("jis04", ea::JIS04, ea::VARIANT),
    ("simplified", ea::SIMPLIFIED, ea::VARIANT),
    ("traditional", ea::TRADITIONAL, ea::VARIANT),
    ("full-width", ea::FULL_WIDTH, ea::WIDTH),
    ("proportional-width", ea::PROPORTIONAL_WIDTH, ea::WIDTH),
    ("ruby", ea::RUBY, ea::RUBY),
];

/// `font-variant-alternates` (all empty: `normal`). Names refer to
/// `@font-feature-values` blocks.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Alternates {
    /// `stylistic()`.
    pub stylistic: Option<Arc<str>>,
    /// `historical-forms`.
    pub historical_forms: bool,
    /// `styleset()` (empty: absent).
    pub styleset: Vec<Arc<str>>,
    /// `character-variant()` (empty: absent).
    pub character_variant: Vec<Arc<str>>,
    /// `swash()`.
    pub swash: Option<Arc<str>>,
    /// `ornaments()`.
    pub ornaments: Option<Arc<str>>,
    /// `annotation()`.
    pub annotation: Option<Arc<str>>,
}

impl Alternates {
    /// Whether this is `normal`.
    pub fn is_normal(&self) -> bool {
        *self == Alternates::default()
    }

    /// The CSS text.
    pub fn to_css(&self) -> String {
        let mut out: Vec<String> = Vec::new();
        let ident = |s: &str| {
            let mut o = String::new();
            serialize_identifier(s, &mut o);
            o
        };
        let list = |v: &[Arc<str>]| v.iter().map(|s| ident(s)).collect::<Vec<_>>().join(", ");
        if let Some(s) = &self.stylistic {
            out.push(format!("stylistic({})", ident(s)));
        }
        if self.historical_forms {
            out.push("historical-forms".into());
        }
        if !self.styleset.is_empty() {
            out.push(format!("styleset({})", list(&self.styleset)));
        }
        if !self.character_variant.is_empty() {
            out.push(format!(
                "character-variant({})",
                list(&self.character_variant)
            ));
        }
        for (name, v) in [
            ("swash", &self.swash),
            ("ornaments", &self.ornaments),
            ("annotation", &self.annotation),
        ] {
            if let Some(s) = v {
                out.push(format!("{name}({})", ident(s)));
            }
        }
        if out.is_empty() {
            "normal".into()
        } else {
            out.join(" ")
        }
    }
}

/// The computed font feature values of an element.
#[derive(Debug, Clone, PartialEq)]
pub struct FontFeatures {
    /// `font-feature-settings`, sorted by tag, the last setting of each
    /// tag kept (empty: `normal`).
    pub feature_settings: Arc<[(Tag, u32)]>,
    /// `font-variation-settings`, sorted by tag, the last setting of each
    /// axis kept (empty: `normal`).
    pub variation_settings: Arc<[(Tag, f32)]>,
    /// `font-variant-ligatures` ([`lig`] bits).
    pub ligatures: u16,
    /// `font-variant-caps`.
    pub caps: Caps,
    /// `font-variant-numeric` ([`num`] bits).
    pub numeric: u16,
    /// `font-variant-east-asian` ([`ea`] bits).
    pub east_asian: u16,
    /// `font-variant-alternates` (`None`: `normal`).
    pub alternates: Option<Arc<Alternates>>,
    /// `font-variant-position`.
    pub position: VariantPosition,
    /// `font-variant-emoji`.
    pub emoji: Emoji,
    /// `font-kerning`.
    pub kerning: Kerning,
    /// `font-optical-sizing: auto`.
    pub optical_sizing: bool,
    /// `font-synthesis-weight`, `-style`, `-small-caps`, `-position`.
    pub synthesis: [Synthesis; 4],
    /// `font-language-override` (`None`: `normal`), padded with spaces.
    pub language_override: Option<Tag>,
}

impl FontFeatures {
    fn initial() -> Self {
        FontFeatures {
            feature_settings: Arc::from([]),
            variation_settings: Arc::from([]),
            ligatures: 0,
            caps: Caps::Normal,
            numeric: 0,
            east_asian: 0,
            alternates: None,
            position: VariantPosition::Normal,
            emoji: Emoji::Normal,
            kerning: Kerning::Auto,
            optical_sizing: true,
            synthesis: [Synthesis::Auto; 4],
            language_override: None,
        }
    }

    /// The OpenType features to apply when shaping, in increasing
    /// precedence (CSS Fonts 4 §7.2: `font-kerning`, the `font-variant-*`
    /// properties, then `font-feature-settings`; a later setting of a tag
    /// overrides an earlier one). Empty for the initial values: the
    /// shaper's defaults apply.
    pub fn shaping_features(&self) -> Vec<(Tag, u32)> {
        let mut out: Vec<(Tag, u32)> = Vec::new();
        let mut on = |tag: &Tag, v: u32| out.push((*tag, v));
        match self.kerning {
            Kerning::Auto => {}
            Kerning::Normal => on(b"kern", 1),
            Kerning::None => on(b"kern", 0),
        }
        let l = self.ligatures;
        if l & lig::NONE != 0 {
            for t in [b"liga", b"clig", b"dlig", b"hlig", b"calt"] {
                on(t, 0);
            }
        }
        for (bit, tags, v) in [
            (lig::COMMON, &[b"liga", b"clig"][..], 1),
            (lig::NO_COMMON, &[b"liga", b"clig"][..], 0),
            (lig::DISCRETIONARY, &[b"dlig"][..], 1),
            (lig::NO_DISCRETIONARY, &[b"dlig"][..], 0),
            (lig::HISTORICAL, &[b"hlig"][..], 1),
            (lig::NO_HISTORICAL, &[b"hlig"][..], 0),
            (lig::CONTEXTUAL, &[b"calt"][..], 1),
            (lig::NO_CONTEXTUAL, &[b"calt"][..], 0),
        ] {
            if l & bit != 0 {
                for t in tags {
                    on(t, v);
                }
            }
        }
        let caps: &[&Tag] = match self.caps {
            Caps::Normal => &[],
            Caps::SmallCaps => &[b"smcp"],
            Caps::AllSmallCaps => &[b"c2sc", b"smcp"],
            Caps::PetiteCaps => &[b"pcap"],
            Caps::AllPetiteCaps => &[b"c2pc", b"pcap"],
            Caps::Unicase => &[b"unic"],
            Caps::TitlingCaps => &[b"titl"],
        };
        for t in caps {
            on(t, 1);
        }
        for (bit, tag) in [
            (num::LINING, b"lnum"),
            (num::OLDSTYLE, b"onum"),
            (num::PROPORTIONAL, b"pnum"),
            (num::TABULAR, b"tnum"),
            (num::DIAGONAL, b"frac"),
            (num::STACKED, b"afrc"),
            (num::ORDINAL, b"ordn"),
            (num::SLASHED_ZERO, b"zero"),
        ] {
            if self.numeric & bit != 0 {
                on(tag, 1);
            }
        }
        for (bit, tag) in [
            (ea::JIS78, b"jp78"),
            (ea::JIS83, b"jp83"),
            (ea::JIS90, b"jp90"),
            (ea::JIS04, b"jp04"),
            (ea::SIMPLIFIED, b"smpl"),
            (ea::TRADITIONAL, b"trad"),
            (ea::FULL_WIDTH, b"fwid"),
            (ea::PROPORTIONAL_WIDTH, b"pwid"),
            (ea::RUBY, b"ruby"),
        ] {
            if self.east_asian & bit != 0 {
                on(tag, 1);
            }
        }
        match self.position {
            VariantPosition::Normal => {}
            VariantPosition::Sub => on(b"subs", 1),
            VariantPosition::Super => on(b"sups", 1),
        }
        if let Some(a) = &self.alternates
            && a.historical_forms
        {
            on(b"hist", 1);
        }
        out.extend(self.feature_settings.iter().copied());
        out
    }
}

/// The shared initial [`FontFeatures`].
pub fn initial() -> Arc<FontFeatures> {
    static INITIAL: LazyLock<Arc<FontFeatures>> =
        LazyLock::new(|| Arc::new(FontFeatures::initial()));
    Arc::clone(&INITIAL)
}

/// A specified font feature longhand (keyword values are computed values).
#[derive(Debug, Clone, PartialEq)]
pub enum FontFeatureValue {
    /// `font-feature-settings`, as written (empty: `normal`).
    FeatureSettings(Arc<[(Tag, u32)]>),
    /// `font-variation-settings`, as written (empty: `normal`).
    VariationSettings(Arc<[(Tag, f32)]>),
    /// `font-variant-ligatures`.
    Ligatures(u16),
    /// `font-variant-caps`.
    Caps(Caps),
    /// `font-variant-numeric`.
    Numeric(u16),
    /// `font-variant-east-asian`.
    EastAsian(u16),
    /// `font-variant-alternates`.
    Alternates(Option<Arc<Alternates>>),
    /// `font-variant-position`.
    Position(VariantPosition),
    /// `font-variant-emoji`.
    Emoji(Emoji),
    /// `font-kerning`.
    Kerning(Kerning),
    /// `font-optical-sizing` (`auto`).
    OpticalSizing(bool),
    /// A `font-synthesis-*` longhand.
    Synthesis(Synthesis),
    /// `font-language-override`.
    LanguageOverride(Option<Tag>),
}

/// The longhands of this module.
pub const LONGHANDS: &[LonghandId] = &[
    L::FontFeatureSettings,
    L::FontVariationSettings,
    L::FontVariantLigatures,
    L::FontVariantCaps,
    L::FontVariantAlternates,
    L::FontVariantNumeric,
    L::FontVariantEastAsian,
    L::FontVariantPosition,
    L::FontVariantEmoji,
    L::FontKerning,
    L::FontOpticalSizing,
    L::FontSynthesisWeight,
    L::FontSynthesisStyle,
    L::FontSynthesisSmallCaps,
    L::FontSynthesisPosition,
    L::FontLanguageOverride,
];

/// The longhands of `font-variant`.
pub const VARIANT_LONGHANDS: &[LonghandId] = &[
    L::FontVariantLigatures,
    L::FontVariantCaps,
    L::FontVariantAlternates,
    L::FontVariantNumeric,
    L::FontVariantEastAsian,
    L::FontVariantPosition,
    L::FontVariantEmoji,
];

/// The longhands of `font-synthesis`.
pub const SYNTHESIS_LONGHANDS: &[LonghandId] = &[
    L::FontSynthesisWeight,
    L::FontSynthesisStyle,
    L::FontSynthesisSmallCaps,
    L::FontSynthesisPosition,
];

/// The longhands of this module the `font` shorthand resets (all but
/// `font-synthesis-*`; `font-variant-caps` is set by the shorthand).
pub const FONT_RESET_LONGHANDS: &[LonghandId] = &[
    L::FontVariantLigatures,
    L::FontVariantCaps,
    L::FontVariantAlternates,
    L::FontVariantNumeric,
    L::FontVariantEastAsian,
    L::FontVariantPosition,
    L::FontVariantEmoji,
    L::FontFeatureSettings,
    L::FontVariationSettings,
    L::FontKerning,
    L::FontOpticalSizing,
    L::FontLanguageOverride,
];

/// Whether `id` is a longhand of this module.
pub fn is_font_feature_longhand(id: LonghandId) -> bool {
    LONGHANDS.contains(&id)
}

fn keyword<T: Copy>(input: &mut Input<'_>, table: &[(&str, T)]) -> Option<T> {
    input.try_parse(|i| {
        let id = i.ident()?;
        table
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(id))
            .map(|(_, v)| *v)
    })
}

/// One keyword of `table` not excluded by `flags`; returns its bit.
fn flag(input: &mut Input<'_>, table: FlagTable, flags: u16) -> Option<u16> {
    input.try_parse(|i| {
        let id = i.ident()?;
        let (_, bit, group) = table.iter().find(|(k, ..)| k.eq_ignore_ascii_case(id))?;
        (flags & group == 0).then_some(*bit)
    })
}

/// `normal | <keyword>+` from `table` (`none` too for ligatures).
fn parse_flags(input: &mut Input<'_>, table: FlagTable, none: bool) -> Option<u16> {
    if input.expect_ident("normal") {
        return Some(0);
    }
    if none && input.expect_ident("none") {
        return Some(lig::NONE);
    }
    let mut flags = 0;
    while let Some(bit) = flag(input, table, flags) {
        flags |= bit;
    }
    (flags != 0).then_some(flags)
}

fn flags_to_css(flags: u16, table: FlagTable) -> String {
    if flags == 0 {
        return "normal".into();
    }
    if table == LIGATURES && flags & lig::NONE != 0 {
        return "none".into();
    }
    table
        .iter()
        .filter(|(_, bit, _)| flags & bit != 0)
        .map(|(k, ..)| *k)
        .collect::<Vec<_>>()
        .join(" ")
}

/// A `<string>` of four characters in U+20–U+7E.
fn parse_tag(input: &mut Input<'_>) -> Option<Tag> {
    let s = input.string()?;
    let b = s.as_bytes();
    (b.len() == 4 && b.iter().all(|c| (0x20..=0x7e).contains(c))).then(|| [b[0], b[1], b[2], b[3]])
}

fn tag_to_css(tag: &Tag) -> String {
    let mut out = String::new();
    serialize_string(&String::from_utf8_lossy(tag), &mut out);
    out
}

/// `normal | <feature-tag-value>#`.
fn parse_feature_settings(value: &[ComponentValue]) -> Option<Arc<[(Tag, u32)]>> {
    let mut input = Input::new(value);
    if input.expect_ident("normal") {
        return input.is_exhausted().then(|| Arc::from([]));
    }
    let mut out = Vec::new();
    for part in split_commas(value) {
        let mut i = Input::new(part);
        let tag = parse_tag(&mut i)?;
        let v = if i.is_exhausted() || i.expect_ident("on") {
            1
        } else if i.expect_ident("off") {
            0
        } else {
            u32::try_from(parse_integer(&mut i)?).ok()?
        };
        if !i.is_exhausted() {
            return None;
        }
        out.push((tag, v));
    }
    Some(out.into())
}

/// The settings of an `@font-face` rule's `font-feature-settings`
/// descriptor (`None`: invalid; empty: `normal`), in order.
pub fn parse_feature_settings_text(text: &str) -> Option<Vec<(Tag, u32)>> {
    let values = rustomium_css_parser::parse_component_values(text).output;
    parse_feature_settings(&values).map(|s| s.to_vec())
}

/// The settings of an `@font-face` rule's `font-variation-settings`
/// descriptor (`None`: invalid; empty: `normal`), in order.
pub fn parse_variation_settings_text(text: &str) -> Option<Vec<(Tag, f32)>> {
    let values = rustomium_css_parser::parse_component_values(text).output;
    parse_variation_settings(&values).map(|s| s.to_vec())
}

/// `font-feature-settings` as an `@font-face` descriptor, serialized.
pub(crate) fn descriptor_features_to_css(value: &[ComponentValue]) -> Option<String> {
    parse_feature_settings(value).map(|s| feature_settings_to_css(&s))
}

/// `font-variation-settings` as an `@font-face` descriptor, serialized.
pub(crate) fn descriptor_variations_to_css(value: &[ComponentValue]) -> Option<String> {
    parse_variation_settings(value).map(|s| variation_settings_to_css(&s))
}

/// `normal | [ <string> <number> ]#`.
fn parse_variation_settings(value: &[ComponentValue]) -> Option<Arc<[(Tag, f32)]>> {
    let mut input = Input::new(value);
    if input.expect_ident("normal") {
        return input.is_exhausted().then(|| Arc::from([]));
    }
    let mut out = Vec::new();
    for part in split_commas(value) {
        let mut i = Input::new(part);
        let tag = parse_tag(&mut i)?;
        let v = parse_number(&mut i)?;
        if !i.is_exhausted() || !v.is_finite() {
            return None;
        }
        out.push((tag, v));
    }
    Some(out.into())
}

fn ident_arg(args: &[ComponentValue]) -> Option<Arc<str>> {
    let mut i = Input::new(args);
    let s = i.ident()?;
    i.is_exhausted().then(|| Arc::from(s))
}

fn ident_list(args: &[ComponentValue]) -> Option<Vec<Arc<str>>> {
    split_commas(args).into_iter().map(ident_arg).collect()
}

/// One item of `font-variant-alternates` added to `a` (each at most once).
fn parse_alternate(input: &mut Input<'_>, a: &mut Alternates) -> bool {
    input
        .try_parse(|i| {
            if i.expect_ident("historical-forms") {
                if a.historical_forms {
                    return None;
                }
                a.historical_forms = true;
                return Some(());
            }
            let f = i.function()?;
            let name = f.name.to_ascii_lowercase();
            let args = &f.arguments[..];
            match name.as_str() {
                "styleset" | "character-variant" => {
                    let list = ident_list(args)?;
                    let slot = if name == "styleset" {
                        &mut a.styleset
                    } else {
                        &mut a.character_variant
                    };
                    if !slot.is_empty() || list.is_empty() {
                        return None;
                    }
                    *slot = list;
                }
                _ => {
                    let slot = match name.as_str() {
                        "stylistic" => &mut a.stylistic,
                        "swash" => &mut a.swash,
                        "ornaments" => &mut a.ornaments,
                        "annotation" => &mut a.annotation,
                        _ => return None,
                    };
                    if slot.is_some() {
                        return None;
                    }
                    *slot = Some(ident_arg(args)?);
                }
            }
            Some(())
        })
        .is_some()
}

fn parse_alternates(input: &mut Input<'_>) -> Option<Option<Arc<Alternates>>> {
    if input.expect_ident("normal") {
        return Some(None);
    }
    let mut a = Alternates::default();
    while parse_alternate(input, &mut a) {}
    (!a.is_normal()).then(|| Some(Arc::new(a)))
}

/// `normal | <string>` (one to four ASCII characters, trailing spaces
/// up to four).
fn parse_language_override(input: &mut Input<'_>) -> Option<Option<Tag>> {
    if input.expect_ident("normal") {
        return Some(None);
    }
    let s = input.string()?;
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 4 || !b.iter().all(|c| (0x20..=0x7e).contains(c)) {
        return None;
    }
    let mut tag = *b"    ";
    tag[..b.len()].copy_from_slice(b);
    Some(Some(tag))
}

fn language_to_css(tag: &Option<Tag>) -> String {
    match tag {
        None => "normal".into(),
        Some(t) => {
            let s = String::from_utf8_lossy(t);
            let mut out = String::new();
            serialize_string(s.trim_end_matches(' '), &mut out);
            out
        }
    }
}

fn synthesis_keyword(input: &mut Input<'_>, id: LonghandId) -> Option<Synthesis> {
    if id == L::FontSynthesisStyle {
        keyword(
            input,
            &[
                ("auto", Synthesis::Auto),
                ("none", Synthesis::None),
                ("oblique-only", Synthesis::ObliqueOnly),
            ],
        )
    } else {
        keyword(
            input,
            &[("auto", Synthesis::Auto), ("none", Synthesis::None)],
        )
    }
}

/// Parses a longhand of this module.
pub(crate) fn parse_longhand(id: LonghandId, value: &[ComponentValue]) -> Option<FontFeatureValue> {
    use FontFeatureValue as V;
    match id {
        L::FontFeatureSettings => return parse_feature_settings(value).map(V::FeatureSettings),
        L::FontVariationSettings => {
            return parse_variation_settings(value).map(V::VariationSettings);
        }
        _ => {}
    }
    let mut input = Input::new(value);
    let i = &mut input;
    let v = match id {
        L::FontVariantLigatures => V::Ligatures(parse_flags(i, LIGATURES, true)?),
        L::FontVariantCaps => V::Caps(keyword(i, CAPS)?),
        L::FontVariantNumeric => V::Numeric(parse_flags(i, NUMERIC, false)?),
        L::FontVariantEastAsian => V::EastAsian(parse_flags(i, EAST_ASIAN, false)?),
        L::FontVariantAlternates => V::Alternates(parse_alternates(i)?),
        L::FontVariantPosition => V::Position(keyword(i, POSITION)?),
        L::FontVariantEmoji => V::Emoji(keyword(i, EMOJI)?),
        L::FontKerning => V::Kerning(keyword(i, KERNING)?),
        L::FontOpticalSizing => V::OpticalSizing(keyword(i, &[("auto", true), ("none", false)])?),
        L::FontSynthesisWeight
        | L::FontSynthesisStyle
        | L::FontSynthesisSmallCaps
        | L::FontSynthesisPosition => V::Synthesis(synthesis_keyword(i, id)?),
        L::FontLanguageOverride => V::LanguageOverride(parse_language_override(i)?),
        _ => return None,
    };
    input.is_exhausted().then_some(v)
}

/// The initial specified value of a longhand of this module.
pub(crate) fn initial_value(id: LonghandId) -> FontFeatureValue {
    use FontFeatureValue as V;
    match id {
        L::FontFeatureSettings => V::FeatureSettings(Arc::from([])),
        L::FontVariationSettings => V::VariationSettings(Arc::from([])),
        L::FontVariantLigatures => V::Ligatures(0),
        L::FontVariantCaps => V::Caps(Caps::Normal),
        L::FontVariantNumeric => V::Numeric(0),
        L::FontVariantEastAsian => V::EastAsian(0),
        L::FontVariantAlternates => V::Alternates(None),
        L::FontVariantPosition => V::Position(VariantPosition::Normal),
        L::FontVariantEmoji => V::Emoji(Emoji::Normal),
        L::FontKerning => V::Kerning(Kerning::Auto),
        L::FontOpticalSizing => V::OpticalSizing(true),
        L::FontLanguageOverride => V::LanguageOverride(None),
        _ => V::Synthesis(Synthesis::Auto),
    }
}

/// The `font-variant` values: `normal | none | [ <ligatures> || <caps> ||
/// <alternates> || <numeric> || <east-asian> || <position> || <emoji> ]`,
/// one per longhand of [`VARIANT_LONGHANDS`].
fn parse_variant(value: &[ComponentValue]) -> Option<Vec<FontFeatureValue>> {
    use FontFeatureValue as V;
    let mut input = Input::new(value);
    let i = &mut input;
    let mut values: Vec<FontFeatureValue> = VARIANT_LONGHANDS
        .iter()
        .map(|id| initial_value(*id))
        .collect();
    if i.expect_ident("normal") {
        return i.is_exhausted().then_some(values);
    }
    if i.expect_ident("none") {
        values[0] = V::Ligatures(lig::NONE);
        return i.is_exhausted().then_some(values);
    }
    let (mut ligatures, mut numeric, mut east_asian) = (0, 0, 0);
    let (mut caps, mut position, mut emoji) = (None, None, None);
    let mut alternates = Alternates::default();
    let mut any = false;
    loop {
        if let Some(b) = flag(i, LIGATURES, ligatures) {
            ligatures |= b;
        } else if let Some(b) = flag(i, NUMERIC, numeric) {
            numeric |= b;
        } else if let Some(b) = flag(i, EAST_ASIAN, east_asian) {
            east_asian |= b;
        } else if caps.is_none()
            && let Some(c) = keyword(i, &CAPS[1..])
        {
            caps = Some(c);
        } else if position.is_none()
            && let Some(p) = keyword(i, &POSITION[1..])
        {
            position = Some(p);
        } else if emoji.is_none()
            && let Some(e) = keyword(i, &EMOJI[1..])
        {
            emoji = Some(e);
        } else if !parse_alternate(i, &mut alternates) {
            break;
        }
        any = true;
    }
    if !any || !i.is_exhausted() {
        return None;
    }
    values[0] = V::Ligatures(ligatures);
    values[1] = V::Caps(caps.unwrap_or_default());
    values[2] = V::Alternates((!alternates.is_normal()).then(|| Arc::new(alternates)));
    values[3] = V::Numeric(numeric);
    values[4] = V::EastAsian(east_asian);
    values[5] = V::Position(position.unwrap_or_default());
    values[6] = V::Emoji(emoji.unwrap_or_default());
    Some(values)
}

/// The `font-synthesis` values: `none | [ weight || style || oblique-only
/// || small-caps || position ]` (`style` and `oblique-only` exclusive),
/// one per longhand of [`SYNTHESIS_LONGHANDS`].
fn parse_synthesis(value: &[ComponentValue]) -> Option<[Synthesis; 4]> {
    let mut input = Input::new(value);
    let i = &mut input;
    let mut v = [Synthesis::None; 4];
    if i.expect_ident("none") {
        return i.is_exhausted().then_some(v);
    }
    let mut seen = [false; 4];
    let mut any = false;
    while let Some(id) = i.ident() {
        let (k, s) = match id.to_ascii_lowercase().as_str() {
            "weight" => (0, Synthesis::Auto),
            "style" => (1, Synthesis::Auto),
            "oblique-only" => (1, Synthesis::ObliqueOnly),
            "small-caps" => (2, Synthesis::Auto),
            "position" => (3, Synthesis::Auto),
            _ => return None,
        };
        if seen[k] {
            return None;
        }
        seen[k] = true;
        v[k] = s;
        any = true;
    }
    (any && i.is_exhausted()).then_some(v)
}

/// Parses `font-variant` or `font-synthesis` (`None`: another shorthand).
pub(crate) fn parse_shorthand(
    name: &str,
    value: &[ComponentValue],
) -> Option<Option<Vec<(LonghandId, SpecifiedValue)>>> {
    let wrap =
        |id: &LonghandId, v: FontFeatureValue| (*id, SpecifiedValue::FontFeature(Box::new(v)));
    Some(match name {
        "font-variant" => parse_variant(value).map(|vals| {
            VARIANT_LONGHANDS
                .iter()
                .zip(vals)
                .map(|(id, v)| wrap(id, v))
                .collect()
        }),
        "font-synthesis" => parse_synthesis(value).map(|vals| {
            SYNTHESIS_LONGHANDS
                .iter()
                .zip(vals)
                .map(|(id, v)| wrap(id, FontFeatureValue::Synthesis(v)))
                .collect()
        }),
        _ => return None,
    })
}

/// The declarations the `font` shorthand adds for this module's longhands
/// (`small_caps`: the shorthand's `font-variant-caps`).
pub(crate) fn font_shorthand_resets(small_caps: bool) -> Vec<(LonghandId, SpecifiedValue)> {
    FONT_RESET_LONGHANDS
        .iter()
        .map(|id| {
            let v = if *id == L::FontVariantCaps && small_caps {
                FontFeatureValue::Caps(Caps::SmallCaps)
            } else {
                initial_value(*id)
            };
            (*id, SpecifiedValue::FontFeature(Box::new(v)))
        })
        .collect()
}

/// Sorted by tag, the last setting of each tag kept.
fn sorted<T: Copy>(list: &[(Tag, T)]) -> Arc<[(Tag, T)]> {
    let mut out: Vec<(Tag, T)> = Vec::with_capacity(list.len());
    for (t, v) in list.iter().rev() {
        if !out.iter().any(|(u, _)| u == t) {
            out.push((*t, *v));
        }
    }
    out.sort_by_key(|a| a.0);
    out.into()
}

/// Applies a specified value to the element's computed values.
pub(crate) fn apply(id: LonghandId, v: &FontFeatureValue, cv: &mut ComputedValues) {
    use FontFeatureValue as V;
    let mut f = (*cv.font.features).clone();
    match (id, v) {
        (_, V::FeatureSettings(s)) => f.feature_settings = sorted(s),
        (_, V::VariationSettings(s)) => f.variation_settings = sorted(s),
        (_, V::Ligatures(x)) => f.ligatures = *x,
        (_, V::Caps(x)) => f.caps = *x,
        (_, V::Numeric(x)) => f.numeric = *x,
        (_, V::EastAsian(x)) => f.east_asian = *x,
        (_, V::Alternates(x)) => f.alternates = x.clone(),
        (_, V::Position(x)) => f.position = *x,
        (_, V::Emoji(x)) => f.emoji = *x,
        (_, V::Kerning(x)) => f.kerning = *x,
        (_, V::OpticalSizing(x)) => f.optical_sizing = *x,
        (_, V::LanguageOverride(x)) => f.language_override = *x,
        (L::FontSynthesisWeight, V::Synthesis(x)) => f.synthesis[0] = *x,
        (L::FontSynthesisStyle, V::Synthesis(x)) => f.synthesis[1] = *x,
        (L::FontSynthesisSmallCaps, V::Synthesis(x)) => f.synthesis[2] = *x,
        (L::FontSynthesisPosition, V::Synthesis(x)) => f.synthesis[3] = *x,
        _ => return,
    }
    set(cv, f);
}

/// Stores `f`, keeping the shared allocation when nothing changed.
fn set(cv: &mut ComputedValues, f: FontFeatures) {
    if *cv.font.features == f {
        return;
    }
    let font = Arc::make_mut(&mut cv.font);
    font.features = if f == *initial() {
        initial()
    } else {
        Arc::new(f)
    };
}

/// Copies longhand `id` from `src` to `dst` (`inherit` / `initial`).
/// Returns whether `id` belongs to this module.
pub(crate) fn copy_field(id: LonghandId, src: &ComputedValues, dst: &mut ComputedValues) -> bool {
    if !is_font_feature_longhand(id) {
        return false;
    }
    if Arc::ptr_eq(&src.font.features, &dst.font.features) {
        return true;
    }
    let s = &*src.font.features;
    let mut d = (*dst.font.features).clone();
    match id {
        L::FontFeatureSettings => d.feature_settings = s.feature_settings.clone(),
        L::FontVariationSettings => d.variation_settings = s.variation_settings.clone(),
        L::FontVariantLigatures => d.ligatures = s.ligatures,
        L::FontVariantCaps => d.caps = s.caps,
        L::FontVariantNumeric => d.numeric = s.numeric,
        L::FontVariantEastAsian => d.east_asian = s.east_asian,
        L::FontVariantAlternates => d.alternates = s.alternates.clone(),
        L::FontVariantPosition => d.position = s.position,
        L::FontVariantEmoji => d.emoji = s.emoji,
        L::FontKerning => d.kerning = s.kerning,
        L::FontOpticalSizing => d.optical_sizing = s.optical_sizing,
        L::FontSynthesisWeight => d.synthesis[0] = s.synthesis[0],
        L::FontSynthesisStyle => d.synthesis[1] = s.synthesis[1],
        L::FontSynthesisSmallCaps => d.synthesis[2] = s.synthesis[2],
        L::FontSynthesisPosition => d.synthesis[3] = s.synthesis[3],
        L::FontLanguageOverride => d.language_override = s.language_override,
        _ => {}
    }
    set(dst, d);
    true
}

/// Interpolates `font-variation-settings`: lists with the same axes
/// interpolate axis by axis (they are sorted), others discretely
/// (returns `false`).
pub(crate) fn interpolate_variations(
    a: &ComputedValues,
    b: &ComputedValues,
    p: f64,
    out: &mut ComputedValues,
) -> bool {
    let (x, y) = (
        &a.font.features.variation_settings,
        &b.font.features.variation_settings,
    );
    if x.len() != y.len() || x.iter().zip(y.iter()).any(|(s, t)| s.0 != t.0) {
        return false;
    }
    let list: Vec<(Tag, f32)> = x
        .iter()
        .zip(y.iter())
        .map(|(s, t)| {
            (
                s.0,
                (f64::from(s.1) + (f64::from(t.1) - f64::from(s.1)) * p) as f32,
            )
        })
        .collect();
    let mut f = (*out.font.features).clone();
    f.variation_settings = list.into();
    set(out, f);
    true
}

fn number(v: f32) -> String {
    // (The shortest text that reads back as `v`; `-0` is `0`.)
    if v == 0.0 { "0".into() } else { format!("{v}") }
}

fn feature_settings_to_css(list: &[(Tag, u32)]) -> String {
    if list.is_empty() {
        return "normal".into();
    }
    list.iter()
        .map(|(t, v)| {
            if *v == 1 {
                tag_to_css(t)
            } else {
                format!("{} {v}", tag_to_css(t))
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn variation_settings_to_css(list: &[(Tag, f32)]) -> String {
    if list.is_empty() {
        return "normal".into();
    }
    list.iter()
        .map(|(t, v)| format!("{} {}", tag_to_css(t), number(*v)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn keyword_text<T: PartialEq>(table: &[(&'static str, T)], v: &T) -> String {
    table
        .iter()
        .find(|(_, x)| x == v)
        .map_or("normal", |(k, _)| k)
        .to_owned()
}

fn synthesis_to_css(s: Synthesis) -> String {
    match s {
        Synthesis::Auto => "auto",
        Synthesis::None => "none",
        Synthesis::ObliqueOnly => "oblique-only",
    }
    .into()
}

/// The CSS text of a specified value.
fn value_to_css(v: &FontFeatureValue) -> String {
    use FontFeatureValue as V;
    match v {
        V::FeatureSettings(s) => feature_settings_to_css(s),
        V::VariationSettings(s) => variation_settings_to_css(s),
        V::Ligatures(x) => flags_to_css(*x, LIGATURES),
        V::Caps(x) => keyword_text(CAPS, x),
        V::Numeric(x) => flags_to_css(*x, NUMERIC),
        V::EastAsian(x) => flags_to_css(*x, EAST_ASIAN),
        V::Alternates(x) => x.as_deref().map_or("normal".into(), Alternates::to_css),
        V::Position(x) => keyword_text(POSITION, x),
        V::Emoji(x) => keyword_text(EMOJI, x),
        V::Kerning(x) => keyword_text(KERNING, x),
        V::OpticalSizing(x) => (if *x { "auto" } else { "none" }).into(),
        V::Synthesis(x) => synthesis_to_css(*x),
        V::LanguageOverride(x) => language_to_css(x),
    }
}

/// `font-variant` from its longhands' values (empty when the
/// combination has no shorthand text).
fn variant_to_css(vals: &[FontFeatureValue]) -> String {
    use FontFeatureValue as V;
    let initial: Vec<FontFeatureValue> = VARIANT_LONGHANDS
        .iter()
        .map(|id| initial_value(*id))
        .collect();
    if vals == &initial[..] {
        return "normal".into();
    }
    if let V::Ligatures(l) = vals[0]
        && l & lig::NONE != 0
    {
        return if vals[1..] == initial[1..] {
            "none".into()
        } else {
            String::new()
        };
    }
    vals.iter()
        .zip(&initial)
        .filter(|(v, i)| v != i)
        .map(|(v, _)| value_to_css(v))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `font-synthesis` from its longhands.
fn synthesis_shorthand_to_css(s: &[Synthesis; 4]) -> String {
    let mut out = Vec::new();
    if s[0] == Synthesis::Auto {
        out.push("weight");
    }
    match s[1] {
        Synthesis::Auto => out.push("style"),
        Synthesis::ObliqueOnly => out.push("oblique-only"),
        Synthesis::None => {}
    }
    if s[2] == Synthesis::Auto {
        out.push("small-caps");
    }
    if s[3] == Synthesis::Auto {
        out.push("position");
    }
    if out.is_empty() {
        "none".into()
    } else {
        out.join(" ")
    }
}

/// The canonical specified value of a declaration of one of this module's
/// properties as `element.style` reports it, or `None` when `property` is
/// not one of them or the value does not parse (`var()`, CSS-wide
/// keywords: those stay as written).
pub fn specified_value(property: &str, value: &str) -> Option<String> {
    let values = rustomium_css_parser::parse_component_values(value).output;
    if let Some(id) = LonghandId::from_name(property) {
        if !is_font_feature_longhand(id) {
            return None;
        }
        let v = parse_longhand(id, &values)?;
        // A math function stays one, simplified: `calc(0.7)`.
        let calc = |part: &[ComponentValue]| {
            part.iter()
                .any(|c| matches!(c, ComponentValue::Function(f) if crate::values::is_math_function(&f.name)))
        };
        let parts = split_commas(&values);
        if parts.iter().any(|p| calc(p)) {
            let item = |t: &Tag, n: String, p: &[ComponentValue]| {
                if calc(p) {
                    format!("{} calc({n})", tag_to_css(t))
                } else {
                    format!("{} {n}", tag_to_css(t))
                }
            };
            match &v {
                FontFeatureValue::FeatureSettings(list) => {
                    return Some(
                        list.iter()
                            .zip(&parts)
                            .map(|((t, n), p)| item(t, n.to_string(), p))
                            .collect::<Vec<_>>()
                            .join(", "),
                    );
                }
                FontFeatureValue::VariationSettings(list) => {
                    return Some(
                        list.iter()
                            .zip(&parts)
                            .map(|((t, n), p)| item(t, number(*n), p))
                            .collect::<Vec<_>>()
                            .join(", "),
                    );
                }
                _ => {}
            }
        }
        return Some(value_to_css(&v));
    }
    match property {
        "font-variant" => parse_variant(&values).map(|v| variant_to_css(&v)),
        "font-synthesis" => parse_synthesis(&values).map(|s| synthesis_shorthand_to_css(&s)),
        _ => None,
    }
}

/// `element.style` for `font-variant` / `font-synthesis` and their
/// longhands when only the other side is declared: a longhand from its
/// shorthand's declaration, a shorthand from all its longhands'
/// declarations (`""` when they cannot be one). `decl` gives the declared
/// text and importance of a property.
pub fn cssom_value(
    name: &str,
    decl: impl Fn(&str) -> Option<(String, bool)>,
) -> Option<(String, bool)> {
    let wide = |v: &str| crate::properties::CssWide::from_ident(v.trim()).is_some();
    let id = LonghandId::from_name(name);
    for (sh, longhands) in [
        ("font-variant", VARIANT_LONGHANDS),
        ("font-synthesis", SYNTHESIS_LONGHANDS),
    ] {
        if let Some(id) = id.filter(|id| longhands.contains(id)) {
            let (text, important) = decl(sh)?;
            if wide(&text) {
                return Some((text.trim().to_ascii_lowercase(), important));
            }
            let values = rustomium_css_parser::parse_component_values(&text).output;
            let v = parse_shorthand(sh, &values).flatten()?;
            return v.into_iter().find(|(l, _)| *l == id).map(|(_, v)| match v {
                SpecifiedValue::FontFeature(f) => (value_to_css(&f), important),
                _ => (String::new(), important),
            });
        }
        if name != sh {
            continue;
        }
        let decls: Vec<(String, bool)> = longhands
            .iter()
            .map(|l| decl(l.name()))
            .collect::<Option<_>>()?;
        let important = decls[0].1;
        let first = decls[0].0.trim().to_ascii_lowercase();
        if decls.iter().any(|(_, i)| *i != important) {
            return Some((String::new(), important));
        }
        if decls.iter().any(|(t, _)| wide(t)) {
            let same = decls
                .iter()
                .all(|(t, _)| t.trim().eq_ignore_ascii_case(&first));
            return Some((if same { first } else { String::new() }, important));
        }
        let mut parsed = Vec::new();
        for (l, (t, _)) in longhands.iter().zip(&decls) {
            let values = rustomium_css_parser::parse_component_values(t).output;
            parsed.push(parse_longhand(*l, &values)?);
        }
        let text = if sh == "font-variant" {
            variant_to_css(&parsed)
        } else {
            let mut s = [Synthesis::None; 4];
            for (o, v) in s.iter_mut().zip(&parsed) {
                if let FontFeatureValue::Synthesis(v) = v {
                    *o = *v;
                }
            }
            synthesis_shorthand_to_css(&s)
        };
        return Some((text, important));
    }
    None
}

/// The computed values of this module's properties and shorthands, as
/// `getComputedStyle()` serializes them.
pub fn serialize_computed(f: &FontFeatures, p: &mut impl FnMut(&str, String)) {
    use FontFeatureValue as V;
    let variant = [
        V::Ligatures(f.ligatures),
        V::Caps(f.caps),
        V::Alternates(f.alternates.clone()),
        V::Numeric(f.numeric),
        V::EastAsian(f.east_asian),
        V::Position(f.position),
        V::Emoji(f.emoji),
    ];
    for (id, v) in VARIANT_LONGHANDS.iter().zip(&variant) {
        p(id.name(), value_to_css(v));
    }
    p("font-variant", variant_to_css(&variant));
    p(
        "font-feature-settings",
        feature_settings_to_css(&f.feature_settings),
    );
    p(
        "font-variation-settings",
        variation_settings_to_css(&f.variation_settings),
    );
    p("font-kerning", keyword_text(KERNING, &f.kerning));
    p(
        "font-optical-sizing",
        (if f.optical_sizing { "auto" } else { "none" }).into(),
    );
    for (id, s) in SYNTHESIS_LONGHANDS.iter().zip(f.synthesis) {
        p(id.name(), synthesis_to_css(s));
    }
    p("font-synthesis", synthesis_shorthand_to_css(&f.synthesis));
    p(
        "font-language-override",
        language_to_css(&f.language_override),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{STD, style_of};

    #[test]
    fn variant_longhands_compute_and_inherit() {
        let html = format!(
            "{STD}<style>#x {{ font-variant-numeric: tabular-nums slashed-zero; \
             font-variant-caps: small-caps; font-variant-ligatures: no-common-ligatures; \
             font-feature-settings: \"liga\" 1, \"tnum\" 0, 'liga' off; font-kerning: none; \
             font-variation-settings: 'wght' 650, \"wdth\" 80, \"wght\" 700; \
             font-synthesis: weight; font-language-override: \"TRK\" }}</style>\
             <div id=x><p id=y></p></div><p id=z style=\"font: 12px serif\"></p>"
        );
        let y = style_of(&html, "y");
        let f = &y.font.features;
        assert_eq!(f.numeric, num::TABULAR | num::SLASHED_ZERO);
        assert_eq!(f.caps, Caps::SmallCaps);
        assert_eq!(f.ligatures, lig::NO_COMMON);
        assert_eq!(f.kerning, Kerning::None);
        // Sorted, the last setting of a tag kept.
        assert_eq!(&f.feature_settings[..], &[(*b"liga", 0), (*b"tnum", 0)]);
        assert_eq!(
            &f.variation_settings[..],
            &[(*b"wdth", 80.0), (*b"wght", 700.0)]
        );
        assert_eq!(
            f.synthesis,
            [
                Synthesis::Auto,
                Synthesis::None,
                Synthesis::None,
                Synthesis::None
            ]
        );
        assert_eq!(f.language_override, Some(*b"TRK "));
        let feats = f.shaping_features();
        // `font-kerning` first, `font-feature-settings` last.
        assert_eq!(feats.first(), Some(&(*b"kern", 0)));
        assert_eq!(feats.last(), Some(&(*b"tnum", 0)));
        assert!(feats.contains(&(*b"smcp", 1)));
        assert!(feats.contains(&(*b"zero", 1)));
        assert!(feats.contains(&(*b"clig", 0)));
        // Elements that set none of them share the initial values; the
        // `font` shorthand resets them.
        let z = style_of(&html, "z");
        assert!(Arc::ptr_eq(&z.font.features, &initial()));
        assert!(z.font.features.shaping_features().is_empty());
    }

    #[test]
    fn specified_values_serialize_canonically() {
        let v = |p: &str, s: &str| specified_value(p, s);
        let some = |s: &str| Some(s.to_owned());
        assert_eq!(
            v(
                "font-feature-settings",
                "\"dlig\" 1, \"smcp\" on, 'liga' off"
            ),
            some("\"dlig\", \"smcp\", \"liga\" 0")
        );
        assert_eq!(v("font-feature-settings", "\"aaaaa\""), None);
        assert_eq!(v("font-feature-settings", "\"aaaa\" 1.5"), None);
        assert_eq!(
            v("font-variation-settings", "'wght' 1e3, 'slnt' -450.0e-1"),
            some("\"wght\" 1000, \"slnt\" -45")
        );
        assert_eq!(
            v("font-variant-east-asian", "ruby full-width simplified"),
            some("simplified full-width ruby")
        );
        assert_eq!(
            v("font-variant-numeric", "tabular-nums proportional-nums"),
            None
        );
        assert_eq!(
            v("font-variant-alternates", "styleset(a, b) historical-forms"),
            some("historical-forms styleset(a, b)")
        );
        assert_eq!(v("font-variant-alternates", "swash(a, b)"), None);
        assert_eq!(
            v(
                "font-variant",
                "super tabular-nums all-small-caps no-contextual no-common-ligatures"
            ),
            some("no-common-ligatures no-contextual all-small-caps tabular-nums super")
        );
        assert_eq!(v("font-variant", "none small-caps"), None);
        assert_eq!(
            v("font-synthesis", "position oblique-only weight"),
            some("weight oblique-only position")
        );
        assert_eq!(v("font-synthesis", "style oblique-only"), None);
        assert_eq!(v("font-language-override", "\"en  \""), some("\"en\""));
        assert_eq!(v("font-language-override", "\"ENG  \""), None);
        assert_eq!(v("color", "red"), None);
    }

    #[test]
    fn computed_serialization() {
        let html = format!(
            "{STD}<style>#x {{ font-variant: small-caps tabular-nums; \
             font-synthesis-style: oblique-only; font-synthesis-weight: none }}</style><p id=x></p>"
        );
        let x = style_of(&html, "x");
        let mut out = Vec::new();
        serialize_computed(&x.font.features, &mut |k, v| out.push((k.to_owned(), v)));
        let get = |k: &str| out.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("font-variant"), Some("small-caps tabular-nums"));
        assert_eq!(get("font-variant-ligatures"), Some("normal"));
        assert_eq!(get("font-feature-settings"), Some("normal"));
        assert_eq!(
            get("font-synthesis"),
            Some("oblique-only small-caps position")
        );
        assert_eq!(get("font-optical-sizing"), Some("auto"));
    }
}
