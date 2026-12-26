//! Itemization (bidi, script, font fallback) and shaping with HarfRust.

use std::ops::Range;

use harfrust::{Buffer, BufferFlags, Direction, Feature, Language, ShapeOptions, ShaperFont, Tag};

use crate::bidi::{BaseDirection, BidiLevels, visual_order};
use crate::context::FontContext;
use crate::font::{Font, FontMetrics, SmallCaps, TextStyle};
use crate::segment;

/// One shaped glyph. Positions are in pixels; `y_offset` grows downwards.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapedGlyph {
    /// Glyph id in the run's font.
    pub id: u32,
    /// Byte offset (in the shaped text) of the first character of this glyph's cluster.
    pub cluster: u32,
    /// Horizontal advance.
    pub x_advance: f32,
    /// Horizontal offset from the pen position.
    pub x_offset: f32,
    /// Vertical offset from the baseline (positive is down).
    pub y_offset: f32,
}

/// A run of glyphs sharing one font, script and direction.
///
/// Glyphs are stored in visual (left-to-right) order.
#[derive(Clone, Debug, PartialEq)]
pub struct ShapedRun {
    /// Font used for this run.
    pub font: Font,
    /// Font size in pixels.
    pub size: f32,
    /// Byte range of the source text covered by this run.
    pub range: Range<usize>,
    /// Bidi embedding level (odd is right-to-left).
    pub level: u8,
    /// ISO 15924 script tag.
    pub script: [u8; 4],
    /// Pen position of the run start within the line (visual, from the left edge).
    pub x: f32,
    /// Total advance of the run.
    pub advance: f32,
    /// The glyphs, in visual order.
    pub glyphs: Vec<ShapedGlyph>,
}

impl ShapedRun {
    /// Whether this run is right-to-left.
    pub fn is_rtl(&self) -> bool {
        self.level % 2 == 1
    }

    /// Glyph positions relative to the line origin (baseline at y = 0).
    pub fn positioned_glyphs(&self) -> impl Iterator<Item = (u32, f32, f32)> + '_ {
        let mut pen = self.x;
        self.glyphs.iter().map(move |g| {
            let pos = (g.id, pen + g.x_offset, g.y_offset);
            pen += g.x_advance;
            pos
        })
    }
}

/// Horizontal extent of one cluster, used for caret placement and hit testing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClusterExtent {
    /// Start byte offset.
    pub start: usize,
    /// End byte offset (exclusive).
    pub end: usize,
    /// Left edge.
    pub x0: f32,
    /// Right edge.
    pub x1: f32,
    /// Whether the cluster is right-to-left.
    pub rtl: bool,
}

/// A single shaped line of text.
#[derive(Clone, Debug, PartialEq)]
pub struct ShapedText {
    /// Runs in visual order.
    pub runs: Vec<ShapedRun>,
    /// Total advance width.
    pub width: f32,
    /// Max ascent of the fonts used (or of the primary font).
    pub ascent: f32,
    /// Max descent of the fonts used (positive).
    pub descent: f32,
    /// Max line gap.
    pub line_gap: f32,
    /// Length of the shaped text in bytes.
    pub text_len: usize,
    /// Clusters in visual order.
    pub clusters: Vec<ClusterExtent>,
    /// Whether the paragraph direction is right-to-left.
    pub rtl: bool,
}

impl ShapedText {
    /// `ascent + descent + line_gap`.
    pub fn line_height(&self) -> f32 {
        self.ascent + self.descent + self.line_gap
    }

    /// X position of the caret placed before the character at byte `offset`.
    pub fn caret_x(&self, offset: usize) -> f32 {
        if self.clusters.is_empty() {
            return if self.rtl { self.width } else { 0.0 };
        }
        for c in &self.clusters {
            if offset == c.start {
                return if c.rtl { c.x1 } else { c.x0 };
            }
            if offset > c.start && offset < c.end {
                // Inside a ligature: interpolate linearly.
                let t = (offset - c.start) as f32 / (c.end - c.start) as f32;
                return if c.rtl {
                    c.x1 - t * (c.x1 - c.x0)
                } else {
                    c.x0 + t * (c.x1 - c.x0)
                };
            }
        }
        // At (or past) the end: trailing edge of the logically last cluster.
        let last = self
            .clusters
            .iter()
            .max_by_key(|c| c.end)
            .expect("non-empty");
        if last.rtl { last.x0 } else { last.x1 }
    }

    /// [`ShapedText::caret_x`] of each of `offsets`, which ascend: one walk
    /// over the clusters for all of them.
    pub fn carets(&self, offsets: impl IntoIterator<Item = usize>) -> Vec<f32> {
        let mut clusters: Vec<_> = self.clusters.iter().collect();
        clusters.sort_by_key(|c| c.start);
        clusters.dedup_by_key(|c| c.start);
        let end = self.caret_x(usize::MAX);
        let mut at = 0;
        offsets
            .into_iter()
            .map(|offset| {
                while clusters.get(at + 1).is_some_and(|c| c.start <= offset) {
                    at += 1;
                }
                match clusters.get(at) {
                    Some(c) if offset == c.start || (offset > c.start && offset < c.end) => {
                        let t = (offset - c.start) as f32 / (c.end - c.start).max(1) as f32;
                        if c.rtl {
                            c.x1 - t * (c.x1 - c.x0)
                        } else {
                            c.x0 + t * (c.x1 - c.x0)
                        }
                    }
                    _ => end,
                }
            })
            .collect()
    }

    /// Byte offset of the caret position closest to `x`.
    pub fn hit_test(&self, x: f32) -> usize {
        if self.clusters.is_empty() {
            return 0;
        }
        let first = self.clusters.first().expect("non-empty");
        let last = self.clusters.last().expect("non-empty");
        if x <= first.x0 {
            return if first.rtl { first.end } else { first.start };
        }
        if x >= last.x1 {
            return if last.rtl { last.start } else { last.end };
        }
        for c in &self.clusters {
            if x >= c.x0 && x < c.x1 {
                let leading_half = (x - c.x0) < (c.x1 - c.x0) / 2.0;
                return match (c.rtl, leading_half) {
                    (false, true) | (true, false) => c.start,
                    _ => c.end,
                };
            }
        }
        self.text_len
    }

    /// Horizontal spans `(x0, x1)` covering the byte range `range`, merged where adjacent.
    pub fn selection_spans(&self, range: Range<usize>) -> Vec<(f32, f32)> {
        let mut spans: Vec<(f32, f32)> = Vec::new();
        if range.is_empty() {
            return spans;
        }
        for c in &self.clusters {
            if c.end <= range.start || c.start >= range.end {
                continue;
            }
            match spans.last_mut() {
                Some(last) if (last.1 - c.x0).abs() < 0.01 => last.1 = c.x1,
                _ => spans.push((c.x0, c.x1)),
            }
        }
        spans
    }
}

fn script_of(c: char) -> [u8; 4] {
    harfrust::unicode::script(c as u32).tag().to_be_bytes()
}

fn is_weak_script(s: [u8; 4]) -> bool {
    matches!(&s, b"Zyyy" | b"Zinh" | b"Zzzz")
}

fn keeps_previous_font(c: char) -> bool {
    c.is_control()
        || c.is_whitespace()
        || matches!(c, '\u{200B}'..='\u{200F}' | '\u{2060}'..='\u{2064}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}')
}

struct Item {
    range: Range<usize>,
    font: usize,
    script: [u8; 4],
    level: u8,
}

impl FontContext {
    /// Shapes a single line of text (newlines are shaped as ordinary characters).
    pub fn shape(&mut self, text: &str, style: &TextStyle) -> ShapedText {
        self.shape_with_direction(text, style, BaseDirection::Auto)
    }

    /// Shapes a single line with an explicit paragraph direction.
    ///
    /// Results are cached (see `ShapeCache`): layout shapes the same
    /// text with the same style in every pass (intrinsic sizes and line
    /// breaking, and again after each change elsewhere in the document).
    pub fn shape_with_direction(
        &mut self,
        text: &str,
        style: &TextStyle,
        base: BaseDirection,
    ) -> ShapedText {
        if let Some(shaped) = self.shape_by_words(text, style, base) {
            return shaped;
        }
        self.shape_at_once(text, style, base)
    }

    /// [`FontContext::shape_with_direction`] for a text that
    /// [`FontContext::shape_words`] declined.
    pub fn shape_at_once(
        &mut self,
        text: &str,
        style: &TextStyle,
        base: BaseDirection,
    ) -> ShapedText {
        let generation = self.generation();
        let hash = ShapeCache::hash(text, style, base);
        if let Some(hit) = self.shape_cache.get(generation, hash, text, style, base) {
            return hit;
        }
        let shaped = self.shape_uncached(text, style, base);
        self.shape_cache
            .insert(generation, hash, text, style, base, &shaped);
        shaped
    }

    /// Counts of [`FontContext::shape_with_direction`] calls answered from
    /// the cache and shaped, since the context was created.
    pub fn shape_counts(&self) -> (u64, u64) {
        (self.shape_cache.hits, self.shape_cache.misses)
    }

    /// The entries of the shaped-line and shaped-word caches and an
    /// estimate of their heap bytes (a diagnostic, see
    /// `RUSTOMIUM_MEM_STATS`; [`FontContext::word_cache_size`] is the
    /// shaped-word part).
    pub fn shape_cache_size(&self) -> (usize, usize) {
        let (lines, line_bytes) = self.shape_cache.size();
        let (words, word_bytes) = self.word_cache.size();
        (lines + words, line_bytes + word_bytes)
    }

    /// Empties the shaped-line and shaped-word caches (memory trims: the
    /// next layout shapes its text again).
    pub fn clear_shape_cache(&mut self) {
        self.shape_cache.clear();
        self.word_cache.clear();
    }

    /// The entries of the shaped-word cache and an estimate of their heap
    /// bytes (a diagnostic, see `RUSTOMIUM_MEM_STATS`).
    pub fn word_cache_size(&self) -> (usize, usize) {
        self.word_cache.size()
    }

    /// Shapes `text` a word at a time from the shaped-word cache, as a
    /// [`ShapedText`] (see [`FontContext::shape_words`]).
    pub(crate) fn shape_by_words(
        &mut self,
        text: &str,
        style: &TextStyle,
        base: BaseDirection,
    ) -> Option<ShapedText> {
        let mut glyphs: Vec<ShapedGlyph> = Vec::new();
        let mut advance = 0.0;
        let font = self.shape_words(text, style, base, &mut |word, at| {
            if glyphs.is_empty() {
                glyphs.reserve_exact(text.len());
            }
            for g in word {
                advance += g.x_advance;
                glyphs.push(ShapedGlyph {
                    cluster: g.cluster + at as u32,
                    ..*g
                });
            }
        })?;
        let metrics = font.metrics(style.size);
        let run = ShapedRun {
            font,
            size: style.size,
            range: 0..text.len(),
            level: 0,
            script: *b"Latn",
            x: 0.0,
            advance,
            glyphs,
        };
        let mut clusters = Vec::with_capacity(run.glyphs.len());
        collect_clusters(&run, &mut clusters);
        Some(ShapedText {
            runs: vec![run],
            width: advance,
            ascent: metrics.ascent,
            descent: metrics.descent,
            line_gap: metrics.line_gap,
            text_len: text.len(),
            clusters,
            rtl: false,
        })
    }

    /// Shapes `text` a word at a time from the shaped-word cache (see
    /// the `words` module), when that gives what shaping it at once would:
    /// left-to-right plain Latin text (`words::plain_text`) whose
    /// primary font covers it and involves the space glyph in no
    /// substitution or positioning. `push` gets the glyphs of each word, in
    /// order, with the word's offset in `text` (to be added to their
    /// clusters); all are of the font returned. `None`: shape it at once
    /// ([`FontContext::shape_at_once`]) and drop the glyphs pushed.
    pub fn shape_words(
        &mut self,
        text: &str,
        style: &TextStyle,
        base: BaseDirection,
        push: &mut dyn FnMut(&[ShapedGlyph], usize),
    ) -> Option<Font> {
        if base == BaseDirection::Rtl
            || text.is_empty()
            || style.small_caps != SmallCaps::None
            || !crate::words::plain_text(text)
        {
            return None;
        }
        let generation = self.generation();
        let hash = ShapeCache::hash("", style, BaseDirection::Ltr);
        let font = match self.word_cache.font_for(generation, hash, style) {
            Some(font) => font?,
            None => {
                let primary = self.resolve(style).into_iter().next();
                let font = primary
                    .filter(|p| p.0.unicode_range.is_none() && p.space_is_inert())
                    .map(|p| self.varied(&p, style));
                self.word_cache.set_font(hash, style, font.clone());
                font?
            }
        };
        // (The run-at-once path takes the first font of the stack covering
        // the first character; later characters it does not cover come
        // out as glyph 0 below, and spaces stay in the font before them.)
        if !font.covers(text.chars().next()?) {
            return None;
        }
        let index = self.word_cache.style_index(generation, hash, style);
        let features: Vec<Feature> = style
            .features
            .iter()
            .map(|f| Feature::new(Tag::new(&f.tag), f.value, ..))
            .collect();
        let language = style.language.as_deref().and_then(Language::new);
        let mut shaped_any = false;
        for range in crate::words::words(text) {
            let word = &text[range.clone()];
            let keep = word.len() <= crate::words::MAX_WORD;
            if keep && let Some(cached) = self.word_cache.get(index, word) {
                push(cached?, range.start);
                continue;
            }
            shaped_any = true;
            let item = Item {
                range: 0..word.len(),
                font: 0,
                script: *b"Latn",
                level: 0,
            };
            let run = shape_item(word, &item, &font, style.size, &features, language.clone());
            let covered = run.glyphs.iter().all(|g| g.id != 0);
            if keep {
                self.word_cache.insert(
                    index,
                    word,
                    covered.then(|| run.glyphs.clone().into_boxed_slice()),
                );
            }
            if !covered {
                return None;
            }
            push(&run.glyphs, range.start);
        }
        if shaped_any {
            self.shape_cache.misses += 1;
        } else {
            self.shape_cache.hits += 1;
        }
        Some(font)
    }

    pub(crate) fn shape_uncached(
        &mut self,
        text: &str,
        style: &TextStyle,
        base: BaseDirection,
    ) -> ShapedText {
        let stack = self.resolve(style);
        let primary = self.varied(&stack[0], style).metrics(style.size);
        let bidi = BidiLevels::new(text, base);
        if text.is_empty() {
            return empty_text(primary, bidi.is_rtl());
        }

        // Resolve scripts: weak characters take the script of the preceding
        // strong character (or the following one at the start of the text).
        let chars: Vec<(usize, char)> = text.char_indices().collect();
        let mut scripts: Vec<[u8; 4]> = chars.iter().map(|&(_, c)| script_of(c)).collect();
        let mut last_strong: Option<[u8; 4]> = None;
        for s in &mut scripts {
            if is_weak_script(*s) {
                if let Some(prev) = last_strong {
                    *s = prev;
                }
            } else {
                last_strong = Some(*s);
            }
        }
        let first_strong = scripts.iter().copied().find(|s| !is_weak_script(*s));
        for s in &mut scripts {
            if is_weak_script(*s) {
                *s = first_strong.unwrap_or(*b"Latn");
            }
        }

        // Font selection per character, with fallback.
        let mut fonts: Vec<Font> = stack.clone();
        let mut font_of: Vec<usize> = Vec::with_capacity(chars.len());
        let mut current: Option<usize> = None;
        for (i, &(_, c)) in chars.iter().enumerate() {
            // Spaces, controls, joiners and combining marks stay in the current font
            // so that clusters and runs are not split needlessly.
            let is_mark = harfrust::unicode::script(c as u32).tag() == Tag::new(b"Zinh");
            if let Some(cur) = current
                && (keeps_previous_font(c) || is_mark)
            {
                font_of.push(cur);
                continue;
            }
            let idx = if let Some(idx) = stack.iter().position(|f| f.covers(c)) {
                idx
            } else {
                // A font already chosen for this text keeps runs together.
                let found = match fonts[stack.len()..].iter().position(|f| f.covers(c)) {
                    Some(i) => Some(fonts[stack.len() + i].clone()),
                    None => {
                        let language = style.language.as_deref();
                        let found = self.fallback_for_char(c, scripts[i], language, style);
                        if self.hides_fallbacks(style) {
                            found.map(|f| self.unseen(&f))
                        } else {
                            found
                        }
                    }
                };
                match found {
                    Some(f) => match fonts.iter().position(|g| *g == f) {
                        Some(idx) => idx,
                        None => {
                            fonts.push(f);
                            fonts.len() - 1
                        }
                    },
                    None => current.unwrap_or(0),
                }
            };
            current = Some(idx);
            font_of.push(idx);
        }

        // Itemize: break on font, script or bidi level change.
        let mut items: Vec<Item> = Vec::new();
        for (i, &(offset, c)) in chars.iter().enumerate() {
            let end = offset + c.len_utf8();
            let level = bidi.levels[offset];
            match items.last_mut() {
                Some(item)
                    if item.font == font_of[i]
                        && item.script == scripts[i]
                        && item.level == level =>
                {
                    item.range.end = end;
                }
                _ => items.push(Item {
                    range: offset..end,
                    font: font_of[i],
                    script: scripts[i],
                    level,
                }),
            }
        }

        let features: Vec<Feature> = style
            .features
            .iter()
            .map(|f| Feature::new(Tag::new(&f.tag), f.value, ..))
            .collect();
        let language = style.language.as_deref().and_then(Language::new);

        // The faces at the style's variation settings (itemized by their
        // default instances, so that fallback keeps runs together).
        let fonts: Vec<Font> = fonts.iter().map(|f| self.varied(f, style)).collect();
        let mut runs: Vec<ShapedRun> = Vec::with_capacity(items.len());
        // The text with lowercase letters uppercased, for synthesized
        // small caps (built on first use).
        let mut upper: Option<(String, Vec<bool>)> = None;
        for item in &items {
            let font = &fonts[item.font];
            if !synthesizes_small_caps(font, style.small_caps) {
                runs.push(shape_item(
                    text,
                    item,
                    font,
                    style.size,
                    &features,
                    language.clone(),
                ));
                continue;
            }
            let (upper, small_at) =
                &*upper.get_or_insert_with(|| small_caps_plan(text, style.small_caps));
            // Pieces of the item by whether their letters are drawn small.
            let mut piece: Option<(usize, bool)> = None;
            let flush = |runs: &mut Vec<ShapedRun>, start: usize, end: usize, small: bool| {
                let sub = Item {
                    range: start..end,
                    font: item.font,
                    script: item.script,
                    level: item.level,
                };
                let size = if small {
                    style.size * SMALL_CAPS_SCALE
                } else {
                    style.size
                };
                let mut run = shape_item(upper, &sub, font, size, &features, language.clone());
                // A letter uppercased to several (`ﬃ` → `FFI`) is one
                // cluster of the source text.
                for g in &mut run.glyphs {
                    let mut c = g.cluster as usize;
                    while !text.is_char_boundary(c) {
                        c -= 1;
                    }
                    g.cluster = c as u32;
                }
                runs.push(run);
            };
            for (o, _) in text[item.range.clone()].char_indices() {
                let at = item.range.start + o;
                let small = small_at[at];
                match piece {
                    Some((start, s)) if s != small => {
                        flush(&mut runs, start, at, s);
                        piece = Some((at, small));
                    }
                    None => piece = Some((at, small)),
                    _ => {}
                }
            }
            if let Some((start, s)) = piece {
                flush(&mut runs, start, item.range.end, s);
            }
        }

        // Visual order of runs and pen positions.
        let levels: Vec<u8> = runs.iter().map(|r| r.level).collect();
        let order = visual_order(&levels);
        let mut ordered: Vec<ShapedRun> = Vec::with_capacity(runs.len());
        let mut taken: Vec<Option<ShapedRun>> = runs.drain(..).map(Some).collect();
        for idx in order {
            if let Some(run) = taken[idx].take() {
                ordered.push(run);
            }
        }
        let mut x = 0.0;
        let (mut ascent, mut descent, mut line_gap) =
            (primary.ascent, primary.descent, primary.line_gap);
        let mut clusters = Vec::new();
        for run in &mut ordered {
            run.x = x;
            let m = run.font.metrics(run.size);
            ascent = ascent.max(m.ascent);
            descent = descent.max(m.descent);
            line_gap = line_gap.max(m.line_gap);
            collect_clusters(run, &mut clusters);
            x += run.advance;
        }
        ShapedText {
            runs: ordered,
            width: x,
            ascent,
            descent,
            line_gap,
            text_len: text.len(),
            clusters,
            rtl: bidi.is_rtl(),
        }
    }

    /// Shapes `text`, truncating it with an ellipsis (`…`) if it is wider than `max_width`.
    pub fn shape_truncated(&mut self, text: &str, style: &TextStyle, max_width: f32) -> ShapedText {
        let full = self.shape(text, style);
        if full.width <= max_width {
            return full;
        }
        let ellipsis = self.shape("\u{2026}", style);
        let budget = max_width - ellipsis.width;
        let mut best = 0;
        for boundary in segment::grapheme_boundaries(text) {
            if boundary == 0 {
                continue;
            }
            let prefix_width: f32 = full
                .clusters
                .iter()
                .filter(|c| c.end <= boundary)
                .map(|c| c.x1 - c.x0)
                .sum();
            if prefix_width <= budget {
                best = boundary;
            } else {
                break;
            }
        }
        let mut truncated = text[..best].trim_end().to_owned();
        truncated.push('\u{2026}');
        self.shape(&truncated, style)
    }

    /// Metrics of the primary font of `style`.
    pub fn metrics(&mut self, style: &TextStyle) -> FontMetrics {
        let primary = self.resolve(style).swap_remove(0);
        self.varied(&primary, style).metrics(style.size)
    }
}

/// Shaped lines by text, style and direction: shaping is a pure function
/// of those and of the available fonts (the cache is dropped when
/// [`FontContext::generation`] changes). Two generations of entries are
/// kept, so that what each layout pass shapes stays while older text
/// goes.
#[derive(Debug, Default)]
pub(crate) struct ShapeCache {
    generation: u64,
    current: std::collections::HashMap<u64, Vec<CachedShape>, BuildHash>,
    previous: std::collections::HashMap<u64, Vec<CachedShape>, BuildHash>,
    /// Estimated heap bytes of the entries in `current` (see
    /// [`CachedShape::heap_bytes`]).
    bytes: usize,
    entries: usize,
    hits: u64,
    misses: u64,
}

type BuildHash = std::hash::BuildHasherDefault<FxHasher>;

#[derive(Debug)]
struct CachedShape {
    text: Box<str>,
    style: TextStyle,
    base: BaseDirection,
    shaped: ShapedText,
}

impl CachedShape {
    fn heap_bytes(&self) -> usize {
        let style = self.style.families.capacity() * size_of::<crate::FontFamily>()
            + self.style.features.capacity() * size_of::<crate::FontFeature>()
            + self.style.variations.capacity() * size_of::<crate::FontVariation>()
            + self.style.language.as_ref().map_or(0, String::capacity);
        let runs = self.shaped.runs.capacity() * size_of::<ShapedRun>()
            + self
                .shaped
                .runs
                .iter()
                .map(|r| r.glyphs.capacity() * size_of::<ShapedGlyph>())
                .sum::<usize>();
        self.text.len()
            + style
            + runs
            + self.shaped.clusters.capacity() * size_of::<ClusterExtent>()
    }
}

/// Entries and estimated heap bytes in a generation before it becomes the
/// previous one: the cache holds at most twice that. An entry costs far
/// more than its text (glyphs, clusters, runs, the style: about 1 KiB for
/// a short table cell), so the budget is on the estimate, not on the text.
const SHAPE_CACHE_ENTRIES: usize = 8192;
const SHAPE_CACHE_BYTES: usize = 3 << 20;

impl ShapeCache {
    fn hash(text: &str, style: &TextStyle, base: BaseDirection) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = FxHasher::default();
        text.hash(&mut h);
        style.families.hash(&mut h);
        style.size.to_bits().hash(&mut h);
        style.weight.0.to_bits().hash(&mut h);
        style.italic.hash(&mut h);
        style.language.hash(&mut h);
        style.features.hash(&mut h);
        for v in &style.variations {
            v.tag.hash(&mut h);
            v.value.to_bits().hash(&mut h);
        }
        style.optical_sizing.hash(&mut h);
        style.optical_size.map(f32::to_bits).hash(&mut h);
        style.synthesize_bold.hash(&mut h);
        style.synthesize_italic.hash(&mut h);
        style.small_caps.hash(&mut h);
        (base as u8).hash(&mut h);
        h.finish()
    }

    fn clear(&mut self) {
        self.current = Default::default();
        self.previous = Default::default();
        self.bytes = 0;
        self.entries = 0;
    }

    /// Entries and estimated heap bytes of both generations.
    fn size(&self) -> (usize, usize) {
        let mut entries = 0;
        let mut bytes = 0;
        for map in [&self.current, &self.previous] {
            bytes += map.capacity() * (size_of::<u64>() + size_of::<Vec<CachedShape>>() + 1);
            for list in map.values() {
                entries += list.len();
                bytes += list.capacity() * size_of::<CachedShape>();
                bytes += list.iter().map(CachedShape::heap_bytes).sum::<usize>();
            }
        }
        (entries, bytes)
    }

    fn reset_if_stale(&mut self, generation: u64) {
        if self.generation != generation {
            self.current.clear();
            self.previous.clear();
            self.bytes = 0;
            self.entries = 0;
            self.generation = generation;
        }
    }

    fn get(
        &mut self,
        generation: u64,
        hash: u64,
        text: &str,
        style: &TextStyle,
        base: BaseDirection,
    ) -> Option<ShapedText> {
        self.reset_if_stale(generation);
        let same = |c: &CachedShape| &*c.text == text && c.base == base && c.style == *style;
        if let Some(c) = self
            .current
            .get(&hash)
            .and_then(|v| v.iter().find(|c| same(c)))
        {
            self.hits += 1;
            return Some(c.shaped.clone());
        }
        // From the previous generation: brought into the current one.
        let list = self.previous.get_mut(&hash)?;
        let i = list.iter().position(same)?;
        let c = list.swap_remove(i);
        let shaped = c.shaped.clone();
        self.add(hash, c);
        self.hits += 1;
        Some(shaped)
    }

    fn insert(
        &mut self,
        generation: u64,
        hash: u64,
        text: &str,
        style: &TextStyle,
        base: BaseDirection,
        shaped: &ShapedText,
    ) {
        self.reset_if_stale(generation);
        self.misses += 1;
        self.add(
            hash,
            CachedShape {
                text: text.into(),
                style: style.clone(),
                base,
                shaped: shaped.clone(),
            },
        );
    }

    fn add(&mut self, hash: u64, c: CachedShape) {
        if self.entries >= SHAPE_CACHE_ENTRIES || self.bytes >= SHAPE_CACHE_BYTES {
            // The oldest generation's table becomes the new current one:
            // emptied, it keeps its capacity, so a page with many distinct
            // texts (a big table) does not grow a table from nothing (and
            // rehash it a dozen times) every generation.
            let mut oldest = std::mem::take(&mut self.previous);
            oldest.clear();
            self.previous = std::mem::replace(&mut self.current, oldest);
            self.entries = 0;
            self.bytes = 0;
        }
        self.entries += 1;
        self.bytes += size_of::<CachedShape>() + c.heap_bytes();
        // (Most hashes have one entry: a list sized for one, not four.)
        self.current
            .entry(hash)
            .or_insert_with(|| Vec::with_capacity(1))
            .push(c);
    }
}

/// FxHash (rustc's): fast for short keys.
#[derive(Default, Clone, Copy)]
pub(crate) struct FxHasher(u64);

impl std::hash::Hasher for FxHasher {
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rest) = bytes.as_chunks::<8>();
        for c in chunks {
            self.write_u64(u64::from_le_bytes(*c));
        }
        for &b in rest {
            self.write_u64(u64::from(b));
        }
    }

    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }

    fn write_u8(&mut self, i: u8) {
        self.write_u64(u64::from(i));
    }

    fn write_u32(&mut self, i: u32) {
        self.write_u64(u64::from(i));
    }

    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

/// The size of synthesized small capitals, relative to the font size.
const SMALL_CAPS_SCALE: f32 = 0.7;

/// Whether small caps are synthesized for `font`: requested, and the face
/// has no small-cap glyphs of its own.
fn synthesizes_small_caps(font: &Font, mode: SmallCaps) -> bool {
    match mode {
        SmallCaps::None => false,
        SmallCaps::Lowercase => !font.has_substitution(b"smcp"),
        SmallCaps::All => !(font.has_substitution(b"smcp") && font.has_substitution(b"c2sc")),
    }
}

fn is_mark(c: char) -> bool {
    harfrust::unicode::script(c as u32).tag() == Tag::new(b"Zinh")
}

/// The uppercase letters drawn for `c` in synthesized small caps: letters
/// with the same UTF-8 length (offsets stay valid: `ß` → `SS`, `ﬃ` →
/// `FFI`). A lowercase letter whose capital needs a combining mark (`ǰ`)
/// is drawn as it is.
fn small_cap_of(c: char) -> Option<impl Iterator<Item = char>> {
    if !c.is_lowercase() {
        return None;
    }
    let up = c.to_uppercase();
    let len: usize = up.clone().map(char::len_utf8).sum();
    (len == c.len_utf8() && !up.clone().eq(std::iter::once(c)) && !up.clone().any(is_mark))
        .then_some(up)
}

/// Synthesized small caps for `text`: the text with the letters drawn
/// small uppercased, and whether the character at each byte offset is
/// drawn small. A base letter and its combining marks are one unit,
/// decided by their composition (`a` + grave like `à`, `j` + caron like
/// `ǰ`).
fn small_caps_plan(text: &str, mode: SmallCaps) -> (String, Vec<bool>) {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut out = String::with_capacity(text.len());
    let mut small = vec![false; text.len()];
    let mut i = 0;
    while i < chars.len() {
        let (_, c) = chars[i];
        let mut composed = c;
        let mut j = i + 1;
        while j < chars.len() && is_mark(chars[j].1) {
            if let Some(x) = harfrust::unicode::compose(composed as u32, chars[j].1 as u32)
                .and_then(char::from_u32)
            {
                composed = x;
            }
            j += 1;
        }
        let is_small =
            small_cap_of(composed).is_some() || (mode == SmallCaps::All && composed.is_uppercase());
        match small_cap_of(c).filter(|_| is_small) {
            Some(up) => out.extend(up),
            None => out.push(c),
        }
        for &(o, m) in &chars[i..j] {
            if o != chars[i].0 {
                out.push(m);
            }
            small[o] = is_small;
        }
        i = j;
    }
    (out, small)
}

fn empty_text(m: FontMetrics, rtl: bool) -> ShapedText {
    ShapedText {
        runs: Vec::new(),
        width: 0.0,
        ascent: m.ascent,
        descent: m.descent,
        line_gap: m.line_gap,
        text_len: 0,
        clusters: Vec::new(),
        rtl,
    }
}

fn shape_item(
    text: &str,
    item: &Item,
    font: &Font,
    size: f32,
    features: &[Feature],
    language: Option<Language>,
) -> ShapedRun {
    // A web face's `font-feature-settings` descriptor comes first: the
    // text's own settings override it.
    let merged: Vec<Feature>;
    let features = if font.face_features().is_empty() {
        features
    } else {
        merged = font
            .face_features()
            .iter()
            .map(|f| Feature::new(Tag::new(&f.tag), f.value, ..))
            .chain(features.iter().copied())
            .collect();
        &merged
    };
    // CJK text is kerned only when asked for, and then with proportional
    // widths (`palt`): its `kern` data assumes them (CSS Fonts 4 §6.4).
    let cjk: Vec<Feature>;
    let features = if matches!(
        &item.script,
        b"Hani" | b"Hira" | b"Kana" | b"Hang" | b"Bopo"
    ) {
        let value = |tag: &[u8; 4]| {
            features
                .iter()
                .rev()
                .find(|f| f.tag == Tag::new(tag))
                .map(|f| f.value)
        };
        let extra = match value(b"kern") {
            None => Some(Feature::new(Tag::new(b"kern"), 0, ..)),
            Some(v) if v != 0 && value(b"palt").is_none() => {
                Some(Feature::new(Tag::new(b"palt"), 1, ..))
            }
            _ => None,
        };
        match extra {
            Some(f) => {
                cjk = std::iter::once(f).chain(features.iter().copied()).collect();
                &cjk
            }
            None => features,
        }
    } else {
        features
    };
    let mut buffer = Buffer::new();
    for (i, c) in text[item.range.clone()].char_indices() {
        buffer.push(c as u32, (item.range.start + i) as u32);
    }
    buffer.set_pre_context(&text[..item.range.start]);
    buffer.set_post_context(&text[item.range.end..]);
    let rtl = item.level % 2 == 1;
    buffer.set_direction(if rtl {
        Direction::RightToLeft
    } else {
        Direction::LeftToRight
    });
    let script = harfrust::Script::from_iso15924_tag(Tag::new(&item.script));
    buffer.set_script(script);
    let plan = font.shape_plan(
        if rtl {
            Direction::RightToLeft
        } else {
            Direction::LeftToRight
        },
        script,
        language.as_ref(),
        features,
    );
    buffer.set_language(language);
    let mut flags = BufferFlags::empty();
    if item.range.start == 0 {
        flags |= BufferFlags::BEGINNING_OF_TEXT;
    }
    if item.range.end == text.len() {
        flags |= BufferFlags::END_OF_TEXT;
    }
    buffer.set_flags(flags);

    let shaper = ShaperFont::new(font.shaper());
    let scale = size / f32::from(font.units_per_em().max(1));
    let mut glyphs = Vec::new();
    let mut advance = 0.0;
    let options = ShapeOptions::new().features(features).plan(Some(&plan));
    if harfrust::shape(&shaper, &mut buffer, options).is_ok() {
        for (info, pos) in buffer.glyph_infos().iter().zip(buffer.glyph_positions()) {
            let g = ShapedGlyph {
                id: info.glyph_id,
                cluster: info.cluster,
                x_advance: pos.x_advance as f32 * scale,
                x_offset: pos.x_offset as f32 * scale,
                y_offset: -(pos.y_offset as f32) * scale,
            };
            advance += g.x_advance;
            glyphs.push(g);
        }
    }
    ShapedRun {
        font: font.clone(),
        size,
        range: item.range.clone(),
        level: item.level,
        script: item.script,
        x: 0.0,
        advance,
        glyphs,
    }
}

/// Appends the clusters of `run` (positioned at `run.x`) in visual order.
fn collect_clusters(run: &ShapedRun, out: &mut Vec<ClusterExtent>) {
    let rtl = run.is_rtl();
    // Clusters in logical order (left-to-right runs, as a rule): each
    // ends where the next one starts.
    if run.glyphs.is_sorted_by_key(|g| g.cluster) {
        let first_new = out.len();
        out.reserve(run.glyphs.len());
        let mut pen = run.x;
        for g in &run.glyphs {
            let start = g.cluster as usize;
            let in_run = out.len() > first_new;
            match out.last_mut() {
                Some(last) if in_run && last.start == start => {
                    last.x1 = pen + g.x_advance;
                }
                last => {
                    if in_run && let Some(last) = last {
                        last.end = start;
                    }
                    out.push(ClusterExtent {
                        start,
                        end: run.range.end,
                        x0: pen,
                        x1: pen + g.x_advance,
                        rtl,
                    });
                }
            }
            pen += g.x_advance;
        }
        return;
    }
    // Distinct cluster starts in logical order, to find each cluster's end.
    let mut starts: Vec<usize> = run.glyphs.iter().map(|g| g.cluster as usize).collect();
    starts.sort_unstable();
    starts.dedup();
    let end_of = |start: usize| -> usize {
        match starts.binary_search(&start) {
            Ok(i) => starts.get(i + 1).copied().unwrap_or(run.range.end),
            Err(_) => run.range.end,
        }
    };
    let mut pen = run.x;
    let first_new = out.len();
    for g in &run.glyphs {
        let start = g.cluster as usize;
        let in_run = out.len() > first_new;
        match out.last_mut() {
            Some(last) if in_run && last.start == start => {
                last.x1 = pen + g.x_advance;
            }
            _ => out.push(ClusterExtent {
                start,
                end: end_of(start),
                x0: pen,
                x1: pen + g.x_advance,
                rtl,
            }),
        }
        pen += g.x_advance;
    }
}
