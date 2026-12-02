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
        if base != BaseDirection::Rtl && text.is_ascii() {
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
