//! A simple greedy line breaker for UI text.
//!
//! CSS inline layout (in the layout crate) will build on the same primitives
//! (shaping, [`crate::segment::line_breaks`], bidi) rather than on this helper.

use std::ops::Range;

use crate::context::FontContext;
use crate::font::TextStyle;
use crate::segment::{self, LineBreak};
use crate::shape::ShapedText;

/// One line produced by [`FontContext::break_lines`].
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    /// Byte range of the line in the paragraph, including trailing spaces and newline.
    pub range: Range<usize>,
    /// The visible content of the line (trailing whitespace and newline removed), shaped.
    pub shaped: ShapedText,
    /// Whether the line ends with a mandatory break.
    pub hard_break: bool,
}

impl Line {
    /// Advance width of the visible content.
    pub fn width(&self) -> f32 {
        self.shaped.width
    }
}

impl FontContext {
    /// Breaks `text` into lines no wider than `max_width` (when possible).
    ///
    /// Words wider than `max_width` are broken at grapheme boundaries.
    pub fn break_lines(&mut self, text: &str, style: &TextStyle, max_width: f32) -> Vec<Line> {
        if text.is_empty() {
            return vec![Line {
                range: 0..0,
                shaped: self.shape("", style),
                hard_break: false,
            }];
        }
        // Measure each cluster once, on the whole paragraph, in logical order.
        let full = self.shape(text, style);
        let mut advance_at = vec![0.0_f32; text.len() + 1];
        for c in &full.clusters {
            advance_at[c.start] += c.x1 - c.x0;
        }
        let width_of = |range: Range<usize>| -> f32 {
            let trimmed_end = range.start + text[range.clone()].trim_end().len();
            advance_at[range.start..trimmed_end].iter().sum()
        };

        let breaks = segment::line_breaks(text);
        let mut lines: Vec<(Range<usize>, bool)> = Vec::new();
        let mut line_start = 0;
        let mut last_fit: Option<LineBreak> = None;
        let mut i = 0;
        while i < breaks.len() {
            let brk = breaks[i];
            if width_of(line_start..brk.offset) <= max_width {
                if brk.mandatory {
                    lines.push((line_start..brk.offset, brk.offset != text.len()));
                    line_start = brk.offset;
                    last_fit = None;
                } else {
                    last_fit = Some(brk);
                }
                i += 1;
                continue;
            }
            if let Some(fit) = last_fit.take() {
                // Break at the last opportunity that fit, then retry this one.
                lines.push((line_start..fit.offset, false));
                line_start = fit.offset;
                continue;
            }
            // A single segment is too wide: break it at grapheme boundaries.
            let mut end = line_start;
            for g in segment::grapheme_boundaries(&text[line_start..brk.offset]) {
                let candidate = line_start + g;
                if candidate > line_start && width_of(line_start..candidate) > max_width {
                    break;
                }
                end = candidate;
            }
            if end == line_start {
                end = line_start + segment::next_grapheme_boundary(&text[line_start..], 0);
            }
            if end >= brk.offset {
                lines.push((
                    line_start..brk.offset,
                    brk.mandatory && brk.offset != text.len(),
                ));
                line_start = brk.offset;
                i += 1;
            } else {
                lines.push((line_start..end, false));
                line_start = end;
            }
        }
        if line_start < text.len() || lines.is_empty() {
            lines.push((line_start..text.len(), false));
        }
        if lines.last().is_some_and(|(_, hard)| *hard) {
            // Text ending in a newline has a final empty line.
            lines.push((text.len()..text.len(), false));
        }

        lines
            .into_iter()
            .map(|(range, hard_break)| {
                let content =
                    text[range.clone()].trim_end_matches(['\n', '\r', '\u{2028}', '\u{2029}']);
                let content = content.trim_end();
                Line {
                    shaped: self.shape(content, style),
                    range,
                    hard_break,
                }
            })
            .collect()
    }
}
