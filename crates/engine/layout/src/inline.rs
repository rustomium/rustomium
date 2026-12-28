//! Inline formatting context: white-space processing, shaping, line
//! breaking, line box construction, vertical alignment, text alignment and
//! bidi reordering.
//!
//! - CSS 2 §9.4.2 (inline formatting contexts): <https://www.w3.org/TR/CSS2/visuren.html#inline-formatting>
//! - CSS 2 §10.8 (line height, `vertical-align`): <https://www.w3.org/TR/CSS2/visudet.html#line-height>
//! - CSS Text 3 §4 (white space processing): <https://drafts.csswg.org/css-text-3/#white-space-processing>
//! - CSS Text 3 §5 (line breaking), §7 (`text-align`), §8 (spacing): <https://drafts.csswg.org/css-text-3/>
//! - UAX #14 line breaking and UAX #9 bidi via `rustomium-text`.
//!
//! # Approach
//!
//! The inline content of a block container is flattened into one paragraph
//! string (after white-space collapsing and `text-transform`) plus a list of
//! items (text runs, inline box start/end, atomic inlines as U+FFFC, forced
//! breaks as `\n`, floats and abspos placeholders). Each text item is shaped
//! once (split by bidi level), giving per-byte advances; line breaking then
//! walks the UAX #14 opportunities greedily with prefix sums, so breaking is
//! linear in the paragraph length. Lines slice the shaped glyphs (no
//! reshaping), so measured and painted widths agree.
//!
//! Bidi is basic: levels are resolved for the whole paragraph, text is
//! shaped per level run, and each line reorders its items per nesting level
//! (rule L2 on item levels).

use std::borrow::Cow;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use rustomium_style::computed::{
    ComputedValues, Direction, TextAlign, TextTransform, TextWrapMode, VerticalAlign,
    WhiteSpaceCollapse,
};
use rustomium_text::bidi::{BaseDirection, BidiLevels, visual_order};
use rustomium_text::{Font, ShapedText, segment};

use crate::block::{self, Bfc, Cb, Flow, PendingAbs, offset_pending, relative_offset};
use crate::box_tree::{BoxId, BoxKind};
use crate::context::{IntrinsicSizes, LayoutContext};
use crate::fragment::{
    BoxFragment, BoxFragmentKind, Fragment, LineFragment, PositionedGlyph, TextFragment,
    TextOffsets, TextRun,
};
use crate::geom::{Edges, Point, Rect};
use crate::intrinsic::{intrinsic_sizes, margin_horizontal};
use crate::sizing;

/// Per-byte flags of the paragraph text.
type Flags = u16;

/// A collapsible space (removed at line start/end).
const COLLAPSIBLE: Flags = 1;
/// A preserved space that hangs at the end of a line (`pre-wrap`).
const HANG: Flags = 2;
/// No soft wrap opportunity after this byte.
const NOWRAP: Flags = 4;
/// A forced line break character.
const NEWLINE: Flags = 8;
/// `overflow-wrap`-style emergency breaks are allowed in this text.
const BREAK_ANYWHERE: Flags = 16;
/// The emergency breaks are soft wrap opportunities for min-content
/// (`overflow-wrap: anywhere`, `word-break: break-word`).
const ANYWHERE_MIN: Flags = 32;
/// The line breaking rules of the text (`word-break`, `line-break`):
/// four bits from [`RULES_SHIFT`], see [`rules_of`].
const RULES_MASK: Flags = 0b1111 << RULES_SHIFT;
const RULES_SHIFT: u32 = 6;
/// Soft hyphens are not break opportunities (`hyphens: none`).
const NO_SHY: Flags = 1024;

/// U+00AD SOFT HYPHEN, as UTF-8.
const SHY: &[u8] = "\u{ad}".as_bytes();

const EPS: f32 = 0.01;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Glyph {
    run: u16,
    id: u32,
    /// Absolute byte offset of the glyph's cluster in the paragraph.
    cluster: u32,
    adv: f32,
    dx: f32,
    dy: f32,
}

/// A shaped run of one text item with one bidi level.
#[derive(Debug)]
pub(crate) struct Piece {
    range: Range<usize>,
    level: u8,
    fonts: Vec<(Font, f32)>,
    /// Glyphs in visual order.
    glyphs: Vec<Glyph>,
    /// How the glyphs' clusters are ordered (see [`Piece::glyph_span`]).
    order: ClusterOrder,
    /// The hyphen shown in place of a soft hyphen the line breaks at
    /// (cluster unused), when the piece has soft hyphens.
    hyphen: Option<Glyph>,
}

/// The order of a piece's glyph clusters, from shaping: non-decreasing for
/// left-to-right text, non-increasing for right-to-left text. `Mixed` is
/// not expected from the shaper but handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClusterOrder {
    Increasing,
    Decreasing,
    Mixed,
}

impl ClusterOrder {
    fn of(glyphs: &[Glyph]) -> ClusterOrder {
        if glyphs.windows(2).all(|w| w[0].cluster <= w[1].cluster) {
            ClusterOrder::Increasing
        } else if glyphs.windows(2).all(|w| w[0].cluster >= w[1].cluster) {
            ClusterOrder::Decreasing
        } else {
            ClusterOrder::Mixed
        }
    }
}

impl Piece {
    /// The indices of the glyphs whose cluster is in `range` form this
    /// span of `glyphs` (or a part of it: `Mixed` order gives all glyphs,
    /// to be filtered). A line uses its own glyphs without walking the
    /// paragraph's (linear per line, not per paragraph).
    fn glyph_span(&self, range: &Range<usize>) -> Range<usize> {
        let (start, end) = (range.start as u32, range.end as u32);
        match self.order {
            ClusterOrder::Increasing => {
                let lo = self.glyphs.partition_point(|g| g.cluster < start);
                let hi = lo + self.glyphs[lo..].partition_point(|g| g.cluster < end);
                lo..hi
            }
            ClusterOrder::Decreasing => {
                let lo = self.glyphs.partition_point(|g| g.cluster >= end);
                let hi = lo + self.glyphs[lo..].partition_point(|g| g.cluster >= start);
                lo..hi
            }
            ClusterOrder::Mixed => 0..self.glyphs.len(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct TextItem {
    box_id: BoxId,
    style: Arc<ComputedValues>,
    pieces: Vec<Piece>,
}

#[derive(Debug)]
pub(crate) enum ItemKind {
    Text(TextItem),
    Start(BoxId),
    End(BoxId),
    Atomic(BoxId),
    Float(BoxId),
    Abspos(BoxId),
    Newline,
    Marker(BoxId),
}

#[derive(Debug)]
pub(crate) struct Item {
    kind: ItemKind,
    range: Range<usize>,
}

/// Width-independent inline content of one block container.
#[derive(Debug)]
pub(crate) struct Prepared {
    text: String,
    /// Source data offsets per byte of `text` (see `Collector::src`).
    src: Vec<u32>,
    items: Vec<Item>,
    /// Text advance per byte (non-zero at cluster starts), `len + 1` entries.
    base_adv: Vec<f32>,
    /// Prefix sums of `base_adv`.
    pre_text: Vec<f64>,
    flags: Vec<Flags>,
    /// Every flag set in `flags` or `boundaries`.
    any_flags: Flags,
    /// Allowed break opportunities `(offset, mandatory)`, ending with `text.len()`.
    breaks: Vec<(usize, bool)>,
    /// Bidi level per byte when the paragraph needs bidi.
    levels: Option<Vec<u8>>,
    base_level: u8,
    has_content: bool,
    /// The offsets of inline box boundaries inside the text (sorted), with
    /// the line breaking flags of the boxes' nearest common ancestor,
    /// which control wrapping there (CSS Text 3 §5.1).
    boundaries: Vec<(usize, Flags)>,
    /// The content ranges of inline boxes with `wrap-inside: avoid`.
    avoid: Vec<Range<usize>>,
    /// The opportunities `keep-all` suppresses (sorted), taken when a line
    /// has no other one (CSS Text 3 §5.2).
    relaxed: Vec<usize>,
    /// The break opportunities after a soft hyphen, sorted, with the
    /// width the hyphen shown there adds to the line.
    hyphens: Vec<(usize, f32)>,
}

impl Prepared {
    /// Whether the content makes line boxes (not only collapsible white
    /// space and empty inline boxes).
    pub(crate) fn has_content(&self) -> bool {
        self.has_content
    }

    /// The width a hyphen adds to a line broken at opportunity `b`
    /// (after a soft hyphen), if any.
    fn hyphen_at(&self, b: usize) -> Option<f32> {
        self.hyphens
            .binary_search_by_key(&b, |h| h.0)
            .ok()
            .map(|i| self.hyphens[i].1)
    }

    /// Whether an emergency break (`kind`: [`BREAK_ANYWHERE`] for lines,
    /// [`ANYWHERE_MIN`] for min-content) may cut the text at grapheme
    /// boundary `at`: by the flags of the text before it, or at an inline
    /// box boundary by those of the boxes' common ancestor.
    fn can_cut(&self, at: usize, kind: Flags) -> bool {
        // (Not after a space ending a `nowrap` box, as in browsers.)
        let f = match self.boundaries.binary_search_by_key(&at, |x| x.0) {
            Ok(i) if self.text.as_bytes()[at - 1] != b' ' => self.boundaries[i].1,
            _ => self.flags[at - 1],
        };
        f & (kind | NOWRAP) == kind
    }

    /// Whether [`Self::can_cut`] may hold somewhere in `[s, e)`.
    fn may_cut(&self, s: usize, e: usize, kind: Flags) -> bool {
        self.any_flags & kind != 0
            && (self.flags[s..e].iter().any(|f| f & kind != 0)
                || self
                    .boundaries
                    .iter()
                    .any(|&(o, f)| s < o && o < e && f & kind != 0))
    }

    /// Whether opportunity `b` is inside an inline box with
    /// `wrap-inside: avoid`.
    fn inside_avoid(&self, b: usize) -> bool {
        self.avoid.iter().any(|r| r.start < b && b < r.end)
    }

    /// Whether content follows byte `e` of the paragraph: other than
    /// collapsible white space and a forced break ending it.
    fn content_after(&self, e: usize) -> bool {
        let n = self.text.len();
        (e..n).any(|i| {
            let f = self.flags.get(i).copied().unwrap_or(0);
            f & COLLAPSIBLE == 0 && !(f & NEWLINE != 0 && i + 1 == n)
        })
    }
}

/// The prefix sums of `adv`, one more than it has entries.
fn prefix_sums(adv: &[f32]) -> Vec<f64> {
    let mut v = Vec::with_capacity(adv.len() + 1);
    let mut acc = 0.0f64;
    v.push(0.0);
    v.extend(adv.iter().map(|a| {
        acc += f64::from(*a);
        acc
    }));
    v
}

/// The advances per byte of a paragraph with what its inline boxes add to
/// those of the text; copied only when something is added (most
/// paragraphs are text, perhaps with inline boxes without edges).
struct Advances<'p> {
    prep: &'p Prepared,
    own: Option<Vec<f32>>,
}

impl<'p> Advances<'p> {
    fn of(prep: &'p Prepared) -> Self {
        Advances { prep, own: None }
    }

    fn add(&mut self, at: usize, e: f32) {
        if e != 0.0 {
            self.own.get_or_insert_with(|| self.prep.base_adv.clone())[at] += e;
        }
    }

    fn prefix_sums(self) -> Cow<'p, [f64]> {
        match self.own {
            Some(adv) => Cow::Owned(prefix_sums(&adv)),
            None => Cow::Borrowed(&self.prep.pre_text),
        }
    }
}

fn is_rtl_char(c: char) -> bool {
    matches!(c as u32,
        0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF | 0x10800..=0x10FFF | 0x1E800..=0x1EFFF
        | 0x200F | 0x202B | 0x202E | 0x2067)
}

fn transform_text(s: &str, t: TextTransform, prev: Option<char>) -> String {
    match t {
        TextTransform::None => s.to_owned(),
        TextTransform::Uppercase => s.to_uppercase(),
        TextTransform::Lowercase => s.to_lowercase(),
        TextTransform::Capitalize => {
            let mut out = String::with_capacity(s.len());
            let mut prev_word =
                prev.is_some_and(|p| p.is_alphanumeric() || p == '\'' || p == '\u{2019}');
            for c in s.chars() {
                if c.is_alphabetic() && !prev_word {
                    out.extend(c.to_uppercase());
                } else {
                    out.push(c);
                }
                prev_word = c.is_alphanumeric() || c == '\'' || c == '\u{2019}';
            }
            out
        }
    }
}

struct Collector {
    text: String,
    flags: Vec<Flags>,
    /// Per byte of `text`: the byte offset in the source text box's data
    /// (for mapping fragments back to DOM offsets).
    src: Vec<u32>,
    /// The source offset recorded by the next `append`.
    cur_src: u32,
    items: Vec<Item>,
    prev_collapsible: bool,
    column: usize,
}

impl Collector {
    fn append(&mut self, c: char, flags: Flags) {
        let start = self.text.len();
        self.text.push(c);
        for _ in start..self.text.len() {
            self.flags.push(flags);
            self.src.push(self.cur_src);
        }
    }

    /// Appends `raw` with `white-space-collapse: collapse` and no text
    /// transform (as `push_text` would char by char): each run of white
    /// space becomes one collapsible space (none after one), every other
    /// run is copied whole, with the source offset of each byte's char.
    fn push_collapsed(&mut self, raw: &str, flags: Flags) {
        // The white space of `collapse` is ASCII, so scanning bytes never
        // splits a char.
        let ws = |b: u8| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0c);
        let bytes = raw.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if ws(bytes[i]) {
                if !self.prev_collapsible {
                    self.cur_src = i as u32;
                    self.append(' ', flags | COLLAPSIBLE);
                    self.prev_collapsible = true;
                }
                i += 1;
                continue;
            }
            let start = i;
            while i < bytes.len() && !ws(bytes[i]) {
                i += 1;
            }
            let run = &raw[start..i];
            self.text.push_str(run);
            self.flags.resize(self.flags.len() + run.len(), flags);
            if run.is_ascii() {
                self.src.extend(start as u32..i as u32);
            } else {
                for (o, c) in run.char_indices() {
                    let at = (start + o) as u32;
                    self.src.extend(std::iter::repeat_n(at, c.len_utf8()));
                }
            }
            self.cur_src = run
                .char_indices()
                .next_back()
                .map_or(start as u32, |(o, _)| (start + o) as u32);
            self.prev_collapsible = false;
        }
    }

    fn zero(&mut self, kind: ItemKind) {
        let o = self.text.len();
        self.items.push(Item { kind, range: o..o });
    }

    fn newline(&mut self) {
        let o = self.text.len();
        self.append('\n', NEWLINE);
        self.items.push(Item {
            kind: ItemKind::Newline,
            range: o..o + 1,
        });
        self.column = 0;
    }

    fn push_text(&mut self, box_id: BoxId, style: &Arc<ComputedValues>, raw: &str) {
        let prev = self.text.chars().next_back();
        let transformed: Cow<'_, str> = match style.text_transform {
            TextTransform::None => Cow::Borrowed(raw),
            t => Cow::Owned(transform_text(raw, t, prev)),
        };
        // Source offsets per transformed char (1:1 unless the transform
        // changed the number of chars); `None`: the char's own offset (no
        // transform).
        let raw_offsets: Option<Vec<u32>> = match &transformed {
            Cow::Borrowed(_) => None,
            Cow::Owned(t) => Some(
                if t.len() == raw.len() || t.chars().count() == raw.chars().count() {
                    raw.char_indices().map(|(i, _)| i as u32).collect()
                } else {
                    Vec::new()
                },
            ),
        };
        self.text.reserve(transformed.len());
        self.flags.reserve(transformed.len());
        self.src.reserve(transformed.len());
        let mode = style.white_space_collapse;
        let wrap = style.text_wrap_mode == TextWrapMode::Wrap;
        let base = (if wrap { 0 } else { NOWRAP }) | break_flags(style);
        let mut seg_start = self.text.len();
        let close = |c: &mut Collector, seg_start: usize| {
            if c.text.len() > seg_start {
                c.items.push(Item {
                    kind: ItemKind::Text(TextItem {
                        box_id,
                        style: style.clone(),
                        pieces: Vec::new(),
                    }),
                    range: seg_start..c.text.len(),
                });
            }
        };
        if mode == WhiteSpaceCollapse::Collapse && raw_offsets.is_none() {
            // The common case (collapsible white space, no transform):
            // words are appended whole instead of char by char.
            self.push_collapsed(&transformed, base);
            close(self, seg_start);
            return;
        }
        for (ci, (byte, c)) in transformed.char_indices().enumerate() {
            self.cur_src = match &raw_offsets {
                None => byte as u32,
                Some(o) => o.get(ci).copied().unwrap_or(0),
            };
            match mode {
                WhiteSpaceCollapse::Collapse | WhiteSpaceCollapse::PreserveBreaks => {
                    if c == '\n' && mode == WhiteSpaceCollapse::PreserveBreaks {
                        close(self, seg_start);
                        self.newline();
                        seg_start = self.text.len();
                        self.prev_collapsible = true;
                        continue;
                    }
                    if matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{c}') {
                        if !self.prev_collapsible {
                            self.append(' ', base | COLLAPSIBLE);
                            self.prev_collapsible = true;
                        }
                    } else {
                        self.append(c, base);
                        self.prev_collapsible = false;
                    }
                }
                WhiteSpaceCollapse::Preserve
                | WhiteSpaceCollapse::BreakSpaces
                | WhiteSpaceCollapse::PreserveSpaces => {
                    let breaks = mode != WhiteSpaceCollapse::PreserveSpaces;
                    let hang = if wrap && mode != WhiteSpaceCollapse::BreakSpaces {
                        HANG
                    } else {
                        0
                    };
                    match c {
                        '\n' if breaks => {
                            close(self, seg_start);
                            self.newline();
                            seg_start = self.text.len();
                        }
                        '\r' => {}
                        '\t' => {
                            let n = 8 - self.column % 8;
                            for _ in 0..n {
                                self.append(' ', base | hang);
                            }
                            self.column += n;
                        }
                        ' ' | '\n' => {
                            self.append(' ', base | hang);
                            self.column += 1;
                        }
                        c => {
                            self.append(c, base);
                            self.column += 1;
                        }
                    }
                    self.prev_collapsible = false;
                }
            }
        }
        close(self, seg_start);
    }
}

/// The line breaking flags of `style`: emergency breaks
/// (`overflow-wrap: anywhere | break-word`, `word-break: break-word`), the
/// `word-break` and `line-break` rules and `hyphens: none`.
fn break_flags(style: &ComputedValues) -> Flags {
    use rustomium_style::computed::OverflowWrap;
    use rustomium_style::ui::{Hyphens, LineBreak, WordBreak};
    let mut f = match style.overflow_wrap {
        OverflowWrap::Normal => 0,
        OverflowWrap::BreakWord => BREAK_ANYWHERE,
        OverflowWrap::Anywhere => BREAK_ANYWHERE | ANYWHERE_MIN,
    };
    let word: Flags = match style.word_break {
        WordBreak::BreakAll => 1,
        WordBreak::KeepAll => 2,
        WordBreak::BreakWord => {
            f |= BREAK_ANYWHERE | ANYWHERE_MIN;
            0
        }
        WordBreak::AutoPhrase => 3,
        WordBreak::Normal | WordBreak::Manual => 0,
    };
    let strictness: Flags = match style.line_break {
        LineBreak::Auto | LineBreak::Strict => 0,
        LineBreak::Normal => 1,
        LineBreak::Loose => 2,
        LineBreak::Anywhere => 3,
    };
    if style.hyphens == Hyphens::None {
        f |= NO_SHY;
    }
    f | (word | strictness << 2) << RULES_SHIFT
}

/// The line breaking rules encoded in `flags` (see [`break_flags`]).
fn rules_of(flags: Flags) -> segment::BreakRules {
    let bits = (flags & RULES_MASK) >> RULES_SHIFT;
    segment::BreakRules {
        word: match bits & 3 {
            1 => segment::WordRule::BreakAll,
            2 => segment::WordRule::KeepAll,
            3 => segment::WordRule::AutoPhrase,
            _ => segment::WordRule::Normal,
        },
        strictness: match bits >> 2 {
            1 => segment::Strictness::Normal,
            2 => segment::Strictness::Loose,
            3 => segment::Strictness::Anywhere,
            _ => segment::Strictness::Strict,
        },
    }
}

/// The sets of line breaking rules in `flags`, in order of appearance.
fn rule_sets(flags: &[Flags]) -> Vec<Flags> {
    let Some(first) = flags.first().map(|f| f & RULES_MASK) else {
        return Vec::new();
    };
    let mut sets = vec![first];
    if flags.iter().any(|f| f & RULES_MASK != first) {
        for f in flags {
            let r = f & RULES_MASK;
            if !sets.contains(&r) {
                sets.push(r);
            }
        }
    }
    sets
}

/// The soft wrap opportunities of `text` that `word-break: keep-all`
/// (or `auto-phrase`) suppresses from `breaks`.
fn relaxed_opportunities(text: &str, flags: &[Flags], breaks: &[(usize, bool)]) -> Vec<usize> {
    let mut rule_sets = rule_sets(flags);
    rule_sets.retain(|r| (r >> RULES_SHIFT) & 3 >= 2);
    let mut out = Vec::new();
    for r in rule_sets {
        let mut rules = rules_of(r);
        rules.word = segment::WordRule::Normal;
        for b in segment::line_breaks_with(text, rules) {
            let o = b.offset;
            if o < text.len()
                && flags[o - 1] & (RULES_MASK | NOWRAP) == r
                && breaks.binary_search_by_key(&o, |x| x.0).is_err()
            {
                out.push(o);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// The inline box boundaries inside a paragraph of `n` bytes with the
/// line breaking flags of their nearest common ancestor (the innermost
/// box open on both sides; `container` when none).
fn box_boundaries(
    ctx: &LayoutContext<'_>,
    container: &ComputedValues,
    items: &[Item],
    n: usize,
) -> Vec<(usize, Flags)> {
    let flags_of = |style: &ComputedValues| {
        let wrap = style.text_wrap_mode == TextWrapMode::Wrap;
        (if wrap { 0 } else { NOWRAP }) | break_flags(style)
    };
    let mut out: Vec<(usize, Flags)> = Vec::new();
    let mut open: Vec<BoxId> = Vec::new();
    // The boundary being collected: its offset and the least depth of
    // open boxes reached there.
    let mut current: Option<(usize, usize)> = None;
    let flush = |current: Option<(usize, usize)>, open: &[BoxId], out: &mut Vec<_>| {
        if let Some((o, depth)) = current
            && o > 0
            && o < n
        {
            let f = match depth.checked_sub(1).and_then(|d| open.get(d)) {
                Some(&b) => flags_of(&ctx.tree.get(b).style),
                None => flags_of(container),
            };
            out.push((o, f));
        }
    };
    for item in items {
        let o = item.range.start;
        if current.is_some_and(|c| c.0 != o) || !item.range.is_empty() {
            flush(current.take(), &open, &mut out);
        }
        match item.kind {
            ItemKind::Start(b) => {
                let depth = current.map_or(open.len(), |c| c.1.min(open.len()));
                current = Some((o, depth));
                open.push(b);
            }
            ItemKind::End(_) => {
                open.pop();
                let depth = current.map_or(open.len(), |c| c.1.min(open.len()));
                current = Some((o, depth));
            }
            _ => {}
        }
    }
    flush(current.take(), &open, &mut out);
    out
}

/// Whether the text before byte `o` ends with a soft hyphen.
fn after_shy(text: &str, o: usize) -> bool {
    o >= SHY.len() && text.as_bytes()[o - SHY.len()..o] == *SHY
}

/// The soft wrap opportunities of `text`, each under the line breaking
/// rules of the byte before it (one segmentation per set of rules in
/// use), without those after `nowrap` text and those after a soft hyphen
/// with `hyphens: none`.
fn break_opportunities(text: &str, flags: &[Flags]) -> Vec<(usize, bool)> {
    let rule_sets = rule_sets(flags);
    let mut out: Vec<(usize, bool)> = if rule_sets.len() <= 1 {
        let rules = rules_of(rule_sets.first().copied().unwrap_or(0));
        segment::line_breaks_with(text, rules)
            .into_iter()
            .map(|b| (b.offset, b.mandatory))
            .collect()
    } else {
        let mut all: Vec<(usize, bool)> = Vec::new();
        for &r in &rule_sets {
            for b in segment::line_breaks_with(text, rules_of(r)) {
                if b.offset == text.len() || flags[b.offset - 1] & RULES_MASK == r {
                    all.push((b.offset, b.mandatory));
                }
            }
        }
        all.sort_unstable();
        all.dedup_by(|later, kept| {
            if later.0 == kept.0 {
                kept.1 |= later.1;
                true
            } else {
                false
            }
        });
        all
    };
    out.retain(|&(o, mandatory)| {
        mandatory
            || o == 0
            || (flags[o - 1] & NOWRAP == 0 && !(flags[o - 1] & NO_SHY != 0 && after_shy(text, o)))
    });
    out
}

fn collect(ctx: &LayoutContext<'_>, id: BoxId, c: &mut Collector, depth: usize) {
    let tree = ctx.tree;
    for &child in &tree.get(id).children {
        let b = tree.get(child);
        match &b.kind {
            BoxKind::Text(t) => c.push_text(child, &b.style, t),
            BoxKind::LineBreak => {
                c.newline();
                c.prev_collapsible = true;
            }
            BoxKind::Inline => {
                if b.pseudo == Some(crate::box_tree::PseudoElement::Marker)
                    && b.style.list_style_position
                        == rustomium_style::computed::ListStylePosition::Outside
                {
                    c.zero(ItemKind::Marker(child));
                } else {
                    c.zero(ItemKind::Start(child));
                    if depth < crate::box_tree::MAX_DEPTH * 2 {
                        collect(ctx, child, c, depth + 1);
                    }
                    c.zero(ItemKind::End(child));
                }
            }
            _ => {
                if b.is_absolutely_positioned() {
                    c.zero(ItemKind::Abspos(child));
                } else if b.is_float() {
                    c.zero(ItemKind::Float(child));
                } else {
                    let o = c.text.len();
                    c.append('\u{FFFC}', 0);
                    c.items.push(Item {
                        kind: ItemKind::Atomic(child),
                        range: o..c.text.len(),
                    });
                    c.prev_collapsible = false;
                }
            }
        }
    }
}

/// Builds (or fetches) the prepared inline content of block container `id`.
pub(crate) fn prepared(ctx: &mut LayoutContext<'_>, id: BoxId) -> Rc<Prepared> {
    if let Some(p) = ctx.prepared_cache.get(&id) {
        return p.clone();
    }
    let p = Rc::new(prepare(ctx, id));
    ctx.prepared_cache.insert(id, p.clone());
    p
}

fn prepare(ctx: &mut LayoutContext<'_>, id: BoxId) -> Prepared {
    let container = ctx.tree.get(id).style.clone();
    let mut c = Collector {
        text: String::new(),
        flags: Vec::new(),
        items: Vec::new(),
        src: Vec::new(),
        cur_src: 0,
        prev_collapsible: true,
        column: 0,
    };
    collect(ctx, id, &mut c, 0);
    let Collector {
        text,
        flags,
        mut items,
        src,
        ..
    } = c;
    if let Some(p) = &mut ctx.incremental {
        p.stats.prepared += 1;
        p.stats.prepared_bytes += text.len();
    }

    let base_rtl = container.direction == Direction::Rtl;
    let needs_bidi = base_rtl || text.chars().any(is_rtl_char);
    let (levels, base_level) = if needs_bidi {
        let bl = BidiLevels::new(
            &text,
            if base_rtl {
                BaseDirection::Rtl
            } else {
                BaseDirection::Ltr
            },
        );
        let base = bl.base_level;
        (Some(bl.levels), base)
    } else {
        (None, 0)
    };

    let mut base_adv = vec![0.0f32; text.len() + 1];
    for item in &mut items {
        let ItemKind::Text(t) = &mut item.kind else {
            continue;
        };
        let info = ctx.font_info(&t.style);
        let mut start = item.range.start;
        while start < item.range.end {
            let level = levels.as_ref().map_or(0, |l| l[start]);
            // Without bidi levels the run is the whole item.
            let mut end = if levels.is_none() {
                item.range.end
            } else {
                start
            };
            if let Some(levels) = &levels {
                for (i, ch) in text[start..item.range.end].char_indices() {
                    let o = start + i;
                    if levels[o] != level {
                        break;
                    }
                    end = o + ch.len_utf8();
                }
            }
            if end == start {
                end = start + text[start..].chars().next().map_or(1, char::len_utf8);
            }
            let dir = if level % 2 == 1 {
                BaseDirection::Rtl
            } else {
                BaseDirection::Ltr
            };
            let mut piece = match piece_by_words(ctx, &text, start..end, &info.style, dir, level) {
                Some(piece) => piece,
                None => {
                    let shaped = ctx.fonts.shape_at_once(&text[start..end], &info.style, dir);
                    piece_from_shaped(&shaped, start, end, level)
                }
            };
            if text[start..end].contains('\u{ad}') {
                piece.hyphen = shape_hyphen(ctx, &info.style, dir, &mut piece.fonts);
            }
            apply_spacing(&mut piece, &text, &t.style);
            for g in &piece.glyphs {
                base_adv[g.cluster as usize] += g.adv;
            }
            t.pieces.push(piece);
            start = end;
        }
    }
    let pre_text = prefix_sums(&base_adv);

    let mut breaks = break_opportunities(&text, &flags);
    if breaks.last().is_none_or(|b| b.0 != text.len()) {
        breaks.push((text.len(), true));
    }
    let relaxed = relaxed_opportunities(&text, &flags, &breaks);
    let boundaries = box_boundaries(ctx, &container, &items, text.len());
    let mut avoid = Vec::new();
    let mut open: Vec<(BoxId, usize)> = Vec::new();
    for item in &items {
        match item.kind {
            ItemKind::Start(b)
                if ctx.tree.get(b).style.wrap_inside == rustomium_style::ui::WrapInside::Avoid =>
            {
                open.push((b, item.range.start));
            }
            ItemKind::End(b) if open.last().is_some_and(|o| o.0 == b) => {
                if let Some((_, start)) = open.pop() {
                    avoid.push(start..item.range.start);
                }
            }
            _ => {}
        }
    }
    let mut hyphens = Vec::new();
    if text.contains('\u{ad}') {
        for item in &items {
            let ItemKind::Text(t) = &item.kind else {
                continue;
            };
            for piece in &t.pieces {
                let Some(h) = piece.hyphen else { continue };
                for (i, _) in text[piece.range.clone()].match_indices('\u{ad}') {
                    let at = piece.range.start + i;
                    let b = at + SHY.len();
                    if breaks.binary_search_by_key(&b, |x| x.0).is_ok() {
                        hyphens.push((b, h.adv - base_adv[at]));
                    }
                }
            }
        }
        hyphens.sort_unstable_by_key(|h| h.0);
    }

    let tree = ctx.tree;
    let has_content = flags.iter().any(|f| f & COLLAPSIBLE == 0)
        || items.iter().any(|i| match i.kind {
            ItemKind::Atomic(_) | ItemKind::Marker(_) | ItemKind::Newline => true,
            ItemKind::Start(b) => has_horizontal_mbp(&tree.get(b).style),
            _ => false,
        });

    Prepared {
        text,
        src,
        items,
        base_adv,
        pre_text,
        any_flags: flags
            .iter()
            .chain(boundaries.iter().map(|b| &b.1))
            .fold(0, |a, f| a | f),
        flags,
        breaks,
        levels,
        base_level,
        has_content,
        boundaries,
        avoid,
        relaxed,
        hyphens,
    }
}

/// Shapes the hyphen shown where a line breaks at a soft hyphen (U+2010,
/// else U+002D when the font has no U+2010), adding its font to `fonts`.
fn shape_hyphen(
    ctx: &mut LayoutContext<'_>,
    style: &rustomium_text::TextStyle,
    dir: BaseDirection,
    fonts: &mut Vec<(Font, f32)>,
) -> Option<Glyph> {
    let mut shaped = ctx.fonts.shape_with_direction("\u{2010}", style, dir);
    if shaped
        .runs
        .iter()
        .flat_map(|r| &r.glyphs)
        .any(|g| g.id == 0)
    {
        shaped = ctx.fonts.shape_with_direction("-", style, dir);
    }
    let run = shaped.runs.iter().find(|r| !r.glyphs.is_empty())?;
    let g = run.glyphs.first()?;
    let idx = match fonts
        .iter()
        .position(|(f, s)| *f == run.font && *s == run.size)
    {
        Some(i) => i,
        None => {
            fonts.push((run.font.clone(), run.size));
            fonts.len() - 1
        }
    };
    Some(Glyph {
        run: u16::try_from(idx).unwrap_or(u16::MAX),
        id: g.id,
        cluster: 0,
        adv: shaped.width,
        dx: g.x_offset,
        dy: g.y_offset,
    })
}

fn has_horizontal_mbp(style: &ComputedValues) -> bool {
    let m = |v| match v {
        rustomium_style::computed::LengthPercentageAuto::LengthPercentage(l) => {
            l.px != 0.0 || l.fraction != 0.0
        }
        _ => false,
    };
    let p = |l: rustomium_style::computed::LengthPercentage| l.px != 0.0 || l.fraction != 0.0;
    style.border.left.width > 0.0
        || style.border.right.width > 0.0
        || p(style.padding.left)
        || p(style.padding.right)
        || m(style.margin.left)
        || m(style.margin.right)
}

/// The piece of `text[range]` with the glyphs of the shaped-word cache
/// (see [`rustomium_text::FontContext::shape_words`]); `None` when the
/// text must be shaped at once.
fn piece_by_words(
    ctx: &mut LayoutContext<'_>,
    text: &str,
    range: Range<usize>,
    style: &rustomium_text::TextStyle,
    dir: BaseDirection,
    level: u8,
) -> Option<Piece> {
    let mut glyphs: Vec<Glyph> = Vec::new();
    let font = ctx
        .fonts
        .shape_words(&text[range.clone()], style, dir, &mut |word, at| {
            if glyphs.is_empty() {
                glyphs.reserve_exact(range.len());
            }
            let at = (range.start + at) as u32;
            glyphs.extend(word.iter().map(|g| Glyph {
                run: 0,
                id: g.id,
                cluster: at + g.cluster,
                adv: g.x_advance,
                dx: g.x_offset,
                dy: g.y_offset,
            }));
        })?;
    let order = ClusterOrder::of(&glyphs);
    Some(Piece {
        range,
        level,
        fonts: vec![(font, style.size)],
        glyphs,
        order,
        hyphen: None,
    })
}

fn piece_from_shaped(shaped: &ShapedText, start: usize, end: usize, level: u8) -> Piece {
    let mut fonts: Vec<(Font, f32)> = Vec::new();
    let mut glyphs = Vec::with_capacity(shaped.runs.iter().map(|r| r.glyphs.len()).sum());
    for run in &shaped.runs {
        let idx = match fonts
            .iter()
            .position(|(f, s)| *f == run.font && *s == run.size)
        {
            Some(i) => i,
            None => {
                fonts.push((run.font.clone(), run.size));
                fonts.len() - 1
            }
        };
        for g in &run.glyphs {
            let cluster = (start + g.cluster as usize).min(end.saturating_sub(1));
            glyphs.push(Glyph {
                run: u16::try_from(idx).unwrap_or(u16::MAX),
                id: g.id,
                cluster: u32::try_from(cluster).unwrap_or(u32::MAX),
                adv: g.x_advance,
                dx: g.x_offset,
                dy: g.y_offset,
            });
        }
    }
    let order = ClusterOrder::of(&glyphs);
    Piece {
        range: start..end,
        level,
        fonts,
        glyphs,
        order,
        hyphen: None,
    }
}

/// `letter-spacing` after every cluster, `word-spacing` after word separators
/// (CSS Text 3 §8).
fn apply_spacing(piece: &mut Piece, text: &str, style: &ComputedValues) {
    let ls = if style.letter_spacing.is_finite() {
        style.letter_spacing
    } else {
        0.0
    };
    let ws = if style.word_spacing.is_finite() {
        style.word_spacing
    } else {
        0.0
    };
    if ls == 0.0 && ws == 0.0 {
        return;
    }
    let n = piece.glyphs.len();
    for i in 0..n {
        let cluster = piece.glyphs[i].cluster;
        let last_of_cluster = i + 1 == n || piece.glyphs[i + 1].cluster != cluster;
        if !last_of_cluster {
            continue;
        }
        let mut extra = ls;
        if matches!(
            text[cluster as usize..].chars().next(),
            Some(' ' | '\u{a0}')
        ) {
            extra += ws;
        }
        piece.glyphs[i].adv += extra;
    }
}

/// Horizontal margin+border+padding of an inline box: `(left, right)`.
fn inline_edges(style: &ComputedValues, cb_width: f32) -> (Edges, Edges, Edges) {
    let m = sizing::margins_auto_zero(style, cb_width);
    let b = sizing::border(style);
    let p = sizing::padding(style, cb_width);
    (m, b, p)
}

fn prev_char_start(text: &str, o: usize) -> usize {
    text[..o].char_indices().next_back().map_or(0, |(i, _)| i)
}

/// Content-box min/max-content sizes of an inline formatting context.
pub(crate) fn intrinsic_inline_sizes(ctx: &mut LayoutContext<'_>, id: BoxId) -> IntrinsicSizes {
    let prep = prepared(ctx, id);
    let n = prep.text.len();
    // (Like the text's own, unless something adds to them.)
    let mut adv_min = Advances::of(&prep);
    let mut adv_max = Advances::of(&prep);
    let mut starts: Vec<(BoxId, usize)> = Vec::new();
    let mut float_min: f32 = 0.0;
    let mut float_max: f32 = 0.0;
    for item in &prep.items {
        match item.kind {
            ItemKind::Atomic(b) => {
                let s = intrinsic_sizes(ctx, b);
                let mh = margin_horizontal(&ctx.tree.get(b).style);
                adv_min.add(item.range.start, s.min + mh);
                adv_max.add(item.range.start, s.max + mh);
            }
            ItemKind::Float(b) => {
                let s = intrinsic_sizes(ctx, b);
                let mh = margin_horizontal(&ctx.tree.get(b).style);
                float_min = float_min.max(s.min + mh);
                float_max += s.max + mh;
            }
            ItemKind::Start(b) => {
                starts.push((b, item.range.start));
                let bx = ctx.tree.get(b);
                if bx.first_part {
                    let (m, bo, p) = inline_edges(&bx.style, 0.0);
                    let e = m.left + bo.left + p.left;
                    adv_min.add(item.range.start, e);
                    adv_max.add(item.range.start, e);
                }
            }
            ItemKind::End(b) => {
                let start = starts.pop().map_or(item.range.start, |s| s.1);
                let bx = ctx.tree.get(b);
                if bx.last_part {
                    let (m, bo, p) = inline_edges(&bx.style, 0.0);
                    let e = m.right + bo.right + p.right;
                    let at = if item.range.start > start {
                        prev_char_start(&prep.text, item.range.start)
                    } else {
                        item.range.start
                    };
                    adv_min.add(at, e);
                    adv_max.add(at, e);
                }
            }
            _ => {}
        }
    }
    let pmin = adv_min.prefix_sums();
    let pmax = adv_max.prefix_sums();
    let measure = |pre: &[f64], s: usize, e: usize| -> f32 {
        let (a, b) = trimmed(&prep.flags, s, e);
        let b_idx = if e == n && b == n { n + 1 } else { b };
        (pre[b_idx.max(a)] - pre[a]) as f32
    };
    let style = ctx.tree.get(id).style.clone();
    let indent = sizing::lp(style.text_indent, 0.0);
    let mut min: f32 = 0.0;
    let mut max: f32 = 0.0;
    let mut prev = 0;
    let mut line_start = 0;
    let mut first = true;
    for &(b, mandatory) in &prep.breaks {
        let mut w = measure(&pmin, prev, b);
        if !mandatory {
            w += prep.hyphen_at(b).unwrap_or(0.0);
        }
        // `overflow-wrap: anywhere`: every grapheme boundary of the text
        // is a soft wrap opportunity for min-content.
        if prep.may_cut(prev, b, ANYWHERE_MIN) {
            let mut piece_start = prev;
            let mut widest: f32 = 0.0;
            for g in segment::grapheme_boundaries(&prep.text[prev..b]) {
                let at = prev + g;
                if at == prev || at == b {
                    continue;
                }
                if prep.can_cut(at, ANYWHERE_MIN) {
                    widest = widest.max(measure(&pmin, piece_start, at));
                    piece_start = at;
                }
            }
            if piece_start > prev {
                let hyphen = if mandatory {
                    0.0
                } else {
                    prep.hyphen_at(b).unwrap_or(0.0)
                };
                w = widest.max(measure(&pmin, piece_start, b) + hyphen);
            }
        }
        min = min.max(w + if first && prev == 0 { indent } else { 0.0 });
        prev = b;
        if mandatory {
            let w = measure(&pmax, line_start, b) + if first { indent } else { 0.0 };
            max = max.max(w);
            line_start = b;
            first = false;
        }
    }
    IntrinsicSizes {
        min: min.max(float_min).max(0.0),
        max: (max + float_max).max(min).max(0.0),
    }
}

/// The trimmed content range of `[s, e)`: leading collapsible spaces and
/// trailing collapsible/hanging spaces and forced breaks removed.
fn trimmed(flags: &[Flags], s: usize, e: usize) -> (usize, usize) {
    let mut a = s;
    while a < e && flags[a] & COLLAPSIBLE != 0 {
        a += 1;
    }
    let mut b = e;
    while b > a && flags[b - 1] & (COLLAPSIBLE | HANG | NEWLINE) != 0 {
        b -= 1;
    }
    (a, b)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deferred {
    Top,
    Bottom,
}

#[derive(Debug)]
enum NodeKind {
    Root,
    Inline {
        box_id: BoxId,
        has_left: bool,
        has_right: bool,
    },
    Text {
        item: usize,
        piece: usize,
        range: Range<usize>,
    },
    Atomic {
        item: usize,
    },
    Marker {
        box_id: BoxId,
    },
    Anchor {
        box_id: BoxId,
    },
    /// An ellipsis (or string) replacing hidden content at the end of the
    /// line: `text-overflow` or the block ellipsis of a line clamp.
    Ellipsis(Box<Mark>),
}

/// Shaped text marking hidden content (see [`NodeKind::Ellipsis`]), in
/// the block container's style.
#[derive(Debug, Clone)]
struct Mark {
    text: String,
    runs: Vec<TextRun>,
    width: f32,
}

/// Shapes `text` in `style` (the block container's): an ellipsis no font
/// has a glyph for is three full stops, as in browsers.
fn shape_mark(ctx: &mut LayoutContext<'_>, style: &ComputedValues, text: &str) -> Mark {
    let info = ctx.font_info(style);
    let dir = if style.direction == Direction::Rtl {
        BaseDirection::Rtl
    } else {
        BaseDirection::Ltr
    };
    let mut shaped = ctx.fonts.shape_with_direction(text, &info.style, dir);
    let mut text = text;
    if text == rustomium_style::truncation::ELLIPSIS
        && shaped
            .runs
            .iter()
            .flat_map(|r| &r.glyphs)
            .any(|g| g.id == 0)
    {
        text = "...";
        shaped = ctx.fonts.shape_with_direction(text, &info.style, dir);
    }
    let runs: Vec<TextRun> = shaped
        .runs
        .iter()
        .filter(|r| !r.glyphs.is_empty())
        .map(|r| TextRun {
            font: r.font.clone(),
            size: r.size,
            glyphs: r
                .positioned_glyphs()
                .map(|(id, x, y)| PositionedGlyph { id, x, y })
                .collect(),
        })
        .collect();
    Mark {
        text: text.to_owned(),
        runs,
        width: shaped.width,
    }
}

/// The `text-overflow` marks of block container `id` (line-left side,
/// line-right side), when it clips its overflow (CSS Overflow 4 §5.1);
/// an anonymous block takes its parent's (the box tree gives it the
/// value of a parent that clips).
fn text_overflow_marks(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    style: &ComputedValues,
) -> (Option<Mark>, Option<Mark>) {
    let Some(t) = style.text_overflow.as_deref() else {
        return (None, None);
    };
    if style.overflow_x == rustomium_style::computed::Overflow::Visible
        && ctx.tree.get(id).node.is_some()
    {
        return (None, None);
    }
    let (left, right) = t.sides(style.direction == Direction::Rtl);
    (
        left.text().map(|s| shape_mark(ctx, style, s)),
        right.text().map(|s| shape_mark(ctx, style, s)),
    )
}

#[derive(Debug)]
struct Node {
    kind: NodeKind,
    children: Vec<Node>,
    /// Left edge of the margin box (line coordinates).
    x: f32,
    /// Margin-box width.
    width: f32,
    /// Baseline relative to the root baseline (positive is down).
    baseline: f32,
    /// Extent above / below own baseline (layout bounds).
    above: f32,
    below: f32,
    level: u8,
    deferred: Option<Deferred>,
}

impl Node {
    fn new(kind: NodeKind) -> Self {
        Node {
            kind,
            children: Vec::new(),
            x: 0.0,
            width: 0.0,
            baseline: 0.0,
            above: 0.0,
            below: 0.0,
            level: 0,
            deferred: None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Parent {
    baseline: f32,
    ascent: f32,
    descent: f32,
    x_height: f32,
    size: f32,
}

#[derive(Debug, Clone, Copy)]
struct Ext {
    top: f32,
    bottom: f32,
}

impl Ext {
    fn add(&mut self, top: f32, bottom: f32) {
        self.top = self.top.min(top);
        self.bottom = self.bottom.max(bottom);
    }
}

struct InlineLayout<'p> {
    prep: &'p Prepared,
    container: Arc<ComputedValues>,
    content_x: f32,
    cb: Cb,
    /// Prefix sums of advances including inline edges and atomic widths.
    pre: Cow<'p, [f64]>,
    atomics: Vec<Option<BoxFragment>>,
    floats: Vec<Option<BoxFragment>>,
    item_cursor: usize,
    open: Vec<BoxId>,
    /// The block container.
    id: BoxId,
    out: Vec<Fragment>,
    pending: Vec<PendingAbs>,
    last_baseline: Option<f32>,
    /// Start/end edges of the current line (line coordinates).
    line_left: f32,
    line_right: f32,
    /// `text-overflow` marks: line-left side, line-right side.
    marks: (Option<Mark>, Option<Mark>),
    /// The soft hyphen the current line breaks at, shown as a hyphen.
    line_hyphen: Option<usize>,
    /// Height of the line whose fragments are being built.
    line_h: f32,
    /// Inline boxes open around the fragments being built.
    inline_depth: u32,
}

impl InlineLayout<'_> {
    fn n(&self) -> usize {
        self.prep.text.len()
    }

    /// Width of `[s, e)` for line breaking (trimmed, with edges and atomics).
    fn measure(&self, s: usize, e: usize) -> f32 {
        let (a, b) = trimmed(&self.prep.flags, s, e);
        let n = self.n();
        let b_idx = if e == n && b == n { n + 1 } else { b };
        (self.pre[b_idx.max(a)] - self.pre[a]) as f32
    }

    fn text_width(&self, range: &Range<usize>) -> f32 {
        (self.prep.pre_text[range.end] - self.prep.pre_text[range.start]) as f32
    }

    /// [`Self::text_width`] with the hyphen the line ends with.
    fn text_node_width(&self, range: &Range<usize>) -> f32 {
        let hyphen = match self.line_hyphen {
            Some(h) if range.contains(&h) => self.prep.hyphen_at(h + SHY.len()).unwrap_or(0.0),
            _ => 0.0,
        };
        self.text_width(range) + hyphen
    }
}

/// Lays out the inline content of block container `id` into line boxes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_inline_content(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    bfc: &mut Bfc,
    flow: &mut Flow,
    content_x: f32,
    cb: Cb,
    out: &mut Vec<Fragment>,
    pending: &mut Vec<PendingAbs>,
    baseline: &mut Option<f32>,
) {
    if bfc.clamp.as_ref().is_some_and(|c| c.done) {
        // After the clamp point of a line clamp: discarded, but for
        // absolutely positioned boxes.
        let prep = prepared(ctx, id);
        let y = flow.hypothetical_y();
        let slot = u32::try_from(out.len()).unwrap_or(u32::MAX);
        pending_after_clamp(ctx, &prep, 0, id, Point::new(content_x, y), slot, pending);
        return;
    }
    let prep = prepared(ctx, id);
    let container = ctx.tree.get(id).style.clone();
    let n = prep.text.len();
    let marks = text_overflow_marks(ctx, id, &container);

    // Per-layout advances: text + inline edges + atomic margin boxes.
    let mut adv = Advances::of(&prep);
    let mut atomics: Vec<Option<BoxFragment>> = Vec::with_capacity(prep.items.len());
    let mut floats: Vec<Option<BoxFragment>> = Vec::with_capacity(prep.items.len());
    let mut starts: Vec<usize> = Vec::new();
    let mut atomic_pending: Vec<(usize, Vec<PendingAbs>)> = Vec::new();
    for (i, item) in prep.items.iter().enumerate() {
        let mut atomic = None;
        let mut float = None;
        match item.kind {
            ItemKind::Atomic(b) => {
                let (mut frag, pend) = block::layout_atomic(ctx, b, cb);
                let st = &ctx.tree.get(b).style;
                // (Form-control widgets keep their text baseline even though
                // the UA stylesheet clips their overflow.)
                let widget = matches!(
                    ctx.tree.get(b).kind,
                    crate::box_tree::BoxKind::Replaced(crate::box_tree::Replaced {
                        kind: crate::box_tree::ReplacedKind::Widget,
                        ..
                    })
                );
                if !widget
                    && (st.overflow_x != rustomium_style::computed::Overflow::Visible
                        || st.overflow_y != rustomium_style::computed::Overflow::Visible)
                {
                    frag.baseline = None;
                }
                adv.add(
                    item.range.start,
                    (frag.rect.width + frag.margin.horizontal()).max(0.0),
                );
                if !pend.is_empty() {
                    atomic_pending.push((i, pend));
                }
                atomic = Some(frag);
            }
            ItemKind::Float(b) => {
                let (frag, pend) = block::layout_atomic(ctx, b, cb);
                if !pend.is_empty() {
                    atomic_pending.push((i, pend));
                }
                float = Some(frag);
            }
            ItemKind::Start(b) => {
                starts.push(item.range.start);
                let bx = ctx.tree.get(b);
                if bx.first_part {
                    let (m, bo, p) = inline_edges(&bx.style, cb.width);
                    let rtl = bx.style.direction == Direction::Rtl;
                    let e = if rtl {
                        m.right + bo.right + p.right
                    } else {
                        m.left + bo.left + p.left
                    };
                    adv.add(item.range.start, e);
                }
            }
            ItemKind::End(b) => {
                let start = starts.pop().unwrap_or(item.range.start);
                let bx = ctx.tree.get(b);
                if bx.last_part {
                    let (m, bo, p) = inline_edges(&bx.style, cb.width);
                    let rtl = bx.style.direction == Direction::Rtl;
                    let e = if rtl {
                        m.left + bo.left + p.left
                    } else {
                        m.right + bo.right + p.right
                    };
                    let at = if item.range.start > start {
                        prev_char_start(&prep.text, item.range.start)
                    } else {
                        item.range.start
                    };
                    adv.add(at, e);
                }
            }
            _ => {}
        }
        atomics.push(atomic);
        floats.push(float);
    }
    let pre = adv.prefix_sums();

    let mut st = InlineLayout {
        id,
        prep: &prep,
        container: container.clone(),
        content_x,
        cb,
        pre,
        atomics,
        floats,
        item_cursor: 0,
        open: Vec::new(),
        out: Vec::new(),
        pending: Vec::new(),
        last_baseline: None,
        line_left: 0.0,
        line_right: 0.0,
        marks,
        line_hyphen: None,
        line_h: 0.0,
        inline_depth: 0,
    };
    // Pending abspos inside atomics/floats are attached when the box is placed.
    let mut atomic_pending_map: Vec<Option<Vec<PendingAbs>>> =
        (0..prep.items.len()).map(|_| None).collect();
    for (i, p) in atomic_pending {
        atomic_pending_map[i] = Some(p);
    }

    let root_lh = ctx.line_height(&container);
    let rtl = container.direction == Direction::Rtl;
    let indent = sizing::lp(container.text_indent, cb.width);

    let mut y = if prep.has_content {
        flow.resolve()
    } else {
        flow.note_unresolved_read();
        flow.hypothetical_y()
    };

    let float_items: Vec<usize> = prep
        .items
        .iter()
        .enumerate()
        .filter(|(_, it)| matches!(it.kind, ItemKind::Float(_)))
        .map(|(i, _)| i)
        .collect();
    let mut next_float = 0usize;
    let mut deferred_floats: Vec<usize> = Vec::new();

    let breaks = &prep.breaks;
    let mut bi = 0usize;
    let mut line_start = 0usize;
    let mut first_line = true;
    let left_edge = content_x;
    let right_edge = content_x + cb.width;
    // Each iteration emits one line (or moves below a float); bounded.
    let max_iterations = breaks.len() * 4 + prep.items.len() * 2 + 16;
    let mut iterations = 0usize;
    loop {
        iterations += 1;
        if iterations > max_iterations {
            break;
        }
        let (mut l, mut r) = bfc.floats.available(y, y + root_lh, left_edge, right_edge);
        let line_indent = if first_line { indent } else { 0.0 };
        let mut avail = (r - l - line_indent).max(0.0);
        let mut last_fit: Option<usize> = None;
        // The last that fits outside the `wrap-inside: avoid` boxes.
        let mut last_fit_outside: Option<usize> = None;
        let mut end: Option<(usize, bool)> = None;
        let mut moved_down = false;
        while bi < breaks.len() {
            let (b, mandatory) = breaks[bi];
            // Floats anchored before this opportunity.
            while next_float < float_items.len() {
                let fi = float_items[next_float];
                let fo = prep.items[fi].range.start;
                if !(fo < b || fo == line_start) {
                    break;
                }
                next_float += 1;
                let Some(frag) = st.floats[fi].as_ref() else {
                    continue;
                };
                let fw = frag.rect.width + frag.margin.horizontal();
                let so_far = st.measure(line_start, fo);
                if so_far <= EPS || so_far + fw <= avail + EPS {
                    let mut pend = atomic_pending_map[fi].take().unwrap_or_default();
                    place_float(ctx, &mut st, fi, bfc, y, &mut pend);
                    st.pending.append(&mut pend);
                    (l, r) = bfc.floats.available(y, y + root_lh, left_edge, right_edge);
                    avail = (r - l - line_indent).max(0.0);
                } else {
                    deferred_floats.push(fi);
                }
            }
            let w = st.measure(line_start, b) + prep.hyphen_at(b).unwrap_or(0.0);
            if w <= avail + EPS {
                last_fit = Some(bi);
                if prep.avoid.is_empty() || !prep.inside_avoid(b) {
                    last_fit_outside = Some(bi);
                }
                bi += 1;
                if mandatory {
                    end = Some((b, true));
                    break;
                }
                continue;
            }
            if let Some(f) = last_fit_outside.or(last_fit) {
                end = Some((breaks[f].0, false));
                // Back to the opportunity after it.
                bi = f + 1;
                break;
            }
            // The first segment does not fit.
            let full = (right_edge - left_edge - line_indent).max(0.0);
            if avail + EPS < full
                && let Some(nb) = bfc.floats.next_bottom_after(y)
            {
                y = nb;
                moved_down = true;
                break;
            }
            // The opportunities `keep-all` suppressed, when there is no
            // other: the last that fits, else the first.
            let lo = prep.relaxed.partition_point(|&o| o <= line_start);
            let hi = prep.relaxed.partition_point(|&o| o < b);
            if lo < hi {
                let relaxed = &prep.relaxed[lo..hi];
                let cut = relaxed
                    .iter()
                    .rev()
                    .find(|&&o| st.measure(line_start, o) <= avail + EPS)
                    .unwrap_or(&relaxed[0]);
                end = Some((*cut, false));
                break;
            }
            // An emergency break (`overflow-wrap`) inside the segment: at
            // the last grapheme boundary that fits, else after the first
            // grapheme, in text that allows it.
            if prep.may_cut(line_start, b, BREAK_ANYWHERE) {
                let seg = &prep.text[line_start..b];
                let mut cut = None;
                for g in segment::grapheme_boundaries(seg) {
                    let cand = line_start + g;
                    if cand == line_start || cand == b || !prep.can_cut(cand, BREAK_ANYWHERE) {
                        continue;
                    }
                    if cut.is_some() && st.measure(line_start, cand) > avail + EPS {
                        break;
                    }
                    cut = Some(cand);
                    if st.measure(line_start, cand) > avail + EPS {
                        break;
                    }
                }
                if let Some(cut) = cut {
                    end = Some((cut, false));
                    break;
                }
            }
            end = Some((b, mandatory));
            bi += 1;
            break;
        }
        if moved_down {
            continue;
        }
        let (mut e, mut forced) = match end {
            Some(x) => x,
            None => (n, true),
        };
        // The last line of a line clamp ends with the block ellipsis when
        // content follows, broken at the last opportunity leaving room
        // for it (CSS Overflow 4 §4.4).
        let mut block_mark = None;
        if prep.has_content
            && let Some(c) = bfc.clamp.as_deref()
            && c.remaining == 1
            && let Some(text) = c.ellipsis.clone()
            && (prep.content_after(e) || c.content_follows(ctx))
        {
            let mark = shape_mark(ctx, &container, &text);
            if st.measure(line_start, e) + mark.width > avail + EPS
                && let Some(&(b, _)) = breaks
                    .iter()
                    .rev()
                    .filter(|&&(b, _)| b > line_start && b < e)
                    .find(|&&(b, _)| st.measure(line_start, b) + mark.width <= avail + EPS)
            {
                e = b;
                forced = false;
            }
            block_mark = Some(mark);
        }
        let is_last = e >= n && bi >= breaks.len();
        let line_left = if rtl { l } else { l + line_indent };
        let line_right = if rtl { r - line_indent } else { r };
        let lines_before = st.out.len();
        let h = emit_line(
            ctx,
            &mut st,
            &mut atomic_pending_map,
            line_start,
            e,
            forced && e < n,
            is_last,
            y,
            line_left,
            line_right,
            block_mark,
        );
        y += h;
        first_line = false;
        for fi in deferred_floats.drain(..) {
            let mut pend = atomic_pending_map[fi].take().unwrap_or_default();
            place_float(ctx, &mut st, fi, bfc, y, &mut pend);
            st.pending.append(&mut pend);
        }
        if let Some(c) = bfc.clamp.as_deref_mut()
            && st.out.len() > lines_before
            && matches!(st.out.last(), Some(Fragment::Line(_)))
        {
            c.remaining = c.remaining.saturating_sub(1);
            if c.remaining == 0 {
                c.done = true;
                break;
            }
        }
        line_start = e;
        if is_last || (e >= n && bi >= breaks.len()) {
            break;
        }
    }
    if bfc.clamp.as_ref().is_some_and(|c| c.done) {
        let slot = u32::try_from(st.out.len()).unwrap_or(u32::MAX);
        let at = Point::new(content_x, y);
        pending_after_clamp(ctx, &prep, st.item_cursor, id, at, slot, &mut st.pending);
    }
    // Floats never reached (e.g. at the very end).
    while next_float < float_items.len() && !bfc.clamp.as_ref().is_some_and(|c| c.done) {
        let fi = float_items[next_float];
        next_float += 1;
        let mut pend = atomic_pending_map[fi].take().unwrap_or_default();
        place_float(ctx, &mut st, fi, bfc, y, &mut pend);
        st.pending.append(&mut pend);
    }
    if prep.has_content {
        flow.cursor_y = y;
    }
    if let Some(b) = st.last_baseline {
        *baseline = Some(b);
    }
    // Slots of the abspos children are indices into `out`.
    let base = u32::try_from(out.len()).unwrap_or(u32::MAX);
    for p in &mut st.pending {
        if let Some((parent, index)) = &mut p.slot
            && *parent == id
        {
            *index = index.saturating_add(base);
        }
    }
    out.append(&mut st.out);
    pending.append(&mut st.pending);
}

/// The absolutely positioned boxes of the items from `from` on, after the
/// clamp point of a line clamp: their static position is `at` (BFC
/// coordinates), where the content ends.
fn pending_after_clamp(
    ctx: &LayoutContext<'_>,
    prep: &Prepared,
    from: usize,
    id: BoxId,
    at: Point,
    slot: u32,
    pending: &mut Vec<PendingAbs>,
) {
    for item in prep.items.get(from..).unwrap_or_default() {
        if let ItemKind::Abspos(b) = item.kind {
            pending.push(PendingAbs {
                box_id: b,
                static_pos: at,
                fixed: ctx.tree.get(b).style.position == rustomium_style::computed::Position::Fixed,
                static_rtl: false,
                static_align: None,
                slot: Some((id, slot)),
                in_slot: false,
                crossed_clip: false,
                nested: false,
                confined: false,
            });
        }
    }
}

fn place_float(
    ctx: &mut LayoutContext<'_>,
    st: &mut InlineLayout<'_>,
    fi: usize,
    bfc: &mut Bfc,
    min_y: f32,
    pend: &mut [PendingAbs],
) {
    let Some(mut frag) = st.floats[fi].take() else {
        return;
    };
    let ItemKind::Float(b) = st.prep.items[fi].kind else {
        return;
    };
    let style = ctx.tree.get(b).style.clone();
    let m = frag.margin;
    let rect = bfc.floats.place(
        style.float,
        (frag.rect.width + m.horizontal()).max(0.0),
        (frag.rect.height + m.vertical()).max(0.0),
        min_y,
        st.content_x,
        st.content_x + st.cb.width,
    );
    let (dx, dy) = relative_offset(&style, st.cb);
    let x = rect.x + m.left + dx;
    let y = rect.y + m.top + dy;
    frag.translate(x, y);
    offset_pending(pend, x, y);
    st.out.push(Fragment::Box(frag));
}

/// Builds one line box for `[s, e)` at `y`; returns its height.
#[allow(clippy::too_many_arguments)]
fn emit_line(
    ctx: &mut LayoutContext<'_>,
    st: &mut InlineLayout<'_>,
    atomic_pending: &mut [Option<Vec<PendingAbs>>],
    s: usize,
    e: usize,
    forced_break: bool,
    is_last: bool,
    y: f32,
    line_left: f32,
    line_right: f32,
    block_mark: Option<Mark>,
) -> f32 {
    let prep = st.prep;
    let tree = ctx.tree;
    let (cs, ce) = trimmed(&prep.flags, s, e);
    st.line_hyphen = (e < prep.text.len() && !forced_break && prep.hyphen_at(e).is_some())
        .then(|| e - SHY.len());
    let mut stack: Vec<Node> = vec![Node::new(NodeKind::Root)];
    for &b in &st.open {
        let mut node = Node::new(NodeKind::Inline {
            box_id: b,
            has_left: false,
            has_right: false,
        });
        node.level = prep.base_level;
        stack.push(node);
    }
    st.open.clear();
    let mut has_content = false;
    while st.item_cursor < prep.items.len() {
        let item = &prep.items[st.item_cursor];
        let o = item.range.start;
        match &item.kind {
            ItemKind::Text(t) => {
                if o >= e && !is_last {
                    break;
                }
                let a = o.max(cs);
                let b = item.range.end.min(ce);
                if a < b {
                    for (pi, piece) in t.pieces.iter().enumerate() {
                        let pa = a.max(piece.range.start);
                        let pb = b.min(piece.range.end);
                        if pa < pb {
                            let mut node = Node::new(NodeKind::Text {
                                item: st.item_cursor,
                                piece: pi,
                                range: pa..pb,
                            });
                            node.level = piece.level;
                            if let Some(parent) = stack.last_mut() {
                                parent.children.push(node);
                            }
                            has_content = true;
                        }
                    }
                }
                if item.range.end > e && !is_last {
                    break;
                }
            }
            ItemKind::Start(b) => {
                if !(o < e || is_last) {
                    break;
                }
                let bx = tree.get(*b);
                let rtl = bx.style.direction == Direction::Rtl;
                let first = bx.first_part;
                let mut node = Node::new(NodeKind::Inline {
                    box_id: *b,
                    has_left: if rtl { false } else { first },
                    has_right: if rtl { first } else { false },
                });
                node.level = prep
                    .levels
                    .as_ref()
                    .map_or(0, |l| l.get(o).copied().unwrap_or(prep.base_level));
                if has_horizontal_mbp(&bx.style) {
                    has_content = true;
                }
                stack.push(node);
            }
            ItemKind::End(b) => {
                if !(o <= e || is_last) {
                    break;
                }
                if stack.len() > 1 {
                    let mut node = stack.pop().unwrap_or_else(|| Node::new(NodeKind::Root));
                    let bx = tree.get(*b);
                    let rtl = bx.style.direction == Direction::Rtl;
                    if let NodeKind::Inline {
                        has_left,
                        has_right,
                        ..
                    } = &mut node.kind
                        && bx.last_part
                    {
                        if rtl {
                            *has_left = true;
                        } else {
                            *has_right = true;
                        }
                    }
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(node);
                    }
                }
            }
            ItemKind::Atomic(_) => {
                if !(o < e || is_last) {
                    break;
                }
                let mut node = Node::new(NodeKind::Atomic {
                    item: st.item_cursor,
                });
                node.level = prep.levels.as_ref().map_or(0, |l| l[o]);
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                }
                has_content = true;
            }
            ItemKind::Newline => {
                if !(o < e || is_last) {
                    break;
                }
                has_content = true;
            }
            ItemKind::Float(_) => {
                if !(o < e || is_last) {
                    break;
                }
            }
            ItemKind::Abspos(b) => {
                if !(o < e || is_last) {
                    break;
                }
                let mut node = Node::new(NodeKind::Anchor { box_id: *b });
                node.level = prep.base_level;
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                }
            }
            ItemKind::Marker(b) => {
                if !(o < e || is_last) {
                    break;
                }
                let mut node = Node::new(NodeKind::Marker { box_id: *b });
                node.level = prep.base_level;
                if let Some(parent) = stack.first_mut() {
                    parent.children.insert(0, node);
                }
                has_content = true;
            }
        }
        st.item_cursor += 1;
    }
    // Close inline boxes continuing on the next line.
    let mut reopen = Vec::new();
    while stack.len() > 1 {
        let node = stack.pop().unwrap_or_else(|| Node::new(NodeKind::Root));
        if let NodeKind::Inline { box_id, .. } = node.kind {
            reopen.push(box_id);
        }
        if let Some(parent) = stack.last_mut() {
            parent.children.push(node);
        }
    }
    reopen.reverse();
    st.open = reopen;
    let mut root = stack.pop().unwrap_or_else(|| Node::new(NodeKind::Root));
    root.level = prep.base_level;
    if let Some(m) = block_mark {
        let mut node = Node::new(NodeKind::Ellipsis(Box::new(m)));
        node.level = prep.base_level;
        root.children.push(node);
    }

    // ----- horizontal -----
    let avail = (line_right - line_left).max(0.0);
    let natural = measure_node(ctx, st, &mut root, 0.0);
    let rtl = st.container.direction == Direction::Rtl;
    let free = avail - natural;
    let spaces = count_spaces(st, &root);
    let justify = st.container.text_align == TextAlign::Justify
        && !is_last
        && !forced_break
        && free > EPS
        && spaces > 0;
    let extra = if justify { free / spaces as f32 } else { 0.0 };
    let total = if justify {
        measure_node(ctx, st, &mut root, extra)
    } else {
        natural
    };
    let align = match st.container.text_align {
        TextAlign::Start | TextAlign::Justify => {
            if rtl {
                TextAlign::Right
            } else {
                TextAlign::Left
            }
        }
        TextAlign::End => {
            if rtl {
                TextAlign::Left
            } else {
                TextAlign::Right
            }
        }
        a => a,
    };
    let free = avail - total;
    let offset = match align {
        TextAlign::Right if free > 0.0 || rtl => free,
        TextAlign::Center if free > 0.0 => free / 2.0,
        _ => 0.0,
    };
    if prep.levels.is_some() {
        reorder(&mut root);
    }
    st.line_left = line_left - st.content_x;
    st.line_right = line_right - st.content_x;
    let start_x = line_left + offset - st.content_x;
    place_node(ctx, st, &mut root, start_x);

    // ----- vertical -----
    if !has_content {
        // Zero-height line box (CSS 2 §9.4.2); still record abspos anchors.
        let mut anchors = Vec::new();
        collect_anchors(&root, false, &mut anchors);
        st.line_h = 0.0;
        for (b, x, in_inline) in anchors {
            let at = Point::new(st.content_x + x, y);
            let (static_pos, static_align) =
                anchor_static_align(st, &tree.get(b).style, at, in_inline);
            st.pending.push(PendingAbs {
                box_id: b,
                static_pos,
                fixed: tree.get(b).style.position == rustomium_style::computed::Position::Fixed,
                static_rtl: st.cb.rtl,
                static_align,
                // Before the line (approximately where it is in tree order).
                slot: Some((st.id, u32::try_from(st.out.len()).unwrap_or(u32::MAX))),
                in_slot: false,
                crossed_clip: false,
                nested: false,
                confined: false,
            });
        }
        return 0.0;
    }
    let container = st.container.clone();
    let info = ctx.font_info(&container);
    let lh = ctx.line_height(&container);
    let (a, d) = vmetrics(&info, &container);
    let hl = (lh - (a + d)) / 2.0;
    let mut ext = Ext {
        top: -(a + hl),
        bottom: d + hl,
    };
    let parent = Parent {
        baseline: 0.0,
        ascent: a,
        descent: d,
        x_height: if central(&container) {
            0.0
        } else {
            info.metrics.x_height
        },
        size: container.font.size,
    };
    let mut deferred: Vec<(Vec<usize>, Deferred)> = Vec::new();
    let mut path = Vec::new();
    for (i, child) in root.children.iter_mut().enumerate() {
        path.push(i);
        align_node(
            ctx,
            st,
            child,
            &parent,
            &mut ext,
            &mut path,
            &mut deferred,
            false,
        );
        path.pop();
    }
    for (p, kind) in &deferred {
        let node = node_at(&mut root, p);
        let mut local = Ext {
            top: f32::INFINITY,
            bottom: f32::NEG_INFINITY,
        };
        subtree_extent(node, &mut local);
        if !local.top.is_finite() {
            continue;
        }
        let h = local.bottom - local.top;
        if ext.bottom - ext.top < h {
            match kind {
                Deferred::Top => ext.bottom = ext.top + h,
                Deferred::Bottom => ext.top = ext.bottom - h,
            }
        }
        let delta = match kind {
            Deferred::Top => ext.top - local.top,
            Deferred::Bottom => ext.bottom - local.bottom,
        };
        shift_subtree(node, delta);
    }
    let line_h = (ext.bottom - ext.top).max(0.0);
    let baseline_y = -ext.top;
    let content_right = truncate_overflow(tree, st, &mut root);
    kern_mark(ctx, st, &mut root);

    // ----- fragments -----
    let mut children = Vec::with_capacity(root.children.len());
    let line_origin = Point::ZERO;
    st.line_h = line_h;
    for child in &root.children {
        build_fragments(
            ctx,
            st,
            atomic_pending,
            child,
            baseline_y,
            line_origin,
            y,
            &mut children,
        );
    }
    let line = LineFragment {
        // (As wide as the content hidden by `text-overflow`: it stays
        // scrollable overflow.)
        rect: Rect::new(st.content_x, y, st.cb.width.max(content_right), line_h),
        baseline: baseline_y,
        children: children.into(),
    };
    st.last_baseline = Some(y + baseline_y);
    st.out.push(Fragment::Line(line));
    line_h
}

fn node_at<'n>(root: &'n mut Node, path: &[usize]) -> &'n mut Node {
    let mut node = root;
    for &i in path {
        if i >= node.children.len() {
            break;
        }
        node = &mut node.children[i];
    }
    node
}

/// The abspos anchors under `node`, with their position and whether an
/// inline box contains them.
fn collect_anchors(node: &Node, in_inline: bool, out: &mut Vec<(BoxId, f32, bool)>) {
    if let NodeKind::Anchor { box_id } = node.kind {
        out.push((box_id, node.x, in_inline));
    }
    let in_inline = in_inline || matches!(node.kind, NodeKind::Inline { .. });
    for c in &node.children {
        collect_anchors(c, in_inline, out);
    }
}

/// Static position and alignment of an abspos box anchored at `at` in the
/// current line (CSS Position 3 §4.3, CSS Align 3): with an inline box
/// parent the static-position rectangle is zero-width at `at` and as tall
/// as the line (`justify-self` / `align-self` only); with the block
/// container as parent it is the container's content box inline and the
/// line's top edge (zero height) in the block axis.
fn anchor_static_align(
    st: &InlineLayout<'_>,
    child: &ComputedValues,
    at: Point,
    in_inline: bool,
) -> (Point, Option<crate::block::StaticAlign>) {
    if in_inline {
        let a = crate::block::self_static_align(None, child, st.cb.rtl, 0.0, st.line_h);
        (at, a)
    } else {
        let a = crate::block::self_static_align(
            Some(&st.container),
            child,
            st.cb.rtl,
            st.cb.width,
            0.0,
        );
        match a {
            Some(a) => (Point::new(st.content_x, at.y), Some(a)),
            None => (at, None),
        }
    }
}

fn count_spaces(st: &InlineLayout<'_>, node: &Node) -> usize {
    let mut n = 0;
    if let NodeKind::Text { range, .. } = &node.kind {
        n += st.prep.text[range.clone()]
            .bytes()
            .filter(|&b| b == b' ')
            .count();
    }
    for c in &node.children {
        n += count_spaces(st, c);
    }
    n
}

fn measure_node(
    ctx: &mut LayoutContext<'_>,
    st: &InlineLayout<'_>,
    node: &mut Node,
    extra: f32,
) -> f32 {
    let w = match &node.kind {
        NodeKind::Root => {
            let mut w = 0.0;
            for c in &mut node.children {
                w += measure_node(ctx, st, c, extra);
            }
            w
        }
        NodeKind::Inline {
            box_id,
            has_left,
            has_right,
        } => {
            let style = ctx.tree.get(*box_id).style.clone();
            let (m, b, p) = inline_edges(&style, st.cb.width);
            let mut w = 0.0;
            if *has_left {
                w += m.left + b.left + p.left;
            }
            if *has_right {
                w += m.right + b.right + p.right;
            }
            for c in &mut node.children {
                w += measure_node(ctx, st, c, extra);
            }
            w
        }
        NodeKind::Text { range, .. } => {
            let spaces = if extra > 0.0 {
                st.prep.text[range.clone()]
                    .bytes()
                    .filter(|&b| b == b' ')
                    .count()
            } else {
                0
            };
            st.text_node_width(range) + extra * spaces as f32
        }
        NodeKind::Atomic { item } => st.atomics[*item]
            .as_ref()
            .map_or(0.0, |f| (f.rect.width + f.margin.horizontal()).max(0.0)),
        NodeKind::Ellipsis(m) => m.width,
        NodeKind::Marker { .. } | NodeKind::Anchor { .. } => 0.0,
    };
    node.width = w;
    w
}

/// Reorders children by bidi level (rule L2), per nesting level.
fn reorder(node: &mut Node) {
    for c in &mut node.children {
        reorder(c);
    }
    if let NodeKind::Inline { .. } = node.kind
        && let Some(min) = node.children.iter().map(|c| c.level).min()
    {
        node.level = min;
    }
    if node.children.len() > 1 && node.children.iter().any(|c| c.level > 0) {
        let levels: Vec<u8> = node.children.iter().map(|c| c.level).collect();
        let order = visual_order(&levels);
        let mut taken: Vec<Option<Node>> = node.children.drain(..).map(Some).collect();
        for i in order {
            if let Some(n) = taken[i].take() {
                node.children.push(n);
            }
        }
    }
}

fn place_node(ctx: &mut LayoutContext<'_>, st: &InlineLayout<'_>, node: &mut Node, x: f32) {
    node.x = x;
    let mut cx = x;
    if let NodeKind::Inline {
        box_id, has_left, ..
    } = &node.kind
        && *has_left
    {
        let style = ctx.tree.get(*box_id).style.clone();
        let (m, b, p) = inline_edges(&style, st.cb.width);
        cx += m.left + b.left + p.left;
    }
    for c in &mut node.children {
        place_node(ctx, st, c, cx);
        cx += c.width;
    }
}

#[allow(clippy::too_many_arguments)]
fn align_node(
    ctx: &mut LayoutContext<'_>,
    st: &InlineLayout<'_>,
    node: &mut Node,
    parent: &Parent,
    ext: &mut Ext,
    path: &mut Vec<usize>,
    deferred: &mut Vec<(Vec<usize>, Deferred)>,
    in_deferred: bool,
) {
    let (style, above, below, own_lh, metrics) = match &node.kind {
        NodeKind::Inline { box_id, .. } => {
            let style = ctx.tree.get(*box_id).style.clone();
            let info = ctx.font_info(&style);
            let lh = ctx.line_height(&style);
            let (a, d) = vmetrics(&info, &style);
            let hl = (lh - (a + d)) / 2.0;
            (Some(style), a + hl, d + hl, lh, Some(info))
        }
        NodeKind::Atomic { item } => {
            let Some(f) = st.atomics[*item].as_ref() else {
                return;
            };
            let ItemKind::Atomic(b) = st.prep.items[*item].kind else {
                return;
            };
            let style = ctx.tree.get(b).style.clone();
            let mh = f.rect.height + f.margin.vertical();
            let above = match f.baseline {
                // (On the central baseline of a vertical line, its border
                // box centred: CSS Align 3 §9.1.)
                _ if central(&st.container) => f.margin.top + f.rect.height / 2.0,
                Some(bl) => f.margin.top + bl,
                None => mh,
            };
            let lh = ctx.line_height(&style);
            (Some(style), above, mh - above, lh, None)
        }
        NodeKind::Text { .. }
        | NodeKind::Marker { .. }
        | NodeKind::Anchor { .. }
        | NodeKind::Ellipsis(_)
        | NodeKind::Root => {
            node.baseline = parent.baseline;
            return;
        }
    };
    let Some(style) = style else {
        return;
    };
    node.above = above;
    node.below = below;
    let va = style.vertical_align;
    let shift = match va {
        VerticalAlign::Baseline => 0.0,
        VerticalAlign::Sub => parent.size / 5.0,
        VerticalAlign::Super => -parent.size / 3.0,
        VerticalAlign::TextTop => -parent.ascent + above,
        VerticalAlign::TextBottom => parent.descent - below,
        VerticalAlign::Middle => -parent.x_height / 2.0 - (below - above) / 2.0,
        VerticalAlign::LengthPercentage(l) => -sizing::lp(l, own_lh),
        VerticalAlign::Top | VerticalAlign::Bottom => 0.0,
    };
    let is_deferred = !in_deferred && matches!(va, VerticalAlign::Top | VerticalAlign::Bottom);
    if is_deferred {
        node.deferred = Some(if va == VerticalAlign::Top {
            Deferred::Top
        } else {
            Deferred::Bottom
        });
        node.baseline = 0.0;
        deferred.push((path.clone(), node.deferred.unwrap_or(Deferred::Top)));
    } else {
        node.baseline = parent.baseline + shift;
        if !in_deferred {
            ext.add(node.baseline - above, node.baseline + below);
        }
    }
    if let Some(info) = metrics {
        let (ascent, descent) = vmetrics(&info, &style);
        let me = Parent {
            baseline: node.baseline,
            ascent,
            descent,
            x_height: if central(&style) {
                0.0
            } else {
                info.metrics.x_height
            },
            size: style.font.size,
        };
        for (i, c) in node.children.iter_mut().enumerate() {
            path.push(i);
            align_node(
                ctx,
                st,
                c,
                &me,
                ext,
                path,
                deferred,
                in_deferred || is_deferred,
            );
            path.pop();
        }
    }
}

/// Whether lines of `style` align on the central baseline: vertical
/// typographic mode (CSS Inline 3 §4.1, `dominant-baseline: auto`).
pub(crate) fn central(style: &ComputedValues) -> bool {
    use rustomium_style::computed::{TextOrientation, WritingMode};
    matches!(
        style.writing_mode,
        WritingMode::VerticalRl | WritingMode::VerticalLr
    ) && style.text_orientation != TextOrientation::Sideways
}

/// The ascent and descent of the first available font of `style` from the
/// dominant baseline: on the central baseline, half the height each.
fn vmetrics(info: &crate::context::FontInfo, style: &ComputedValues) -> (f32, f32) {
    let (a, d) = (info.metrics.ascent, info.metrics.descent);
    if central(style) {
        let h = (a + d) / 2.0;
        (h, h)
    } else {
        (a, d)
    }
}

fn subtree_extent(node: &Node, ext: &mut Ext) {
    if matches!(node.kind, NodeKind::Inline { .. } | NodeKind::Atomic { .. }) {
        ext.add(node.baseline - node.above, node.baseline + node.below);
    }
    for c in &node.children {
        subtree_extent(c, ext);
    }
}

fn shift_subtree(node: &mut Node, delta: f32) {
    node.baseline += delta;
    for c in &mut node.children {
        shift_subtree(c, delta);
    }
}

/// The extent `(left, right)` of the content of `node` (line
/// coordinates; marks excluded).
fn content_extent(node: &Node, ext: &mut (f32, f32)) {
    match node.kind {
        NodeKind::Text { .. } | NodeKind::Atomic { .. } | NodeKind::Inline { .. } => {
            ext.0 = ext.0.min(node.x);
            ext.1 = ext.1.max(node.x + node.width);
        }
        _ => {}
    }
    for c in &node.children {
        content_extent(c, ext);
    }
}

/// Hides the content of a line that overflows its edges behind the block
/// ellipsis of a line clamp or the `text-overflow` marks (CSS Overflow 4
/// §5.1, §4.4): whole grapheme clusters and atomic inlines that would
/// overlap the mark are removed, and the mark follows what remains. The
/// line's size is unchanged. Returns the right edge of the content before
/// (line coordinates).
fn truncate_overflow(
    tree: &crate::box_tree::BoxTree,
    st: &InlineLayout<'_>,
    root: &mut Node,
) -> f32 {
    let mut ext = (f32::INFINITY, f32::NEG_INFINITY);
    content_extent(root, &mut ext);
    let content_right = ext.1.max(0.0);
    let block = root
        .children
        .iter()
        .position(|c| matches!(c.kind, NodeKind::Ellipsis(_)));
    if block.is_none() && st.marks.0.is_none() && st.marks.1.is_none() {
        return content_right;
    }
    let end_right = st.container.direction != Direction::Rtl;
    // The block ellipsis takes the end side.
    let (left, right) = (st.marks.0.as_ref(), st.marks.1.as_ref());
    let sides = [
        (
            true,
            if end_right || block.is_none() {
                right
            } else {
                None
            },
        ),
        (
            false,
            if !end_right || block.is_none() {
                left
            } else {
                None
            },
        ),
    ];
    if let Some(i) = block {
        let overflows = {
            let m = &root.children[i];
            if end_right {
                m.x + m.width > st.line_right + EPS
            } else {
                m.x < st.line_left - EPS
            }
        };
        if overflows {
            let mark = root.children.remove(i);
            truncate_side(tree, st, root, end_right, mark, ext, false);
        }
    }
    for (side_right, mark) in sides {
        let Some(mark) = mark else { continue };
        if block.is_some() && side_right == end_right {
            continue;
        }
        let mut ext = (f32::INFINITY, f32::NEG_INFINITY);
        content_extent(root, &mut ext);
        let overflows = if side_right {
            ext.1 > st.line_right + EPS
        } else {
            ext.0 < st.line_left - EPS
        };
        if overflows {
            let mut node = Node::new(NodeKind::Ellipsis(Box::new(mark.clone())));
            node.width = mark.width;
            node.level = st.prep.base_level;
            truncate_side(tree, st, root, side_right, node, ext, true);
        }
    }
    content_right
}

/// Moves a mark after text in the block's font by the kerning between
/// the text's last character and it, as if they were shaped together
/// (as `text…` written out is).
fn kern_mark(ctx: &mut LayoutContext<'_>, st: &InlineLayout<'_>, root: &mut Node) {
    let Some(i) = root
        .children
        .iter()
        .position(|c| matches!(c.kind, NodeKind::Ellipsis(_)))
    else {
        return;
    };
    let rtl = st.container.direction == Direction::Rtl;
    let (mx, mw) = (root.children[i].x, root.children[i].width);
    // The text the mark follows (in the line's direction).
    fn find(node: &Node, at: f32, rtl: bool) -> Option<&Node> {
        if let NodeKind::Text { .. } = node.kind {
            let edge = if rtl { node.x } else { node.x + node.width };
            return ((edge - at).abs() < 0.01 && node.width > 0.0).then_some(node);
        }
        node.children.iter().rev().find_map(|c| find(c, at, rtl))
    }
    let at = if rtl { mx + mw } else { mx };
    let Some(prev) = root.children.iter().find_map(|c| find(c, at, rtl)) else {
        return;
    };
    let NodeKind::Text { item, range, .. } = &prev.kind else {
        return;
    };
    let ItemKind::Text(t) = &st.prep.items[*item].kind else {
        return;
    };
    if (prev.level % 2 == 1) != rtl || *t.style.font != *st.container.font {
        return;
    }
    let NodeKind::Ellipsis(mark) = &root.children[i].kind else {
        return;
    };
    let text = &st.prep.text[range.clone()];
    let Some((last, _)) = text.char_indices().next_back() else {
        return;
    };
    let last = &text[last..];
    let info = ctx.font_info(&st.container);
    let dir = if rtl {
        BaseDirection::Rtl
    } else {
        BaseDirection::Ltr
    };
    let pair = format!("{last}{}", mark.text);
    let joined = ctx
        .fonts
        .shape_with_direction(&pair, &info.style, dir)
        .width;
    let alone = ctx.fonts.shape_with_direction(last, &info.style, dir).width;
    let kern = joined - alone - mark.width;
    if kern.is_finite() && kern.abs() < mark.width.max(1.0) {
        root.children[i].x += if rtl { -kern } else { kern };
    }
}

/// Truncates the content of `root` at its `right` (or left) edge to make
/// room for `mark`, which is placed after what remains. `clip_first`:
/// the line's first character or atomic inline stays (`text-overflow`).
fn truncate_side(
    tree: &crate::box_tree::BoxTree,
    st: &InlineLayout<'_>,
    root: &mut Node,
    right: bool,
    mut mark: Node,
    ext: (f32, f32),
    clip_first: bool,
) {
    let w = mark.width;
    let cut = if right {
        st.line_right - w
    } else {
        st.line_left + w
    };
    let has_content = ext.0 <= ext.1;
    // Where the content starts (the mark's place when none remains).
    let mut edge = match (has_content, right) {
        (true, true) => ext.0,
        (true, false) => ext.1,
        (false, true) => st.line_left,
        (false, false) => st.line_right,
    };
    let mut cx = Cut {
        right,
        at: cut,
        done: false,
        first: clip_first,
    };
    truncate_children(tree, st, &mut root.children, &mut cx, &mut edge);
    mark.baseline = 0.0;
    if right {
        mark.x = edge;
        root.children.push(mark);
    } else {
        mark.x = edge - w;
        root.children.insert(0, mark);
    }
}

/// Where [`truncate_side`] cuts a line.
struct Cut {
    /// At the right edge (else the left one).
    right: bool,
    /// Content beyond this (line coordinates) is hidden...
    at: f32,
    /// ...from the first that does not fit on.
    done: bool,
    /// Nothing kept yet: the first character or atomic inline of the
    /// line is clipped rather than hidden (CSS Overflow 4 §5.1).
    first: bool,
}

fn truncate_children(
    tree: &crate::box_tree::BoxTree,
    st: &InlineLayout<'_>,
    children: &mut Vec<Node>,
    cx: &mut Cut,
    edge: &mut f32,
) {
    let n = children.len();
    let mut keep = vec![true; n];
    for k in 0..n {
        let i = if cx.right { k } else { n - 1 - k };
        keep[i] = truncate_node(tree, st, &mut children[i], cx, edge);
    }
    let mut it = keep.into_iter();
    children.retain(|_| it.next().unwrap_or(true));
}

/// Truncates one node (visual order: left to right when cutting at the
/// right edge); returns whether it stays.
fn truncate_node(
    tree: &crate::box_tree::BoxTree,
    st: &InlineLayout<'_>,
    node: &mut Node,
    cx: &mut Cut,
    edge: &mut f32,
) -> bool {
    let (right, cut) = (cx.right, cx.at);
    let keeps = |n: &Node| {
        matches!(
            n.kind,
            NodeKind::Anchor { .. } | NodeKind::Marker { .. } | NodeKind::Ellipsis(_)
        )
    };
    if cx.done {
        return keeps(node);
    }
    let (x0, x1) = (node.x, node.x + node.width);
    let fits = if right {
        x1 <= cut + EPS
    } else {
        x0 >= cut - EPS
    };
    let reach = |cx: &mut Cut, edge: &mut f32, a: f32, b: f32| {
        cx.first = false;
        if right {
            *edge = edge.max(b);
        } else {
            *edge = edge.min(a);
        }
    };
    let Node {
        kind,
        children,
        x,
        width,
        level,
        ..
    } = node;
    match kind {
        NodeKind::Text { range, .. } => {
            if fits {
                reach(cx, edge, x0, x1);
                return true;
            }
            cx.done = true;
            let avail = if right { cut - x0 } else { x1 - cut };
            let bounds = segment::grapheme_boundaries(&st.prep.text[range.clone()]);
            // The part on the kept side: the logical start of left-to-right
            // text kept from the left.
            let keep_start = (*level % 2 == 0) == right;
            let (s, e) = (range.start, range.end);
            let kept = if keep_start {
                let mut k = s;
                for &g in &bounds {
                    let cand = s + g;
                    if cand == s {
                        continue;
                    }
                    if st.text_width(&(s..cand)) > avail + EPS {
                        if cx.first && k == s {
                            k = cand;
                        }
                        break;
                    }
                    k = cand;
                }
                s..k
            } else {
                let mut k = e;
                for &g in bounds.iter().rev() {
                    let cand = s + g;
                    if cand == e {
                        continue;
                    }
                    if st.text_width(&(cand..e)) > avail + EPS {
                        if cx.first && k == e {
                            k = cand;
                        }
                        break;
                    }
                    k = cand;
                }
                k..e
            };
            if kept.is_empty() {
                return false;
            }
            let w = st.text_width(&kept);
            *range = kept;
            *width = w;
            if !right {
                *x = x1 - w;
            }
            reach(cx, edge, *x, *x + w);
            true
        }
        NodeKind::Atomic { .. } => {
            let first = cx.first;
            if fits || first {
                reach(cx, edge, x0, x1);
            }
            cx.done |= !fits;
            fits || first
        }
        NodeKind::Inline {
            box_id,
            has_left,
            has_right,
        } => {
            if fits {
                reach(cx, edge, x0, x1);
                return true;
            }
            let style = &tree.get(*box_id).style;
            let (m, b, p) = inline_edges(style, st.cb.width);
            let left_edge = if *has_left {
                m.left + b.left + p.left
            } else {
                0.0
            };
            let right_edge = if *has_right {
                m.right + b.right + p.right
            } else {
                0.0
            };
            // A box starting beyond the cut goes; one across it keeps its
            // size (hiding only content), as in browsers.
            if !cx.first
                && ((right && x0 + left_edge > cut + EPS)
                    || (!right && x1 - right_edge < cut - EPS))
            {
                cx.done = true;
                return false;
            }
            let mut inner = if right {
                x0 + left_edge
            } else {
                x1 - right_edge
            };
            truncate_children(tree, st, children, cx, &mut inner);
            // (The kept content's end, or the box's start edge: which
            // alone keeps nothing.)
            let first = cx.first;
            reach(cx, edge, inner, inner);
            cx.first = first;
            cx.done = true;
            true
        }
        _ => true,
    }
}

fn slice_glyphs(
    st: &InlineLayout<'_>,
    piece: &Piece,
    range: &Range<usize>,
    extra: f32,
    stops: &mut Vec<(u32, f32)>,
) -> (Vec<TextRun>, f32) {
    let text = &st.prep.text;
    let mut runs: Vec<TextRun> = Vec::new();
    let mut cur: Option<u16> = None;
    let mut x = 0.0f32;
    let n = piece.glyphs.len();
    let mut last_cluster: Option<u32> = None;
    let span = piece.glyph_span(range);
    // (One more: the end of the fragment, see `text_offsets`.)
    stops.reserve_exact(span.len() + 1);
    // The soft hyphen the line breaks at shows as a hyphen.
    let hyphen = st
        .line_hyphen
        .filter(|h| range.contains(h))
        .and_then(|h| Some((u32::try_from(h).ok()?, piece.hyphen?)));
    for (i, g) in piece.glyphs[span.clone()].iter().enumerate() {
        let i = span.start + i;
        let c = g.cluster as usize;
        if c < range.start || c >= range.end {
            continue;
        }
        let shown;
        let g = match hyphen {
            Some((at, h)) if g.cluster == at => {
                if last_cluster == Some(at) {
                    continue;
                }
                shown = Glyph { cluster: at, ..h };
                &shown
            }
            _ => g,
        };
        if last_cluster != Some(g.cluster) {
            last_cluster = Some(g.cluster);
            stops.push(((c - range.start) as u32, x));
        }
        if cur != Some(g.run) {
            let (font, size) = piece
                .fonts
                .get(usize::from(g.run))
                .cloned()
                .unwrap_or_else(|| piece.fonts[0].clone());
            runs.push(TextRun {
                font,
                size,
                glyphs: Vec::with_capacity(span.end - i),
            });
            cur = Some(g.run);
        }
        if let Some(run) = runs.last_mut() {
            run.glyphs.push(PositionedGlyph {
                id: g.id,
                x: x + g.dx,
                y: g.dy,
            });
        }
        x += g.adv;
        let last_of_cluster = i + 1 == n || piece.glyphs[i + 1].cluster != g.cluster;
        if extra > 0.0 && last_of_cluster && text.as_bytes().get(c) == Some(&b' ') {
            x += extra;
        }
    }
    (runs, x)
}

#[allow(clippy::too_many_arguments)]
fn build_fragments(
    ctx: &mut LayoutContext<'_>,
    st: &mut InlineLayout<'_>,
    atomic_pending: &mut [Option<Vec<PendingAbs>>],
    node: &Node,
    baseline_y: f32,
    origin: Point,
    line_y: f32,
    out: &mut Vec<Fragment>,
) {
    let tree = ctx.tree;
    match &node.kind {
        NodeKind::Root => {}
        NodeKind::Inline {
            box_id,
            has_left,
            has_right,
        } => {
            let b = tree.get(*box_id);
            let style = b.style.clone();
            let info = ctx.font_info(&style);
            let (m, bo, p) = inline_edges(&style, st.cb.width);
            let (a, d) = vmetrics(&info, &style);
            let ml = if *has_left { m.left } else { 0.0 };
            let mr = if *has_right { m.right } else { 0.0 };
            let left = node.x + ml;
            let width = (node.width - ml - mr).max(0.0);
            let base = baseline_y + node.baseline;
            let top = base - a - p.top - bo.top;
            let height = a + d + p.vertical() + bo.vertical();
            let (dx, dy) = relative_offset(&style, st.cb);
            let rect = Rect::new(left + dx - origin.x, top + dy - origin.y, width, height);
            let border = Edges::new(
                bo.top,
                if *has_right { bo.right } else { 0.0 },
                bo.bottom,
                if *has_left { bo.left } else { 0.0 },
            );
            let padding = Edges::new(
                p.top,
                if *has_right { p.right } else { 0.0 },
                p.bottom,
                if *has_left { p.left } else { 0.0 },
            );
            // Children are positioned relative to the unshifted origin, so
            // they move together with a relatively positioned inline box.
            let mut children = Vec::with_capacity(node.children.len());
            st.inline_depth += 1;
            for c in &node.children {
                build_fragments(
                    ctx,
                    st,
                    atomic_pending,
                    c,
                    baseline_y,
                    Point::new(left, top),
                    line_y,
                    &mut children,
                );
            }
            st.inline_depth -= 1;
            out.push(Fragment::Box(BoxFragment {
                node: b.node,
                pseudo: b.pseudo,
                style,
                kind: BoxFragmentKind::Inline,
                rect,
                border,
                padding,
                margin: Edges::new(m.top, mr, m.bottom, ml),
                children: children.into(),
                baseline: Some(base - top),
                is_float: false,
                is_abspos: false,
                is_atomic_inline: false,
                background_propagated: false,
                is_flex_item: false,
                is_grid_item: false,
                transform: None,
                borders_collapsed: false,
                collapsed_borders: None,
                scroll_offset: Point::ZERO,
                sticky: None,
                abspos_slots: None,
                containing_block: None,
                grid_tracks: None,
                anchor_scroll: None,
                in_slot: false,
            }));
        }
        NodeKind::Text { item, piece, range } => {
            let ItemKind::Text(t) = &st.prep.items[*item].kind else {
                return;
            };
            let piece = &t.pieces[*piece];
            let tb = tree.get(t.box_id);
            let info = ctx.font_info(&t.style);
            let natural = st.text_node_width(range);
            let spaces_extra = if node.width > natural + EPS {
                let spaces = st.prep.text[range.clone()]
                    .bytes()
                    .filter(|&b| b == b' ')
                    .count();
                if spaces > 0 {
                    (node.width - natural) / spaces as f32
                } else {
                    0.0
                }
            } else {
                0.0
            };
            let mut stops = Vec::new();
            let (runs, _w) = slice_glyphs(st, piece, range, spaces_extra, &mut stops);
            let offsets = text_offsets(&st.prep.src, range, stops, node.width);
            let (a, d) = vmetrics(&info, &t.style);
            let base = baseline_y + node.baseline;
            out.push(Fragment::Text(TextFragment {
                node: tb.node,
                pseudo: tb.pseudo,
                style: t.style.clone(),
                rect: Rect::new(node.x - origin.x, base - a - origin.y, node.width, a + d),
                baseline: a,
                text: st.prep.text[range.clone()].to_owned(),
                runs,
                decorations: tb.decorations.clone(),
                metrics: info.metrics,
                offsets,
            }));
        }
        NodeKind::Atomic { item } => {
            let Some(mut frag) = st.atomics[*item].take() else {
                return;
            };
            let ItemKind::Atomic(b) = st.prep.items[*item].kind else {
                return;
            };
            let style = tree.get(b).style.clone();
            let base = baseline_y + node.baseline;
            let (dx, dy) = relative_offset(&style, st.cb);
            let x = node.x + frag.margin.left + dx;
            let y = base - node.above + frag.margin.top + dy;
            frag.translate(x - origin.x, y - origin.y);
            if let Some(mut pend) = atomic_pending[*item].take() {
                // Relative to the atomic's border box -> BFC coordinates.
                offset_pending(&mut pend, st.content_x + x, line_y + y);
                st.pending.append(&mut pend);
            }
            out.push(Fragment::Box(frag));
        }
        NodeKind::Marker { box_id } => {
            let b = tree.get(*box_id);
            let Some(&text_id) = b.children.first() else {
                return;
            };
            let tb = tree.get(text_id);
            let BoxKind::Text(text) = &tb.kind else {
                return;
            };
            let style = b.style.clone();
            let info = ctx.font_info(&style);
            let shaped = ctx.fonts.shape(text, &info.style);
            let runs: Vec<TextRun> = shaped
                .runs
                .iter()
                .filter(|r| !r.glyphs.is_empty())
                .map(|r| TextRun {
                    font: r.font.clone(),
                    size: r.size,
                    glyphs: r
                        .positioned_glyphs()
                        .map(|(id, x, y)| PositionedGlyph { id, x, y })
                        .collect(),
                })
                .collect();
            let w = shaped.width;
            let rtl = st.container.direction == Direction::Rtl;
            let (a, d) = vmetrics(&info, &style);
            // Outside markers sit just outside the line's start edge,
            // independent of `text-align`.
            let x = if rtl { st.line_right } else { st.line_left - w };
            let base = baseline_y;
            out.push(Fragment::Text(TextFragment {
                node: b.node,
                pseudo: b.pseudo,
                style: style.clone(),
                rect: Rect::new(x - origin.x, base - a - origin.y, w, a + d),
                baseline: a,
                text: text.to_string(),
                runs,
                decorations: Arc::from([]),
                metrics: info.metrics,
                offsets: TextOffsets::default(),
            }));
        }
        NodeKind::Ellipsis(m) => {
            let style = st.container.clone();
            let info = ctx.font_info(&style);
            let (a, d) = vmetrics(&info, &style);
            let base = baseline_y + node.baseline;
            out.push(Fragment::Text(TextFragment {
                node: None,
                pseudo: None,
                style,
                rect: Rect::new(node.x - origin.x, base - a - origin.y, m.width, a + d),
                baseline: a,
                text: m.text.clone(),
                runs: m.runs.clone(),
                decorations: tree.get(st.id).decorations.clone(),
                metrics: info.metrics,
                offsets: TextOffsets::default(),
            }));
        }
        NodeKind::Anchor { box_id } => {
            let at = Point::new(st.content_x + node.x, line_y);
            let (static_pos, static_align) =
                anchor_static_align(st, &tree.get(*box_id).style, at, st.inline_depth > 0);
            st.pending.push(PendingAbs {
                box_id: *box_id,
                static_pos,
                fixed: tree.get(*box_id).style.position
                    == rustomium_style::computed::Position::Fixed,
                static_rtl: st.cb.rtl,
                static_align,
                // Before the line (approximately where it is in tree order).
                slot: Some((st.id, u32::try_from(st.out.len()).unwrap_or(u32::MAX))),
                in_slot: false,
                crossed_clip: false,
                nested: false,
                confined: false,
            });
        }
    }
}

/// The DOM offset map and caret stops of a text fragment covering
/// `range` of the paragraph text.
fn text_offsets(
    src: &[u32],
    range: &Range<usize>,
    mut stops: Vec<(u32, f32)>,
    width: f32,
) -> TextOffsets {
    // (Nearly always one entry: the text as it is in the node.)
    let mut map: Vec<(u32, u32)> = Vec::with_capacity(1);
    for i in range.clone() {
        let Some(&s) = src.get(i) else { break };
        // The later bytes of a char share its source offset: no
        // breakpoint (data offsets map to the char's first byte).
        if i > range.start && src.get(i - 1) == Some(&s) {
            continue;
        }
        let rel = (i - range.start) as u32;
        let expected = map.last().map(|&(t, d)| d + (rel - t));
        if expected != Some(s) {
            map.push((rel, s));
        }
    }
    let order = |a: &(u32, f32), b: &(u32, f32)| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1));
    // Left-to-right text gives them in order already.
    if !stops.is_sorted_by(|a, b| order(a, b).is_le()) {
        stops.sort_by(order);
    }
    stops.dedup_by_key(|s| s.0);
    stops.push(((range.end - range.start) as u32, width));
    TextOffsets { map, stops }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trimming() {
        let flags = [COLLAPSIBLE, 0, 0, COLLAPSIBLE];
        assert_eq!(trimmed(&flags, 0, 4), (1, 3));
        assert_eq!(trimmed(&flags, 3, 4), (4, 4));
    }

    #[test]
    fn glyph_span_finds_a_lines_glyphs() {
        let piece = |clusters: &[u32]| {
            let glyphs: Vec<Glyph> = clusters
                .iter()
                .map(|&cluster| Glyph {
                    run: 0,
                    id: 1,
                    cluster,
                    adv: 1.0,
                    dx: 0.0,
                    dy: 0.0,
                })
                .collect();
            let order = ClusterOrder::of(&glyphs);
            Piece {
                range: 0..12,
                level: 0,
                fonts: Vec::new(),
                glyphs,
                order,
                hyphen: None,
            }
        };
        // Left to right (a ligature at 4..6), right to left, and an order
        // the span cannot narrow.
        let ltr = piece(&[0, 1, 2, 4, 4, 6, 7, 9, 10, 11]);
        let rtl = piece(&[11, 10, 9, 7, 6, 4, 4, 2, 1, 0]);
        let mixed = piece(&[0, 2, 1, 4, 3, 5]);
        assert_eq!(ltr.order, ClusterOrder::Increasing);
        assert_eq!(rtl.order, ClusterOrder::Decreasing);
        assert_eq!(mixed.order, ClusterOrder::Mixed);
        for p in [&ltr, &rtl, &mixed] {
            for start in 0..=12 {
                for end in start..=12 {
                    let range = start..end;
                    let span = p.glyph_span(&range);
                    let inside: Vec<usize> = (0..p.glyphs.len())
                        .filter(|&i| range.contains(&(p.glyphs[i].cluster as usize)))
                        .collect();
                    // Every glyph of the range is in the span; outside the
                    // span there is none (for `Mixed`, the span is all).
                    assert!(inside.iter().all(|i| span.contains(i)), "{range:?}");
                    if p.order != ClusterOrder::Mixed {
                        assert_eq!(span.len(), inside.len(), "{range:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn capitalize() {
        assert_eq!(
            transform_text("hello world", TextTransform::Capitalize, None),
            "Hello World"
        );
        assert_eq!(
            transform_text("lo", TextTransform::Capitalize, Some('l')),
            "lo"
        );
        assert_eq!(
            transform_text("straße", TextTransform::Uppercase, None),
            "STRASSE"
        );
    }
}
