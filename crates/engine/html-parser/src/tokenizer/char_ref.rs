//! Character reference helpers: named reference lookup and numeric fix-ups.
//!
//! <https://html.spec.whatwg.org/multipage/parsing.html#character-reference-state>

use super::entities::{LONGEST_NAME, NAMED_CHARACTER_REFERENCES};

/// Result of a longest-match search in the named character reference table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NamedMatch {
    /// The longest matching name: its length in bytes and its replacement.
    pub(crate) best: Option<(usize, &'static str)>,
    /// The input ended while a longer name was still possible, so more input
    /// could change the result.
    pub(crate) incomplete: bool,
}

/// Finds the longest name in the table that is a prefix of `input`.
///
/// The table is sorted by name bytes, so the candidates that share the prefix
/// read so far always form a contiguous range, which is narrowed with two
/// binary searches per input byte. No allocation; at most
/// `LONGEST_NAME` bytes of `input` are examined.
pub(crate) fn match_named(input: &str) -> NamedMatch {
    let table = &NAMED_CHARACTER_REFERENCES[..];
    let bytes = input.as_bytes();
    let (mut lo, mut hi) = (0, table.len());
    let mut best = None;
    for (k, &b) in bytes.iter().enumerate().take(LONGEST_NAME) {
        let range = &table[lo..hi];
        // Within the range all names share `bytes[..k]`; a name that ends at
        // `k` sorts before any longer one, so treat "no byte" as smallest.
        let start = range.partition_point(|(n, _)| n.as_bytes().get(k).is_none_or(|&x| x < b));
        let end = range.partition_point(|(n, _)| n.as_bytes().get(k).is_none_or(|&x| x <= b));
        hi = lo + end;
        lo += start;
        if lo == hi {
            return NamedMatch {
                best,
                incomplete: false,
            };
        }
        if table[lo].0.len() == k + 1 {
            best = Some((k + 1, table[lo].1));
        }
    }
    let consumed = bytes.len().min(LONGEST_NAME);
    let incomplete = table[lo..hi].iter().any(|(n, _)| n.len() > consumed);
    NamedMatch { best, incomplete }
}

/// The replacement table for C1 control references in the numeric character
/// reference end state.
///
/// <https://html.spec.whatwg.org/multipage/parsing.html#numeric-character-reference-end-state>
pub(crate) fn c1_replacement(code: u32) -> Option<char> {
    Some(match code {
        0x80 => '\u{20AC}',
        0x82 => '\u{201A}',
        0x83 => '\u{0192}',
        0x84 => '\u{201E}',
        0x85 => '\u{2026}',
        0x86 => '\u{2020}',
        0x87 => '\u{2021}',
        0x88 => '\u{02C6}',
        0x89 => '\u{2030}',
        0x8A => '\u{0160}',
        0x8B => '\u{2039}',
        0x8C => '\u{0152}',
        0x8E => '\u{017D}',
        0x91 => '\u{2018}',
        0x92 => '\u{2019}',
        0x93 => '\u{201C}',
        0x94 => '\u{201D}',
        0x95 => '\u{2022}',
        0x96 => '\u{2013}',
        0x97 => '\u{2014}',
        0x98 => '\u{02DC}',
        0x99 => '\u{2122}',
        0x9A => '\u{0161}',
        0x9B => '\u{203A}',
        0x9C => '\u{0153}',
        0x9E => '\u{017E}',
        0x9F => '\u{0178}',
        _ => return None,
    })
}

/// <https://infra.spec.whatwg.org/#noncharacter>
pub(crate) fn is_noncharacter(code: u32) -> bool {
    (0xFDD0..=0xFDEF).contains(&code) || (code & 0xFFFE == 0xFFFE && code <= 0x10FFFF)
}

/// <https://infra.spec.whatwg.org/#control> (C0 controls and U+007F..=U+009F).
pub(crate) fn is_control(code: u32) -> bool {
    code <= 0x1F || (0x7F..=0x9F).contains(&code)
}

/// <https://infra.spec.whatwg.org/#ascii-whitespace>
pub(crate) fn is_ascii_whitespace(code: u32) -> bool {
    matches!(code, 0x09 | 0x0A | 0x0C | 0x0D | 0x20)
}

/// True for characters that are parse errors when they appear in the input
/// stream (controls other than ASCII whitespace and NULL, and noncharacters).
///
/// <https://html.spec.whatwg.org/multipage/parsing.html#preprocessing-the-input-stream>
pub(crate) fn input_stream_error(c: char) -> Option<super::ErrorCode> {
    let code = u32::from(c);
    if code < 0x80 {
        // Fast path for ASCII.
        return (code != 0 && is_control(code) && !is_ascii_whitespace(code))
            .then_some(super::ErrorCode::ControlCharacterInInputStream);
    }
    if is_control(code) {
        Some(super::ErrorCode::ControlCharacterInInputStream)
    } else if is_noncharacter(code) {
        Some(super::ErrorCode::NoncharacterInInputStream)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_sorted_and_unique() {
        assert!(
            NAMED_CHARACTER_REFERENCES
                .windows(2)
                .all(|w| w[0].0.as_bytes() < w[1].0.as_bytes())
        );
        assert_eq!(NAMED_CHARACTER_REFERENCES.len(), 2231);
    }

    #[test]
    fn longest_match() {
        let m = match_named("notin;x");
        assert_eq!(m.best, Some((6, "\u{2209}")));
        assert!(!m.incomplete);
        let m = match_named("notit;");
        assert_eq!(m.best, Some((3, "\u{AC}")));
        let m = match_named("no");
        assert_eq!(m.best, None);
        assert!(m.incomplete);
        let m = match_named("not");
        assert_eq!(m.best, Some((3, "\u{AC}")));
        assert!(m.incomplete, "`notin;` etc. are still possible");
        assert_eq!(match_named("xyzzy").best, None);
        assert_eq!(match_named("amp;").best, Some((4, "&")));
        assert_eq!(
            match_named("NotNestedGreaterGreater;").best.map(|b| b.0),
            Some(24)
        );
        // Two-code-point replacement.
        assert_eq!(match_named("nvlt;").best, Some((5, "<\u{20D2}")));
    }

    #[test]
    fn classification() {
        assert!(is_noncharacter(0xFFFE) && is_noncharacter(0x10FFFF) && is_noncharacter(0xFDD0));
        assert!(!is_noncharacter(0xFFFD));
        assert_eq!(input_stream_error('\0'), None);
        assert_eq!(input_stream_error('\t'), None);
        assert!(input_stream_error('\u{1}').is_some());
        assert!(input_stream_error('\u{7F}').is_some());
        assert!(input_stream_error('\u{85}').is_some());
        assert!(input_stream_error('\u{FFFF}').is_some());
        assert_eq!(c1_replacement(0x80), Some('\u{20AC}'));
        assert_eq!(c1_replacement(0x81), None);
    }
}
