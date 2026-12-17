//! Shaping text a word at a time, with a cache of shaped words.
//!
//! Layout shapes each text run of a paragraph as a whole. Long paragraphs
//! of new text (an editor loading a document, a page of articles) are
//! shaped once per pass, at the cost of running the shaper over every
//! character, although most of their words occur many times. Browsers
//! shape such text word by word with a cache of shaped words (Blink's
//! `CachingWordShaper`, WebKit's `WidthCache`): the result is the same as
//! shaping the run whole **when no glyph substitution or positioning of the
//! font involves the space glyph** (no kerning pair, ligature or contextual
//! rule reaches across a space), and the run needs one font, one script
//! and one direction.
//!
//! [`FontContext::shape_with_direction`](crate::FontContext::shape_with_direction)
//! takes this path ([`plain_text`], [`space_is_inert`]) for left-to-right
//! text in Latin script and common punctuation shaped with the first font
//! of its stack, which covers every character: the runs come out exactly
//! as the run-at-once path would shape them (one run in the primary font,
//! script `Latn`, level 0), only assembled from cached words.
//!
//! A *word* here is a maximal run of non-space characters with the spaces
//! after it ("word␣"); leading spaces form a word of their own.

use std::collections::HashMap;

use skrifa::MetadataProvider;
use skrifa::raw::tables::gpos::{PairPos, PositionSubtables};
use skrifa::raw::tables::gsub::SubstitutionSubtables;
use skrifa::raw::tables::kern::SubtableKind;
use skrifa::raw::tables::layout::{
    ChainedSequenceContext, ClassDef, CoverageTable, LookupFlag, SequenceContext,
};
use skrifa::raw::types::GlyphId;
use skrifa::raw::{ReadError, TableProvider};

use crate::shape::ShapedGlyph;

/// Whether every character of `text` is one the word path shapes: Latin
/// letters (Basic Latin, Latin-1, Latin Extended-A and -B), digits, ASCII
/// and Latin-1 punctuation and symbols, the space and the no-break space,
/// and the general punctuation from the hyphen on (dashes, quotes,
/// ellipsis, primes); no controls, no soft hyphen, no format characters,
/// no combining marks. Such text is one script run (`Latn`, the common
/// characters taking the script of the letters) and one bidi level in a
/// left-to-right paragraph.
pub(crate) fn plain_text(text: &str) -> bool {
    // (Checked by bytes as far as it is ASCII.)
    let ascii = |b: &u8| matches!(b, 0x20..=0x7E);
    let bytes = text.as_bytes();
    let mut plain = 0;
    for c in bytes.chunks(32) {
        if !c.iter().fold(true, |all, b| all & ascii(b)) {
            break;
        }
        plain += c.len();
    }
    // (A chunk's end is a char boundary: all before it is ASCII.)
    text[plain..].chars().all(|c| {
        matches!(c as u32,
            0x20..=0x7E | 0xA0..=0xAC | 0xAE..=0x24F | 0x2010..=0x2027 | 0x2030..=0x205E)
    })
}

/// The words of `text` (see the module docs): byte ranges covering it.
pub(crate) fn words(text: &str) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
    let bytes = text.as_bytes();
    let mut start = 0;
    std::iter::from_fn(move || {
        if start >= bytes.len() {
            return None;
        }
        let mut i = start;
        // (Leading spaces of the text: a word of their own.)
        if bytes[i] != b' ' {
            while i < bytes.len() && bytes[i] != b' ' {
                i += 1;
            }
        }
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        let word = start..i;
        start = i;
        Some(word)
    })
}

/// Whether the space glyph of the face takes part in no substitution or
/// positioning that involves another glyph (see the module docs), so text
/// can be shaped a word at a time. Conservative: a table or format this
/// does not analyse (AAT tables, `kern` formats other than 0, the 24-bit
/// layout formats), a lookup that skips base glyphs, or a read error count
/// as involving the space.
pub(crate) fn space_is_inert(data: &[u8], index: u32) -> bool {
    let Ok(font) = skrifa::FontRef::from_index(data, index) else {
        return false;
    };
    inert(&font).unwrap_or(false)
}

fn inert(font: &skrifa::FontRef<'_>) -> Result<bool, ReadError> {
    if font.morx().is_ok() || font.kerx().is_ok() || font.mort().is_ok() {
        return Ok(false);
    }
    let Some(space) = font.charmap().map(' ') else {
        return Ok(false);
    };
    // A space classified as anything but a base glyph (or not at all) may
    // be skipped by lookups.
    if let Ok(gdef) = font.gdef()
        && let Some(classes) = gdef.glyph_class_def()
        && !matches!(classes?.get(space), 0 | 1)
    {
        return Ok(false);
    }
    if let Ok(kern) = font.kern() {
        for subtable in kern.subtables() {
            match subtable?.kind()? {
                SubtableKind::Format0(pairs) => {
                    if pairs.pairs().iter().any(|p| {
                        GlyphId::from(p.left()) == space || GlyphId::from(p.right()) == space
                    }) {
                        return Ok(false);
                    }
                }
                _ => return Ok(false),
            }
        }
    }
    if let Ok(gsub) = font.gsub() {
        for lookup in gsub.lookup_list()?.lookups().iter() {
            let lookup = lookup?;
            if lookup
                .lookup_flag()
                .contains(LookupFlag::IGNORE_BASE_GLYPHS)
                || gsub_involves(&lookup.subtables()?, space)?
            {
                return Ok(false);
            }
        }
    }
    if let Ok(gpos) = font.gpos() {
        for lookup in gpos.lookup_list()?.lookups().iter() {
            let lookup = lookup?;
            if lookup
                .lookup_flag()
                .contains(LookupFlag::IGNORE_BASE_GLYPHS)
                || gpos_involves(&lookup.subtables()?, space)?
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn covers(coverage: Result<CoverageTable<'_>, ReadError>, g: GlyphId) -> Result<bool, ReadError> {
    Ok(coverage?.get(g).is_some())
}

fn class_of(classes: Result<ClassDef<'_>, ReadError>, g: GlyphId) -> Result<u32, ReadError> {
    Ok(classes?.get(g))
}

/// Whether a substitution lookup can involve the space glyph together with
/// another glyph. Single, multiple and alternate substitutions read one
/// glyph: they shape a space the same inside a word as inside a run.
fn gsub_involves(subtables: &SubstitutionSubtables<'_>, space: GlyphId) -> Result<bool, ReadError> {
    use skrifa::raw::tables::gsub::{LigatureSubst, ReverseChainSingleSubst};
    match subtables {
        SubstitutionSubtables::Single(_)
        | SubstitutionSubtables::Multiple(_)
        | SubstitutionSubtables::Alternate(_)
        | SubstitutionSubtables::EmptyExtension => Ok(false),
        SubstitutionSubtables::Ligature(list) => {
            for t in list.iter() {
                let LigatureSubst::Format1(t) = t? else {
                    return Ok(true);
                };
                if covers(t.coverage(), space)? {
                    return Ok(true);
                }
                for set in t.ligature_sets().iter() {
                    for lig in set?.ligatures().iter() {
                        if lig?
                            .component_glyph_ids()
                            .iter()
                            .any(|g| GlyphId::from(g.get()) == space)
                        {
                            return Ok(true);
                        }
                    }
                }
            }
            Ok(false)
        }
        SubstitutionSubtables::Contextual(list) => {
            for t in list.iter() {
                if context_involves(&t?, space)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        SubstitutionSubtables::ChainContextual(list) => {
            for t in list.iter() {
                if chain_involves(&t?, space)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        SubstitutionSubtables::Reverse(list) => {
            for t in list.iter() {
                let ReverseChainSingleSubst::Format1(t) = t? else {
                    return Ok(true);
                };
                if covers(t.coverage(), space)? {
                    return Ok(true);
                }
                for c in t
                    .backtrack_coverages()
                    .iter()
                    .chain(t.lookahead_coverages().iter())
                {
                    if covers(c, space)? {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
    }
}

/// Whether a positioning lookup can involve the space glyph together with
/// another glyph (a single adjustment of the space itself does not).
fn gpos_involves(subtables: &PositionSubtables<'_>, space: GlyphId) -> Result<bool, ReadError> {
    use skrifa::raw::tables::gpos::{CursivePos, MarkBasePos, MarkLigPos, MarkMarkPos};
    match subtables {
        PositionSubtables::Single(_) | PositionSubtables::EmptyExtension => Ok(false),
        PositionSubtables::Pair(list) => {
            for t in list.iter() {
                if pair_involves(&t?, space)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        PositionSubtables::Cursive(list) => {
            for t in list.iter() {
                let CursivePos::Format1(t) = t? else {
                    return Ok(true);
                };
                if covers(t.coverage(), space)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        PositionSubtables::MarkToBase(list) => {
            for t in list.iter() {
                let MarkBasePos::Format1(t) = t? else {
                    return Ok(true);
                };
                if covers(t.mark_coverage(), space)? || covers(t.base_coverage(), space)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        PositionSubtables::MarkToLig(list) => {
            for t in list.iter() {
                let MarkLigPos::Format1(t) = t? else {
                    return Ok(true);
                };
                if covers(t.mark_coverage(), space)? || covers(t.ligature_coverage(), space)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        PositionSubtables::MarkToMark(list) => {
            for t in list.iter() {
                let MarkMarkPos::Format1(t) = t? else {
                    return Ok(true);
                };
                if covers(t.mark1_coverage(), space)? || covers(t.mark2_coverage(), space)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        PositionSubtables::Contextual(list) => {
            for t in list.iter() {
                if context_involves(&t?, space)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        PositionSubtables::ChainContextual(list) => {
            for t in list.iter() {
                if chain_involves(&t?, space)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
    }
}

/// A pair adjustment involves the space when it is a first glyph, a second
/// glyph of a pair, or (class pairs) in a second class some first class
/// adjusts.
fn pair_involves(t: &PairPos<'_>, space: GlyphId) -> Result<bool, ReadError> {
    match t {
        PairPos::Format1(t) => {
            if covers(t.coverage(), space)? {
                return Ok(true);
            }
            for set in t.pair_sets().iter() {
                for record in set?.pair_value_records().iter() {
                    if GlyphId::from(record?.second_glyph()) == space {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
        PairPos::Format2(t) => {
            if covers(t.coverage(), space)? {
                return Ok(true);
            }
            let class2 = class_of(t.class_def2(), space)? as usize;
            for record in t.class1_records().iter() {
                let record = record?;
                let values = record.class2_records().get(class2)?;
                if !zero(values.value_record1()) || !zero(values.value_record2()) {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        _ => Ok(true),
    }
}

fn zero(v: &skrifa::raw::tables::gpos::ValueRecord<'_>) -> bool {
    [
        v.x_placement(),
        v.y_placement(),
        v.x_advance(),
        v.y_advance(),
    ]
    .iter()
    .all(|x| x.unwrap_or(0) == 0)
        && v.x_placement_device().is_none()
        && v.y_placement_device().is_none()
        && v.x_advance_device().is_none()
        && v.y_advance_device().is_none()
}

fn context_involves(t: &SequenceContext<'_>, space: GlyphId) -> Result<bool, ReadError> {
    match t {
        SequenceContext::Format1(t) => {
            if covers(t.coverage(), space)? {
                return Ok(true);
            }
            for set in t.seq_rule_sets().iter().flatten() {
                for rule in set?.seq_rules().iter() {
                    if rule?
                        .input_sequence()
                        .iter()
                        .any(|g| GlyphId::from(g.get()) == space)
                    {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
        SequenceContext::Format2(t) => {
            if covers(t.coverage(), space)? {
                return Ok(true);
            }
            let class = class_of(t.class_def(), space)?;
            for set in t.class_seq_rule_sets().iter().flatten() {
                for rule in set?.class_seq_rules().iter() {
                    if rule?
                        .input_sequence()
                        .iter()
                        .any(|c| u32::from(c.get()) == class)
                    {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
        SequenceContext::Format3(t) => {
            for c in t.coverages().iter() {
                if covers(c, space)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        _ => Ok(true),
    }
}

fn chain_involves(t: &ChainedSequenceContext<'_>, space: GlyphId) -> Result<bool, ReadError> {
    match t {
        ChainedSequenceContext::Format1(t) => {
            if covers(t.coverage(), space)? {
                return Ok(true);
            }
            for set in t.chained_seq_rule_sets().iter().flatten() {
                for rule in set?.chained_seq_rules().iter() {
                    let rule = rule?;
                    let is_space = |g: &skrifa::raw::types::BigEndian<
                        skrifa::raw::types::GlyphId16,
                    >| { GlyphId::from(g.get()) == space };
                    if rule.backtrack_sequence().iter().any(is_space)
                        || rule.input_sequence().iter().any(is_space)
                        || rule.lookahead_sequence().iter().any(is_space)
                    {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
        ChainedSequenceContext::Format2(t) => {
            if covers(t.coverage(), space)? {
                return Ok(true);
            }
            let back = class_of(t.backtrack_class_def(), space)?;
            let input = class_of(t.input_class_def(), space)?;
            let ahead = class_of(t.lookahead_class_def(), space)?;
            for set in t.chained_class_seq_rule_sets().iter().flatten() {
                for rule in set?.chained_class_seq_rules().iter() {
                    let rule = rule?;
                    if rule
                        .backtrack_sequence()
                        .iter()
                        .any(|c| u32::from(c.get()) == back)
                        || rule
                            .input_sequence()
                            .iter()
                            .any(|c| u32::from(c.get()) == input)
                        || rule
                            .lookahead_sequence()
                            .iter()
                            .any(|c| u32::from(c.get()) == ahead)
                    {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
        ChainedSequenceContext::Format3(t) => {
            for c in t
                .backtrack_coverages()
                .iter()
                .chain(t.input_coverages().iter())
                .chain(t.lookahead_coverages().iter())
            {
                if covers(c, space)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        _ => Ok(true),
    }
}

/// Shaped words by text, for one text style (see [`WordCache`]).
#[derive(Debug, Default)]
struct Words {
    current: HashMap<Box<str>, Option<Box<[ShapedGlyph]>>, BuildHash>,
    previous: HashMap<Box<str>, Option<Box<[ShapedGlyph]>>, BuildHash>,
}

type BuildHash = std::hash::BuildHasherDefault<crate::shape::FxHasher>;

/// The words shaped by [`crate::FontContext`]'s word path, per text style
/// (the style's hash; the style itself is compared on lookup). Like the
/// shaped-line cache, two generations: a generation that reaches
/// [`WORD_CACHE_BYTES`] (estimated heap bytes) becomes the previous one,
/// whose entries move back on use, and the oldest is dropped. A word the
/// primary font has no glyph for is remembered as `None` (the text takes
/// the run-at-once path).
#[derive(Debug, Default)]
pub(crate) struct WordCache {
    generation: u64,
    /// Per text style (by hash): the font its words are shaped with (the
    /// first of its stack, with the style's variations), `None` if the
    /// style does not take the word path (the font involves the space,
    /// or is limited by a `unicode-range`). The decision is cached, as
    /// most shaping requests do not take the path.
    fonts: HashMap<u64, Vec<(crate::TextStyle, Option<crate::Font>)>, BuildHash>,
    styles: Vec<(u64, crate::TextStyle, Words)>,
    bytes: usize,
    entries: usize,
    pub(crate) hits: u64,
    pub(crate) misses: u64,
}

/// Estimated heap bytes of a generation of shaped words: the cache holds at
/// most about twice that. (The vocabulary of a long document fits in one:
/// the 225 kB novel of Speedometer's editor tests has 9,100 distinct
/// words, 2.3 MB shaped, per style.)
const WORD_CACHE_BYTES: usize = 4 << 20;

/// Words longer than this are shaped but not kept (a long run without
/// spaces, such as a URL, rarely comes back as a word).
pub(crate) const MAX_WORD: usize = 48;

fn entry_bytes(word: &str, glyphs: Option<&[ShapedGlyph]>) -> usize {
    // (Key and value boxes, the table slot.)
    word.len() + glyphs.map_or(0, std::mem::size_of_val) + 64
}

impl WordCache {
    fn check_generation(&mut self, generation: u64) {
        if self.generation != generation {
            self.clear();
            self.generation = generation;
        }
    }

    /// The word-path font of `style` (see [`WordCache::fonts`]), if
    /// decided.
    pub(crate) fn font_for(
        &mut self,
        generation: u64,
        hash: u64,
        style: &crate::TextStyle,
    ) -> Option<Option<crate::Font>> {
        self.check_generation(generation);
        self.fonts
            .get(&hash)?
            .iter()
            .find(|(s, _)| s == style)
            .map(|(_, f)| f.clone())
    }

    pub(crate) fn set_font(
        &mut self,
        hash: u64,
        style: &crate::TextStyle,
        font: Option<crate::Font>,
    ) {
        // (Bounded: pages use a few hundred text styles at most.)
        if self.fonts.len() >= 4096 {
            self.fonts.clear();
        }
        self.fonts
            .entry(hash)
            .or_default()
            .push((style.clone(), font));
    }

    /// The table of `style` (created if needed), after dropping everything
    /// if the fonts changed.
    pub(crate) fn style_index(
        &mut self,
        generation: u64,
        hash: u64,
        style: &crate::TextStyle,
    ) -> usize {
        self.check_generation(generation);
        self.styles
            .retain(|(_, _, w)| !w.current.is_empty() || !w.previous.is_empty());
        if let Some(i) = self
            .styles
            .iter()
            .position(|(h, s, _)| *h == hash && s == style)
        {
            return i;
        }
        self.styles.push((hash, style.clone(), Words::default()));
        self.styles.len() - 1
    }

    /// The shaped glyphs of `word` in the style at `index`: `Some(None)`
    /// for a word known not to be shaped by the primary font, `None` if
    /// not cached.
    pub(crate) fn get(&mut self, index: usize, word: &str) -> Option<Option<&[ShapedGlyph]>> {
        let words = &mut self.styles[index].2;
        if !words.current.contains_key(word) {
            let (key, value) = words.previous.remove_entry(word)?;
            self.bytes += entry_bytes(&key, value.as_deref());
            self.entries += 1;
            words.current.insert(key, value);
        }
        self.hits += 1;
        words.current.get(word).map(Option::as_deref)
    }

    pub(crate) fn insert(&mut self, index: usize, word: &str, glyphs: Option<Box<[ShapedGlyph]>>) {
        self.misses += 1;
        if self.bytes >= WORD_CACHE_BYTES {
            for (_, _, words) in &mut self.styles {
                let mut oldest = std::mem::take(&mut words.previous);
                oldest.clear();
                words.previous = std::mem::replace(&mut words.current, oldest);
            }
            // (Styles with nothing left go in `style_index`: `index`
            // stays valid until the text is shaped.)
            self.bytes = 0;
            self.entries = 0;
        }
        self.bytes += entry_bytes(word, glyphs.as_deref());
        self.entries += 1;
        self.styles[index].2.current.insert(word.into(), glyphs);
    }

    pub(crate) fn clear(&mut self) {
        self.fonts.clear();
        self.styles.clear();
        self.bytes = 0;
        self.entries = 0;
    }

    /// Entries and estimated heap bytes of both generations.
    pub(crate) fn size(&self) -> (usize, usize) {
        let mut entries = 0;
        let mut bytes = 0;
        for (_, _, words) in &self.styles {
            for map in [&words.current, &words.previous] {
                entries += map.len();
                bytes += map
                    .iter()
                    .map(|(k, v)| entry_bytes(k, v.as_deref()))
                    .sum::<usize>();
            }
        }
        (entries, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_cover_the_text() {
        fn split(t: &str) -> Vec<&str> {
            words(t).map(|r| &t[r]).collect()
        }
        assert_eq!(split("one two  three"), ["one ", "two  ", "three"]);
        assert_eq!(split("  lead trail "), ["  ", "lead ", "trail "]);
        assert_eq!(split(""), Vec::<&str>::new());
        assert_eq!(split("x"), ["x"]);
    }

    const SAMPLES: [&str; 6] = [
        "The quick brown fox jumps over the lazy dog. AVA To Ty We Yo",
        "  leading spaces, “quoted” text — with dashes… and 12,345.67 × 8",
        "fi fl ffi office affluent Wave AWAY LT Yacht 'quote' \"double\"",
        "Ünïcödé façade naïve coöperate ŁÓDŹ Ǆ ǅ",
        "trailing   ",
        "averyveryveryveryverylongwordthatisnotkeptinthewordcachebecauseitislong x",
    ];

    /// Shapes `text` through the cached path and at once (the path it
    /// replaces) and compares them; returns whether the word path applied.
    fn same_as_at_once(cx: &mut crate::FontContext, text: &str, style: &crate::TextStyle) -> bool {
        let words = cx.shape_by_words(text, style, crate::bidi::BaseDirection::Ltr);
        let again = cx.shape_by_words(text, style, crate::bidi::BaseDirection::Ltr);
        let whole = cx.shape_uncached(text, style, crate::bidi::BaseDirection::Ltr);
        match (words, again) {
            (Some(a), Some(b)) => {
                assert_eq!(a, whole, "{text:?} in {:?}", style.families);
                assert_eq!(b, whole, "{text:?} (cached) in {:?}", style.families);
                true
            }
            (None, None) => false,
            _ => panic!("the word path changed its mind for {text:?}"),
        }
    }

    #[test]
    fn words_shape_as_the_whole_run_in_bundled_fonts() {
        let mut cx = crate::FontContext::bundled_only();
        for size in [11.0, 16.0, 23.5] {
            for weight in [400.0, 700.0] {
                let style = crate::TextStyle {
                    size,
                    weight: crate::FontWeight(weight),
                    ..crate::TextStyle::default()
                };
                for text in SAMPLES {
                    same_as_at_once(&mut cx, text, &style);
                }
            }
        }
    }

    /// The installed fonts the benchmarks and common pages use (skipped
    /// where they are missing): every face the word path takes must give
    /// the run-at-once result. Prints which faces qualify.
    #[test]
    fn words_shape_as_the_whole_run_in_system_fonts() {
        let mut cx = crate::FontContext::with_system_fonts();
        for family in [
            "Verdana",
            "Arial",
            "Segoe UI",
            "Times New Roman",
            "Georgia",
            "Tahoma",
            "Calibri",
            "Courier New",
            "DejaVu Sans",
            "Liberation Sans",
            "Helvetica",
        ] {
            let style = crate::TextStyle {
                families: vec![crate::FontFamily::named(family)],
                ..crate::TextStyle::default()
            };
            let mut applied = false;
            for text in SAMPLES {
                applied |= same_as_at_once(&mut cx, text, &style);
            }
            let primary = cx
                .resolve(&style)
                .into_iter()
                .next()
                .map(|f| f.family_name().to_owned());
            eprintln!("{family} ({primary:?}): word path {applied}");
        }
    }

    /// Generations turn over while a text is shaped (indices of styles
    /// stay valid), and the cache stays within its budget.
    #[test]
    fn the_cache_turns_over() {
        // (A system face the word path takes, where there is one.)
        let mut cx = crate::FontContext::with_system_fonts();
        let mut text = String::new();
        for i in 0..40_000 {
            text.push_str(&format!("w{i} "));
        }
        for size in [12.0, 13.0, 14.0] {
            let style = crate::TextStyle {
                size,
                families: vec![crate::FontFamily::named("Verdana")],
                ..crate::TextStyle::default()
            };
            if !same_as_at_once(&mut cx, &text, &style) {
                eprintln!("no face for the word path: not tested");
                return;
            }
        }
        assert!(cx.word_cache.size().1 <= 2 * WORD_CACHE_BYTES + 4096);
    }

    /// The cluster extents of the linear path (glyphs in logical order) are
    /// those of the general one: each cluster ends at the next start in
    /// logical order.
    #[test]
    fn cluster_extents_of_ordered_runs() {
        fn reference(run: &crate::ShapedRun, out: &mut Vec<crate::ClusterExtent>) {
            let mut starts: Vec<usize> = run.glyphs.iter().map(|g| g.cluster as usize).collect();
            starts.sort_unstable();
            starts.dedup();
            let end_of = |start: usize| match starts.binary_search(&start) {
                Ok(i) => starts.get(i + 1).copied().unwrap_or(run.range.end),
                Err(_) => run.range.end,
            };
            let mut pen = run.x;
            let first_new = out.len();
            for g in &run.glyphs {
                let start = g.cluster as usize;
                let in_run = out.len() > first_new;
                match out.last_mut() {
                    Some(last) if in_run && last.start == start => last.x1 = pen + g.x_advance,
                    _ => out.push(crate::ClusterExtent {
                        start,
                        end: end_of(start),
                        x0: pen,
                        x1: pen + g.x_advance,
                        rtl: run.is_rtl(),
                    }),
                }
                pen += g.x_advance;
            }
        }
        let mut cx = crate::FontContext::bundled_only();
        let style = crate::TextStyle::default();
        for text in SAMPLES.iter().copied().chain([
            "office ffi fl e\u{301}e\u{301} x\u{308}\u{301}",
            "mixed שלום עולם and text",
            "\u{915}\u{94d}\u{937} देवनागरी",
        ]) {
            let shaped = cx.shape_uncached(text, &style, crate::bidi::BaseDirection::Auto);
            let mut expected = Vec::new();
            for run in &shaped.runs {
                reference(run, &mut expected);
            }
            assert_eq!(shaped.clusters, expected, "{text:?}");
        }
    }

    #[test]
    fn plain_text_is_latin_and_punctuation() {
        assert!(plain_text("Ünïcödé “quotes” — and… 12 × 3"));
        assert!(!plain_text("soft\u{ad}hyphen"));
        assert!(!plain_text("tab\there"));
        assert!(!plain_text("שלום"));
        assert!(!plain_text("e\u{301}"));
        assert!(!plain_text("zero\u{200b}width"));
    }
}
