//! Bidirectional text primitives (UAX #9) via `unicode-bidi`.

use std::ops::Range;

use unicode_bidi::{BidiInfo, Level};

/// Paragraph base direction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BaseDirection {
    /// Determined from the first strong character (rules P2/P3); LTR if none.
    #[default]
    Auto,
    /// Left-to-right.
    Ltr,
    /// Right-to-left.
    Rtl,
}

/// A maximal run of text with one embedding level, in logical order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BidiRun {
    /// Byte range in the source text.
    pub range: Range<usize>,
    /// Embedding level; odd levels are right-to-left.
    pub level: u8,
}

impl BidiRun {
    /// Whether this run is right-to-left.
    pub fn is_rtl(&self) -> bool {
        self.level % 2 == 1
    }
}

/// Result of resolving embedding levels for a text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BidiLevels {
    /// Level of each byte of the text.
    pub levels: Vec<u8>,
    /// Level of the first paragraph (0 for LTR, 1 for RTL).
    pub base_level: u8,
}

impl BidiLevels {
    /// Resolves levels for `text`.
    pub fn new(text: &str, base: BaseDirection) -> Self {
        // ASCII has no right-to-left characters and no explicit embedding
        // controls: in a left-to-right or auto paragraph every level is 0
        // (the common case, e.g. every cell of a table of numbers).
        // So has text below the Hebrew block (Latin, Greek, Cyrillic,
        // Armenian, combining marks) and the Latin and Greek extensions,
        // general punctuation (bar the right-to-left mark and the explicit
        // embedding, override and isolate controls), symbols and arrows
        // up to U+2BFF: no character of bidi class R, AL or AN and no
        // explicit formatting character, so the paragraph is left to
        // right and nothing in it is raised (European numbers take the
        // preceding strong L, or the left-to-right start of the
        // paragraph). Most pages' text with curly quotes and dashes.
        if base != BaseDirection::Rtl && (text.is_ascii() || text.chars().all(never_raised)) {
            return Self {
                levels: vec![0; text.len()],
                base_level: 0,
            };
        }
        let default = match base {
            BaseDirection::Auto => None,
            BaseDirection::Ltr => Some(Level::ltr()),
            BaseDirection::Rtl => Some(Level::rtl()),
        };
        let info = BidiInfo::new(text, default);
        let base_level = info.paragraphs.first().map_or(0, |p| p.level.number());
        let levels = if info.has_rtl() || base_level != 0 {
            // Levels after rule L1 (trailing whitespace reset), paragraph by paragraph.
            let mut out = Vec::with_capacity(text.len());
            for para in &info.paragraphs {
                out.extend(
                    info.reordered_levels(para, para.range.clone())[para.range.clone()]
                        .iter()
                        .map(|l| l.number()),
                );
            }
            out
        } else {
            vec![0; text.len()]
        };
        Self { levels, base_level }
    }

    /// Whether the paragraph base direction is right-to-left.
    pub fn is_rtl(&self) -> bool {
        self.base_level % 2 == 1
    }

    /// Splits the text into runs of equal level (logical order).
    pub fn runs(&self) -> Vec<BidiRun> {
        let mut runs: Vec<BidiRun> = Vec::new();
        for (i, &level) in self.levels.iter().enumerate() {
            match runs.last_mut() {
                Some(run) if run.level == level => run.range.end = i + 1,
                _ => runs.push(BidiRun {
                    range: i..i + 1,
                    level,
                }),
            }
        }
        runs
    }
}

/// Whether `c` leaves every level of a left-to-right paragraph at 0 (see
/// [`BidiLevels::new`]).
fn never_raised(c: char) -> bool {
    match c as u32 {
        0..=0x058F | 0x1E00..=0x1FFF => true,
        0x200F | 0x202A..=0x202E | 0x2066..=0x2069 => false,
        0x2000..=0x2BFF => true,
        _ => false,
    }
}

/// Computes the visual order of runs from their levels (rule L2).
///
/// Returns indices into `levels` in left-to-right display order.
pub fn visual_order(levels: &[u8]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..levels.len()).collect();
    let Some(&max) = levels.iter().max() else {
        return order;
    };
    let min_odd = levels
        .iter()
        .copied()
        .filter(|l| l % 2 == 1)
        .min()
        .unwrap_or(max + 1);
    let mut level = max;
    while level >= min_odd && level > 0 {
        let mut i = 0;
        while i < order.len() {
            if levels[order[i]] >= level {
                let start = i;
                while i < order.len() && levels[order[i]] >= level {
                    i += 1;
                }
                order[start..i].reverse();
            } else {
                i += 1;
            }
        }
        level -= 1;
    }
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The levels `unicode-bidi` resolves (the path the fast one skips).
    fn resolved(text: &str, base: BaseDirection) -> Vec<u8> {
        let default = match base {
            BaseDirection::Auto => None,
            BaseDirection::Ltr => Some(Level::ltr()),
            BaseDirection::Rtl => Some(Level::rtl()),
        };
        let info = BidiInfo::new(text, default);
        let mut out = Vec::new();
        for para in &info.paragraphs {
            out.extend(
                info.reordered_levels(para, para.range.clone())[para.range.clone()]
                    .iter()
                    .map(|l| l.number()),
            );
        }
        out
    }

    #[test]
    fn left_to_right_text_needs_no_resolution() {
        for text in [
            "“Curly” quotes — dashes… ½ € 12 ²³ ¹",
            "Ελληνικά, кириллица, Հայերեն, e\u{301}",
            "numbers 1,234.5 +6 −7 %8 #9 2026‒12",
            "lines\u{2028}and\u{2029}paragraphs\n42",
            "ẞ ỹ ἀ → ⇒ ∑ ∞ ★ ⏎ ⌘",
            "zero\u{200B}width\u{200D}joiners\u{2060}and\u{200E}marks",
            "²³ 4 ٤",
        ] {
            for base in [BaseDirection::Auto, BaseDirection::Ltr] {
                let fast = text.chars().all(never_raised);
                if fast {
                    assert_eq!(
                        BidiLevels::new(text, base).levels,
                        resolved(text, base),
                        "{text:?}"
                    );
                    assert_eq!(BidiLevels::new(text, base).base_level, 0);
                }
            }
        }
        assert!(!"Arabic ٤".chars().all(never_raised));
        assert!(!"mark \u{200F}".chars().all(never_raised));
        assert!(!"isolate \u{2067}x\u{2069}".chars().all(never_raised));
    }
}
