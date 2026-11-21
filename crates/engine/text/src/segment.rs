//! Grapheme, word and line-break segmentation (UAX #29 / UAX #14) via ICU4X.
//!
//! All offsets are UTF-8 byte offsets into the input string.
//!
//! Only the rule-based segmenters are compiled in: scripts that need
//! dictionary/LSTM segmentation (Thai, Lao, Khmer, Myanmar) get no
//! word-internal break opportunities yet.

use icu_segmenter::options::{LineBreakOptions, WordBreakInvariantOptions};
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

fn is_hard_break_char(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\u{0B}' | '\u{0C}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// Returns line-break opportunities after position 0, ending with `text.len()`
/// (which is always reported as mandatory).
pub fn line_breaks(text: &str) -> Vec<LineBreak> {
    if text.is_empty() {
        return Vec::new();
    }
    let segmenter = LineSegmenter::new_for_non_complex_scripts(LineBreakOptions::default());
    segmenter
        .segment_str(text)
        .filter(|&offset| offset > 0)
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
