//! Grapheme, word and line-break segmentation (UAX #29 / UAX #14) via ICU4X.
//!
//! All offsets are UTF-8 byte offsets into the input string.
//!
//! Only the rule-based segmenters are compiled in: scripts that need
//! dictionary/LSTM segmentation (Thai, Lao, Khmer, Myanmar) get no
//! word-internal break opportunities yet.

use icu_segmenter::options::{
    LineBreakOptions, LineBreakStrictness, LineBreakWordOption, WordBreakInvariantOptions,
};
use icu_segmenter::{GraphemeClusterSegmenter, LineSegmenter, WordSegmenter};

/// Returns all grapheme cluster boundaries, including `0` and `text.len()`.
pub fn grapheme_boundaries(text: &str) -> Vec<usize> {
    if text.is_empty() {
        return vec![0];
    }
    GraphemeClusterSegmenter::new().segment_str(text).collect()
}

/// The grapheme boundary after `offset` (or `text.len()`).
pub fn next_grapheme_boundary(text: &str, offset: usize) -> usize {
    grapheme_boundaries(text)
        .into_iter()
        .find(|&b| b > offset)
        .unwrap_or(text.len())
}

/// The grapheme boundary before `offset` (or `0`).
pub fn prev_grapheme_boundary(text: &str, offset: usize) -> usize {
    grapheme_boundaries(text)
        .into_iter()
        .rev()
        .find(|&b| b < offset)
        .unwrap_or(0)
}

/// A segment produced by word segmentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WordSegment {
    /// Start byte offset.
    pub start: usize,
    /// End byte offset (exclusive).
    pub end: usize,
    /// `true` for words (letters, numbers, ideographs), `false` for spaces and punctuation.
    pub is_word: bool,
}

/// Splits `text` into word and non-word segments covering the whole string.
pub fn word_segments(text: &str) -> Vec<WordSegment> {
    let segmenter =
        WordSegmenter::new_for_non_complex_scripts(WordBreakInvariantOptions::default());
    let mut iter = segmenter.segment_str(text);
    let mut out = Vec::new();
    let mut prev = match iter.next() {
        Some(first) => first,
        None => return out,
    };
    while let Some(next) = iter.next() {
        out.push(WordSegment {
            start: prev,
            end: next,
            is_word: iter.is_word_like(),
        });
        prev = next;
    }
    out
}

/// Start of the word at or before `offset` (Ctrl+Left behaviour).
pub fn prev_word_boundary(text: &str, offset: usize) -> usize {
    word_segments(text)
        .into_iter()
        .rev()
        .find(|s| s.is_word && s.start < offset)
        .map_or(0, |s| s.start)
}

/// End of the word at or after `offset` (Ctrl+Right behaviour).
pub fn next_word_boundary(text: &str, offset: usize) -> usize {
    word_segments(text)
        .into_iter()
        .find(|s| s.is_word && s.end > offset)
        .map_or(text.len(), |s| s.end)
}

/// The word segment containing `offset` (used for double-click selection).
pub fn word_at(text: &str, offset: usize) -> Option<WordSegment> {
    word_segments(text)
        .into_iter()
        .find(|s| s.start <= offset && offset < s.end)
        .or_else(|| word_segments(text).into_iter().last())
}

/// A line-break opportunity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineBreak {
    /// Byte offset where a new line may start.
    pub offset: usize,
    /// `true` for mandatory breaks (after a newline character or at the end of text).
    pub mandatory: bool,
}

/// A letter or number (CJK included), between which `keep-all` keeps
/// words together.
fn is_letter_unit(c: char) -> bool {
    c.is_alphanumeric()
}

fn is_hiragana(c: char) -> bool {
    matches!(c, '\u{3041}'..='\u{309f}')
}

fn is_katakana(c: char) -> bool {
    matches!(c, '\u{30a0}'..='\u{30ff}' | '\u{31f0}'..='\u{31ff}')
}

fn is_kanji(c: char) -> bool {
    matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}')
}

fn is_hard_break_char(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\u{0B}' | '\u{0C}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// The strictness of line breaking rules (CSS `line-break`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Strictness {
    /// The strictest rules (CSS `strict`, and `auto`).
    #[default]
    Strict,
    /// CSS `normal`: breaks before small kana and some CJK marks.
    Normal,
    /// CSS `loose`: the least restrictive rules.
    Loose,
    /// CSS `anywhere`: a break opportunity at every grapheme boundary.
    Anywhere,
}

/// Breaks inside words (CSS `word-break`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WordRule {
    /// UAX #14 rules.
    #[default]
    Normal,
    /// Breaks between letters too (CSS `break-all`).
    BreakAll,
    /// No breaks between letters and numbers, CJK included (CSS
    /// `keep-all`).
    KeepAll,
    /// `keep-all`, plus breaks between phrases (CSS `auto-phrase`): an
    /// approximation for Japanese, before kanji or katakana that follow
    /// hiragana.
    AutoPhrase,
}

/// Line breaking rules: [`line_breaks_with`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct BreakRules {
    /// `line-break`.
    pub strictness: Strictness,
    /// `word-break`.
    pub word: WordRule,
}

/// Returns line-break opportunities after position 0, ending with `text.len()`
/// (which is always reported as mandatory).
pub fn line_breaks(text: &str) -> Vec<LineBreak> {
    line_breaks_with(text, BreakRules::default())
}

/// [`line_breaks`] with the given rules.
pub fn line_breaks_with(text: &str, rules: BreakRules) -> Vec<LineBreak> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut options = LineBreakOptions::default();
    options.strictness = Some(match rules.strictness {
        Strictness::Strict => LineBreakStrictness::Strict,
        Strictness::Normal => LineBreakStrictness::Normal,
        Strictness::Loose => LineBreakStrictness::Loose,
        Strictness::Anywhere => LineBreakStrictness::Anywhere,
    });
    // `keep-all` suppresses the opportunities between letters (UAX #14
    // classes AL, NU, ID and the like) of the normal rules; ICU's
    // keep-all tailoring also drops those after hyphens, so it is not
    // used.
    let keep_all = matches!(rules.word, WordRule::KeepAll | WordRule::AutoPhrase);
    options.word_option = Some(match rules.word {
        WordRule::BreakAll => LineBreakWordOption::BreakAll,
        _ => LineBreakWordOption::Normal,
    });
    let segmenter = LineSegmenter::new_for_non_complex_scripts(options);
    let phrase = rules.word == WordRule::AutoPhrase;
    segmenter
        .segment_str(text)
        .filter(|&offset| offset > 0)
        .filter(|&offset| {
            if !keep_all || offset == text.len() {
                return true;
            }
            let (Some(before), Some(after)) = (
                text[..offset].chars().next_back(),
                text[offset..].chars().next(),
            ) else {
                return true;
            };
            if !(is_letter_unit(before) && is_letter_unit(after)) {
                return true;
            }
            phrase && is_hiragana(before) && (is_kanji(after) || is_katakana(after))
        })
        .map(|offset| LineBreak {
            offset,
            mandatory: offset == text.len()
                || text[..offset]
                    .chars()
                    .next_back()
                    .is_some_and(is_hard_break_char),
        })
        .collect()
}
