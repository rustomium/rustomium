//! WebVTT parser (<https://w3c.github.io/webvtt/>): the file parsing
//! algorithm (signature, header, cue/NOTE/STYLE/REGION blocks, cue timings
//! and settings, region settings) and the cue text parsing rules (a small
//! node tree plus a plain-text flattening for simple rendering).
//!
//! Every input is accepted except one whose signature is wrong
//! ([`VttError::NotWebVtt`]); everything else is recovered the way the spec
//! says. Work is bounded: at most [`MAX_INPUT_BYTES`] of input are read, at
//! most [`MAX_CUES`] cues are kept, cue-text elements nest at most
//! [`MAX_CUE_DEPTH`] deep, and every step is linear in the input.

use std::collections::HashSet;
use std::fmt;

/// Bytes of input processed; anything after this is ignored.
pub const MAX_INPUT_BYTES: usize = 16 << 20;
/// Cues kept per file; parsing stops once this many have been collected.
pub const MAX_CUES: usize = 100_000;
/// REGION blocks kept per file (later ones are dropped).
pub const MAX_REGIONS: usize = 1_000;
/// STYLE blocks kept per file (later ones are dropped).
pub const MAX_STYLES: usize = 1_000;
/// Maximum nesting depth of cue-text elements; deeper start tags are ignored.
pub const MAX_CUE_DEPTH: usize = 64;

/// A cue's `vertical` setting (writing direction).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vertical {
    /// `vertical:rl`: vertical, lines growing leftwards.
    Rl,
    /// `vertical:lr`: vertical, lines growing rightwards.
    Lr,
}

/// A cue's `line` setting value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LinePosition {
    /// A line number (snap-to-lines; may be negative, counts from the end).
    Lines(f64),
    /// A percentage of the video (0..=100), snap-to-lines off.
    Percent(f64),
}

/// Line alignment from the `line:…,<align>` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LineAlign {
    /// `start` (the default).
    #[default]
    Start,
    /// `center`.
    Center,
    /// `end`.
    End,
}

/// Position alignment from the `position:…,<align>` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PositionAlign {
    /// No alignment given (derived from the text alignment).
    #[default]
    Auto,
    /// `line-left`.
    LineLeft,
    /// `center`.
    Center,
    /// `line-right`.
    LineRight,
}

/// Text alignment from the `align` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextAlign {
    /// `start`.
    Start,
    /// `center` (the default).
    #[default]
    Center,
    /// `end`.
    End,
    /// `left`.
    Left,
    /// `right`.
    Right,
}

/// The settings of one cue (the text after the end timestamp).
#[derive(Debug, Clone, PartialEq)]
pub struct CueSettings {
    /// Writing direction; `None` is horizontal.
    pub vertical: Option<Vertical>,
    /// Line position; `None` is `auto`.
    pub line: Option<LinePosition>,
    /// Line alignment.
    pub line_align: LineAlign,
    /// Position as a percentage (0..=100); `None` is `auto`.
    pub position: Option<f64>,
    /// Position alignment.
    pub position_align: PositionAlign,
    /// Size as a percentage, 0..=100 (default 100).
    pub size: f64,
    /// Text alignment.
    pub align: TextAlign,
    /// Identifier of the region the cue belongs to. Only set when a REGION
    /// block with that id precedes the cue, and cleared (as the spec says)
    /// when the cue is vertical, has a line position or a size other than 100.
    pub region: Option<String>,
}

impl Default for CueSettings {
    fn default() -> Self {
        Self {
            vertical: None,
            line: None,
            line_align: LineAlign::Start,
            position: None,
            position_align: PositionAlign::Auto,
            size: 100.0,
            align: TextAlign::Center,
            region: None,
        }
    }
}

/// One cue.
#[derive(Debug, Clone, PartialEq)]
pub struct Cue {
    /// Identifier (the line before the timings; empty if none).
    pub id: String,
    /// Start time in seconds (finite, non-negative).
    pub start: f64,
    /// End time in seconds (finite, non-negative). The parser keeps cues
    /// whose end is not after their start, as the spec does.
    pub end: f64,
    /// Cue settings.
    pub settings: CueSettings,
    /// Raw cue text (lines joined by `\n`); see [`parse_cue_text`].
    pub text: String,
}

impl Cue {
    /// The cue text as plain display text ([`cue_plain_text`]).
    pub fn plain_text(&self) -> String {
        cue_plain_text(&self.text)
    }
}

/// A region defined by a REGION block.
#[derive(Debug, Clone, PartialEq)]
pub struct Region {
    /// Region identifier (`id:`), possibly empty.
    pub id: String,
    /// Width as a percentage (default 100).
    pub width: f64,
    /// Number of lines (default 3).
    pub lines: u32,
    /// Region anchor point in percent (default (0, 100)).
    pub region_anchor: (f64, f64),
    /// Viewport anchor point in percent (default (0, 100)).
    pub viewport_anchor: (f64, f64),
    /// `scroll:up`.
    pub scroll_up: bool,
}

impl Default for Region {
    fn default() -> Self {
        Self {
            id: String::new(),
            width: 100.0,
            lines: 3,
            region_anchor: (0.0, 100.0),
            viewport_anchor: (0.0, 100.0),
            scroll_up: false,
        }
    }
}

/// A parsed WebVTT file.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct VttFile {
    /// Cues in file order.
    pub cues: Vec<Cue>,
    /// Regions in file order.
    pub regions: Vec<Region>,
    /// Raw CSS text of STYLE blocks (not parsed here).
    pub styles: Vec<String>,
}

/// Why an input is not a WebVTT file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VttError {
    /// The signature (`WEBVTT` followed by space, tab, newline or the end)
    /// is missing.
    NotWebVtt,
}

impl fmt::Display for VttError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VttError::NotWebVtt => f.write_str("not a WebVTT file"),
        }
    }
}

impl std::error::Error for VttError {}

/// Parses a WebVTT file. The bytes are decoded as UTF-8 with replacement
/// (a leading BOM is dropped), NUL becomes U+FFFD and CRLF/CR become LF.
pub fn parse(input: &[u8]) -> Result<VttFile, VttError> {
    let text = preprocess(input);
    let b = text.as_bytes();
    if !text.starts_with("WEBVTT") || (b.len() > 6 && !matches!(b[6], b' ' | b'\t' | b'\n')) {
        return Err(VttError::NotWebVtt);
    }
    let mut p = Parser {
        s: &text,
        pos: 0,
        seen_cue: false,
        region_ids: HashSet::new(),
    };
    let mut file = VttFile::default();
    // The signature line (anything after "WEBVTT" is ignored).
    let (_, eof) = p.collect_line();
    if eof {
        return Ok(file);
    }
    // The header block, if any, is ignored.
    if p.pos < b.len() {
        if b[p.pos] == b'\n' {
            p.pos += 1;
        } else {
            p.collect_block(true);
        }
    }
    p.skip_newlines();
    while p.pos < b.len() {
        match p.collect_block(false) {
            Block::Cue(cue) => {
                file.cues.push(cue);
                if file.cues.len() >= MAX_CUES {
                    break;
                }
            }
            Block::Style(css) => {
                if file.styles.len() < MAX_STYLES {
                    file.styles.push(css);
                }
            }
            Block::Region(region) => {
                if file.regions.len() < MAX_REGIONS {
                    p.region_ids.insert(region.id.clone());
                    file.regions.push(region);
                }
            }
            Block::Nothing => {}
        }
        p.skip_newlines();
    }
    Ok(file)
}

/// Parses a timestamp (`mm:ss.ttt` or `hh:mm:ss.ttt`, hours any number of
/// digits) occupying the whole string, in seconds.
pub fn parse_timestamp(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    let mut p = 0;
    let t = collect_timestamp(b, &mut p)?;
    (p == b.len()).then_some(t)
}

fn preprocess(input: &[u8]) -> String {
    let input = &input[..input.len().min(MAX_INPUT_BYTES)];
    let decoded = String::from_utf8_lossy(input);
    let d = decoded.strip_prefix('\u{FEFF}').unwrap_or(&decoded);
    let mut out = String::with_capacity(d.len());
    let mut chars = d.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\0' => out.push('\u{FFFD}'),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            c => out.push(c),
        }
    }
    out
}

enum Block {
    Cue(Cue),
    Style(String),
    Region(Region),
    Nothing,
}

struct Parser<'a> {
    s: &'a str,
    pos: usize,
    /// Set once any cue has been created; STYLE and REGION blocks after
    /// that are not recognised.
    seen_cue: bool,
    region_ids: HashSet<String>,
}

impl<'a> Parser<'a> {
    /// Collects up to the next LF and steps over it. Returns the line and
    /// whether the end of input was reached instead of an LF.
    fn collect_line(&mut self) -> (&'a str, bool) {
        let rest = &self.s[self.pos..];
        match rest.find('\n') {
            Some(i) => {
                self.pos += i + 1;
                (&rest[..i], false)
            }
            None => {
                self.pos = self.s.len();
                (rest, true)
            }
        }
    }

    fn skip_newlines(&mut self) {
        let b = self.s.as_bytes();
        while self.pos < b.len() && b[self.pos] == b'\n' {
            self.pos += 1;
        }
    }

    /// "Collect a WebVTT block".
    fn collect_block(&mut self, in_header: bool) -> Block {
        let mut line_count = 0u32;
        let mut previous = self.pos;
        let mut buffer = String::new();
        let mut seen_arrow = false;
        let mut cue: Option<Cue> = None;
        let mut style = false;
        let mut region = false;
        loop {
            let (line, eof) = self.collect_line();
            line_count = line_count.saturating_add(1);
            if line.contains("-->") {
                if !in_header && (line_count == 1 || (line_count == 2 && !seen_arrow)) {
                    seen_arrow = true;
                    previous = self.pos;
                    cue = parse_timings(line, &self.region_ids).map(|(start, end, settings)| {
                        self.seen_cue = true;
                        Cue {
                            id: std::mem::take(&mut buffer),
                            start,
                            end,
                            settings,
                            text: String::new(),
                        }
                    });
                } else {
                    self.pos = previous;
                    break;
                }
            } else if line.is_empty() {
                break;
            } else {
                if !in_header && line_count == 2 && !self.seen_cue {
                    if is_keyword_line(&buffer, "STYLE") {
                        style = true;
                        buffer.clear();
                    } else if is_keyword_line(&buffer, "REGION") {
                        region = true;
                        buffer.clear();
                    }
                }
                if !buffer.is_empty() {
                    buffer.push('\n');
                }
                buffer.push_str(line);
                previous = self.pos;
            }
            if eof {
                break;
            }
        }
        if let Some(mut cue) = cue {
            cue.text = buffer;
            Block::Cue(cue)
        } else if style {
            Block::Style(buffer)
        } else if region {
            Block::Region(parse_region(&buffer))
        } else {
            Block::Nothing
        }
    }
}

/// `keyword` followed only by spaces and tabs.
fn is_keyword_line(buffer: &str, keyword: &str) -> bool {
    buffer
        .strip_prefix(keyword)
        .is_some_and(|rest| rest.bytes().all(|c| c == b' ' || c == b'\t'))
}

fn is_ascii_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\x0C' | '\r')
}

fn skip_ws(b: &[u8], p: &mut usize) {
    while *p < b.len() && is_ascii_ws(char::from(b[*p])) {
        *p += 1;
    }
}

/// Collects ASCII digits: (saturated value, digit count).
fn collect_digits(b: &[u8], p: &mut usize) -> (u64, usize) {
    let start = *p;
    let mut v: u64 = 0;
    while *p < b.len() && b[*p].is_ascii_digit() {
        v = v.saturating_mul(10).saturating_add(u64::from(b[*p] - b'0'));
        *p += 1;
    }
    (v, *p - start)
}

/// "Collect a WebVTT timestamp".
fn collect_timestamp(b: &[u8], p: &mut usize) -> Option<f64> {
    if !b.get(*p)?.is_ascii_digit() {
        return None;
    }
    let (v1, n1) = collect_digits(b, p);
    let hours = n1 != 2 || v1 > 59;
    if b.get(*p) != Some(&b':') {
        return None;
    }
    *p += 1;
    let (v2, n2) = collect_digits(b, p);
    if n2 != 2 {
        return None;
    }
    let (h, m, s) = if hours || b.get(*p) == Some(&b':') {
        if b.get(*p) != Some(&b':') {
            return None;
        }
        *p += 1;
        let (v3, n3) = collect_digits(b, p);
        if n3 != 2 {
            return None;
        }
        (v1, v2, v3)
    } else {
        (0, v1, v2)
    };
    if b.get(*p) != Some(&b'.') {
        return None;
    }
    *p += 1;
    let (ms, n4) = collect_digits(b, p);
    if n4 != 3 || m > 59 || s > 59 {
        return None;
    }
    Some(h as f64 * 3600.0 + m as f64 * 60.0 + s as f64 + ms as f64 / 1000.0)
}

/// "Collect WebVTT cue timings and settings".
fn parse_timings(line: &str, regions: &HashSet<String>) -> Option<(f64, f64, CueSettings)> {
    let b = line.as_bytes();
    let mut p = 0;
    skip_ws(b, &mut p);
    let start = collect_timestamp(b, &mut p)?;
    skip_ws(b, &mut p);
    if !b[p..].starts_with(b"-->") {
        return None;
    }
    p += 3;
    skip_ws(b, &mut p);
    let end = collect_timestamp(b, &mut p)?;
    // Only ASCII has been consumed, so `p` is a char boundary.
    Some((start, end, parse_settings(&line[p..], regions)))
}

/// Splits `name:value` settings; skips tokens without a usable colon.
fn settings_iter(input: &str) -> impl Iterator<Item = (&str, &str)> {
    input.split(is_ascii_ws).filter_map(|tok| {
        let i = tok.find(':')?;
        (i != 0 && i + 1 != tok.len()).then(|| (&tok[..i], &tok[i + 1..]))
    })
}

fn split_comma(value: &str) -> (&str, Option<&str>) {
    match value.find(',') {
        Some(i) => (&value[..i], Some(&value[i + 1..])),
        None => (value, None),
    }
}

/// "Parse the WebVTT cue settings".
fn parse_settings(input: &str, regions: &HashSet<String>) -> CueSettings {
    let mut st = CueSettings::default();
    let mut region = None;
    for (name, value) in settings_iter(input) {
        match name {
            "region" => region = regions.contains(value).then(|| value.to_owned()),
            "vertical" => match value {
                "rl" => st.vertical = Some(Vertical::Rl),
                "lr" => st.vertical = Some(Vertical::Lr),
                _ => {}
            },
            "line" => {
                let (linepos, linealign) = split_comma(value);
                if !linepos.bytes().any(|c| c.is_ascii_digit()) {
                    continue;
                }
                let pos = if linepos.ends_with('%') {
                    match parse_percentage(linepos) {
                        Some(v) => LinePosition::Percent(v),
                        None => continue,
                    }
                } else {
                    match parse_line_number(linepos) {
                        Some(v) => LinePosition::Lines(v),
                        None => continue,
                    }
                };
                let align = match linealign {
                    None | Some("start") => LineAlign::Start,
                    Some("center") => LineAlign::Center,
                    Some("end") => LineAlign::End,
                    Some(_) => continue,
                };
                st.line = Some(pos);
                st.line_align = align;
            }
            "position" => {
                let (colpos, colalign) = split_comma(value);
                let Some(v) = parse_percentage(colpos) else {
                    continue;
                };
                let align = match colalign {
                    None => PositionAlign::Auto,
                    Some("line-left") => PositionAlign::LineLeft,
                    Some("center") => PositionAlign::Center,
                    Some("line-right") => PositionAlign::LineRight,
                    Some(_) => continue,
                };
                st.position = Some(v);
                st.position_align = align;
            }
            "size" => {
                if let Some(v) = parse_percentage(value) {
                    st.size = v;
                }
            }
            "align" => match value {
                "start" => st.align = TextAlign::Start,
                "center" => st.align = TextAlign::Center,
                "end" => st.align = TextAlign::End,
                "left" => st.align = TextAlign::Left,
                "right" => st.align = TextAlign::Right,
                _ => {}
            },
            _ => {}
        }
    }
    if st.vertical.is_some() || st.line.is_some() || st.size != 100.0 {
        region = None;
    }
    st.region = region;
    st
}

/// A (possibly signed) line number: `-?\d+(\.\d+)?`.
fn parse_line_number(s: &str) -> Option<f64> {
    let unsigned = s.strip_prefix('-').unwrap_or(s);
    if !is_decimal(unsigned) {
        return None;
    }
    s.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// `\d+(\.\d+)?`
fn is_decimal(s: &str) -> bool {
    let (int, frac) = match s.find('.') {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|c| c.is_ascii_digit());
    digits(int) && frac.is_none_or(digits)
}

/// "Parse a percentage string": `\d+(\.\d+)?%` within 0..=100.
fn parse_percentage(s: &str) -> Option<f64> {
    let num = s.strip_suffix('%')?;
    if !is_decimal(num) {
        return None;
    }
    num.parse::<f64>()
        .ok()
        .filter(|v| (0.0..=100.0).contains(v))
}

/// "Collect WebVTT region settings".
fn parse_region(input: &str) -> Region {
    let mut r = Region::default();
    let anchor = |value: &str| {
        let (x, y) = split_comma(value);
        Some((parse_percentage(x)?, parse_percentage(y?)?))
    };
    for (name, value) in settings_iter(input) {
        match name {
            "id" => r.id = value.to_owned(),
            "width" => {
                if let Some(v) = parse_percentage(value) {
                    r.width = v;
                }
            }
            "lines" => {
                if value.bytes().all(|c| c.is_ascii_digit()) {
                    r.lines = value.parse().unwrap_or(u32::MAX);
                }
            }
            "regionanchor" => {
                if let Some(a) = anchor(value) {
                    r.region_anchor = a;
                }
            }
            "viewportanchor" => {
                if let Some(a) = anchor(value) {
                    r.viewport_anchor = a;
                }
            }
            "scroll" if value == "up" => r.scroll_up = true,
            _ => {}
        }
    }
    r
}

// ---------------------------------------------------------------------------
// Cue text

/// The kind of a cue-text element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CueTag {
    /// `<c>`: class span.
    Class,
    /// `<i>`: italics.
    Italic,
    /// `<b>`: bold.
    Bold,
    /// `<u>`: underline.
    Underline,
    /// `<ruby>`.
    Ruby,
    /// `<rt>` (only inside `<ruby>`).
    RubyText,
    /// `<v annotation>`: voice; the annotation is the speaker.
    Voice,
    /// `<lang annotation>`: language; the annotation is the language tag.
    Lang,
}

impl CueTag {
    /// The tag name as written in cue text.
    pub fn name(self) -> &'static str {
        match self {
            CueTag::Class => "c",
            CueTag::Italic => "i",
            CueTag::Bold => "b",
            CueTag::Underline => "u",
            CueTag::Ruby => "ruby",
            CueTag::RubyText => "rt",
            CueTag::Voice => "v",
            CueTag::Lang => "lang",
        }
    }
}

/// A node of parsed cue text.
#[derive(Debug, Clone, PartialEq)]
pub enum CueNode {
    /// Text, character references decoded (may contain `\n`).
    Text(String),
    /// An element.
    Element {
        /// Which element.
        kind: CueTag,
        /// Classes from `<tag.class1.class2>` (empty ones dropped).
        classes: Vec<String>,
        /// The annotation (whitespace-collapsed), for `v` and `lang` only.
        annotation: Option<String>,
        /// Child nodes.
        children: Vec<CueNode>,
    },
    /// A timestamp tag (`<00:01.000>`), in seconds.
    Timestamp(f64),
}

/// Parses cue text into a node tree ("WebVTT cue text parsing rules").
/// Unknown tags, unmatched end tags and invalid timestamps are ignored;
/// open elements are closed at the end.
pub fn parse_cue_text(text: &str) -> Vec<CueNode> {
    let mut root = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut tok = Tokenizer { s: text, pos: 0 };
    while let Some(token) = tok.next_token() {
        match token {
            Token::Text(s) => push_node(&mut root, &mut stack, CueNode::Text(s)),
            Token::Start {
                name,
                classes,
                annotation,
            } => {
                let current = stack.last().map(|f| f.kind);
                let kind = match name.as_str() {
                    "c" => CueTag::Class,
                    "i" => CueTag::Italic,
                    "b" => CueTag::Bold,
                    "u" => CueTag::Underline,
                    "ruby" => CueTag::Ruby,
                    "rt" if current == Some(CueTag::Ruby) => CueTag::RubyText,
                    "v" => CueTag::Voice,
                    "lang" => CueTag::Lang,
                    _ => continue,
                };
                if stack.len() >= MAX_CUE_DEPTH {
                    continue;
                }
                stack.push(Frame {
                    kind,
                    classes: classes.into_iter().filter(|c| !c.is_empty()).collect(),
                    annotation: matches!(kind, CueTag::Voice | CueTag::Lang).then_some(annotation),
                    children: Vec::new(),
                });
            }
            Token::End(name) => match stack.last().map(|f| f.kind) {
                Some(k) if k.name() == name => close_one(&mut root, &mut stack),
                Some(CueTag::RubyText) if name == "ruby" => {
                    close_one(&mut root, &mut stack);
                    close_one(&mut root, &mut stack);
                }
                _ => {}
            },
            Token::Timestamp(s) => {
                if let Some(t) = parse_timestamp(&s) {
                    push_node(&mut root, &mut stack, CueNode::Timestamp(t));
                }
            }
        }
    }
    while !stack.is_empty() {
        close_one(&mut root, &mut stack);
    }
    root
}

/// Cue text as plain display text: tags stripped, character references
/// decoded, ruby text (`<rt>`) and timestamps dropped. Lines are separated
/// by `\n`.
pub fn cue_plain_text(text: &str) -> String {
    fn flatten(nodes: &[CueNode], out: &mut String) {
        for n in nodes {
            match n {
                CueNode::Text(s) => out.push_str(s),
                CueNode::Element {
                    kind: CueTag::RubyText,
                    ..
                }
                | CueNode::Timestamp(_) => {}
                CueNode::Element { children, .. } => flatten(children, out),
            }
        }
    }
    let mut out = String::new();
    flatten(&parse_cue_text(text), &mut out);
    out
}

/// [`cue_plain_text`] split into display lines.
pub fn cue_plain_lines(text: &str) -> Vec<String> {
    cue_plain_text(text)
        .split('\n')
        .map(str::to_owned)
        .collect()
}

struct Frame {
    kind: CueTag,
    classes: Vec<String>,
    annotation: Option<String>,
    children: Vec<CueNode>,
}

fn push_node(root: &mut Vec<CueNode>, stack: &mut [Frame], node: CueNode) {
    let target = match stack.last_mut() {
        Some(f) => &mut f.children,
        None => root,
    };
    if let CueNode::Text(s) = &node {
        if s.is_empty() {
            return;
        }
        if let Some(CueNode::Text(prev)) = target.last_mut() {
            prev.push_str(s);
            return;
        }
    }
    target.push(node);
}

fn close_one(root: &mut Vec<CueNode>, stack: &mut Vec<Frame>) {
    if let Some(f) = stack.pop() {
        let node = CueNode::Element {
            kind: f.kind,
            classes: f.classes,
            annotation: f.annotation,
            children: f.children,
        };
        push_node(root, stack, node);
    }
}

enum Token {
    Text(String),
    Start {
        name: String,
        classes: Vec<String>,
        annotation: String,
    },
    End(String),
    Timestamp(String),
}

/// The "WebVTT cue text tokenizer".
struct Tokenizer<'a> {
    s: &'a str,
    pos: usize,
}

#[derive(Clone, Copy)]
enum TagState {
    Tag,
    StartTag,
    Class,
    Annotation,
    EndTag,
    Timestamp,
}

impl Tokenizer<'_> {
    fn peek(&self) -> Option<char> {
        self.s[self.pos..].chars().next()
    }

    fn next_token(&mut self) -> Option<Token> {
        let first = self.peek()?;
        let mut result = String::new();
        if first != '<' {
            // Data state.
            loop {
                match self.peek() {
                    None | Some('<') => return Some(Token::Text(result)),
                    Some('&') => {
                        self.pos += 1;
                        consume_char_ref(self.s, &mut self.pos, false, &mut result);
                    }
                    Some(c) => {
                        result.push(c);
                        self.pos += c.len_utf8();
                    }
                }
            }
        }
        self.pos += 1;
        let mut state = TagState::Tag;
        let mut buffer = String::new();
        let mut classes = Vec::new();
        loop {
            let c = self.peek();
            if let Some(ch) = c {
                self.pos += ch.len_utf8();
            }
            let start = |name: String, classes: Vec<String>, annotation: String| {
                Some(Token::Start {
                    name,
                    classes,
                    annotation,
                })
            };
            match state {
                TagState::Tag => match c {
                    Some('\t' | '\n' | '\x0C' | ' ') => state = TagState::Annotation,
                    Some('.') => state = TagState::Class,
                    Some('/') => state = TagState::EndTag,
                    Some(d) if d.is_ascii_digit() => {
                        result.push(d);
                        state = TagState::Timestamp;
                    }
                    Some('>') | None => return start(result, classes, String::new()),
                    Some(ch) => {
                        result.push(ch);
                        state = TagState::StartTag;
                    }
                },
                TagState::StartTag => match c {
                    Some('\t' | '\x0C' | ' ') => state = TagState::Annotation,
                    Some('\n') => {
                        buffer.push('\n');
                        state = TagState::Annotation;
                    }
                    Some('.') => state = TagState::Class,
                    Some('>') | None => return start(result, classes, String::new()),
                    Some(ch) => result.push(ch),
                },
                TagState::Class => match c {
                    Some('\t' | '\x0C' | ' ') => {
                        classes.push(std::mem::take(&mut buffer));
                        state = TagState::Annotation;
                    }
                    Some('\n') => {
                        classes.push(std::mem::take(&mut buffer));
                        buffer.push('\n');
                        state = TagState::Annotation;
                    }
                    Some('.') => classes.push(std::mem::take(&mut buffer)),
                    Some('>') | None => {
                        classes.push(std::mem::take(&mut buffer));
                        return start(result, classes, String::new());
                    }
                    Some(ch) => buffer.push(ch),
                },
                TagState::Annotation => match c {
                    Some('>') | None => {
                        let annotation = buffer.split(is_ascii_ws).filter(|w| !w.is_empty());
                        let annotation = annotation.collect::<Vec<_>>().join(" ");
                        return start(result, classes, annotation);
                    }
                    Some('&') => consume_char_ref(self.s, &mut self.pos, true, &mut buffer),
                    Some(ch) => buffer.push(ch),
                },
                TagState::EndTag => match c {
                    Some('>') | None => return Some(Token::End(result)),
                    Some(ch) => result.push(ch),
                },
                TagState::Timestamp => match c {
                    Some('>') | None => return Some(Token::Timestamp(result)),
                    Some(ch) => result.push(ch),
                },
            }
        }
    }
}

/// Named character references: (name, replacement, decodable without `;`).
const ENTITIES: &[(&str, char, bool)] = &[
    ("amp", '&', true),
    ("AMP", '&', true),
    ("lt", '<', true),
    ("LT", '<', true),
    ("gt", '>', true),
    ("GT", '>', true),
    ("quot", '"', true),
    ("QUOT", '"', true),
    ("apos", '\'', false),
    ("nbsp", '\u{A0}', true),
    ("lrm", '\u{200E}', false),
    ("rlm", '\u{200F}', false),
    ("zwj", '\u{200D}', false),
    ("zwnj", '\u{200C}', false),
    ("shy", '\u{AD}', true),
    ("ensp", '\u{2002}', false),
    ("emsp", '\u{2003}', false),
    ("thinsp", '\u{2009}', false),
    ("copy", '\u{A9}', true),
    ("COPY", '\u{A9}', true),
    ("reg", '\u{AE}', true),
    ("REG", '\u{AE}', true),
    ("trade", '\u{2122}', false),
    ("hellip", '\u{2026}', false),
    ("mdash", '\u{2014}', false),
    ("ndash", '\u{2013}', false),
    ("lsquo", '\u{2018}', false),
    ("rsquo", '\u{2019}', false),
    ("ldquo", '\u{201C}', false),
    ("rdquo", '\u{201D}', false),
    ("laquo", '\u{AB}', true),
    ("raquo", '\u{BB}', true),
    ("bull", '\u{2022}', false),
    ("middot", '\u{B7}', true),
    ("deg", '\u{B0}', true),
    ("times", '\u{D7}', true),
    ("divide", '\u{F7}', true),
    ("iexcl", '\u{A1}', true),
    ("iquest", '\u{BF}', true),
    ("cent", '\u{A2}', true),
    ("pound", '\u{A3}', true),
    ("yen", '\u{A5}', true),
    ("euro", '\u{20AC}', false),
    ("sect", '\u{A7}', true),
    ("para", '\u{B6}', true),
    ("agrave", '\u{E0}', true),
    ("aacute", '\u{E1}', true),
    ("auml", '\u{E4}', true),
    ("ccedil", '\u{E7}', true),
    ("egrave", '\u{E8}', true),
    ("eacute", '\u{E9}', true),
    ("iacute", '\u{ED}', true),
    ("ntilde", '\u{F1}', true),
    ("oacute", '\u{F3}', true),
    ("ouml", '\u{F6}', true),
    ("uacute", '\u{FA}', true),
    ("uuml", '\u{FC}', true),
    ("szlig", '\u{DF}', true),
];

/// Windows-1252 replacements for numeric references in 0x80..=0x9F
/// (0 = keep the code point).
const C1_REPLACEMENTS: [u16; 32] = [
    0x20AC, 0, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0, 0x017D, 0, 0, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC,
    0x2122, 0x0161, 0x203A, 0x0153, 0, 0x017E, 0x0178,
];

fn numeric_char(v: u32) -> char {
    match v {
        0 => '\u{FFFD}',
        0x80..=0x9F => match C1_REPLACEMENTS[(v - 0x80) as usize] {
            0 => char::from_u32(v).unwrap_or('\u{FFFD}'),
            r => char::from_u32(u32::from(r)).unwrap_or('\u{FFFD}'),
        },
        _ => char::from_u32(v).unwrap_or('\u{FFFD}'),
    }
}

/// Consumes an HTML character reference; `*pos` is just after the `&`.
/// Appends the decoded character, or `&` alone (leaving `*pos` where it
/// was) when there is no reference. `in_attr` applies the attribute rule:
/// a reference without `;` followed by `=` or an alphanumeric is literal.
fn consume_char_ref(s: &str, pos: &mut usize, in_attr: bool, out: &mut String) {
    let b = s.as_bytes();
    let mut p = *pos;
    if b.get(p) == Some(&b'#') {
        p += 1;
        let hex = matches!(b.get(p), Some(b'x' | b'X'));
        if hex {
            p += 1;
        }
        let radix = if hex { 16 } else { 10 };
        let start = p;
        let mut v: u32 = 0;
        while let Some(d) = b.get(p).and_then(|&c| char::from(c).to_digit(radix)) {
            v = v.saturating_mul(radix).saturating_add(d);
            p += 1;
        }
        if p == start {
            out.push('&');
            return;
        }
        if b.get(p) == Some(&b';') {
            p += 1;
        }
        out.push(numeric_char(v));
        *pos = p;
        return;
    }
    let mut end = p;
    while end < b.len() && end - p < 32 && b[end].is_ascii_alphanumeric() {
        end += 1;
    }
    let run = &s[p..end];
    let mut best: Option<(usize, char, bool)> = None;
    for &(name, ch, legacy) in ENTITIES {
        if !run.starts_with(name) {
            continue;
        }
        let semi = b.get(p + name.len()) == Some(&b';');
        if !(semi || legacy) {
            continue;
        }
        if best.is_none_or(|(len, _, _)| name.len() > len) {
            best = Some((name.len(), ch, semi));
        }
    }
    let Some((len, ch, semi)) = best else {
        out.push('&');
        return;
    };
    let after = p + len;
    if !semi
        && in_attr
        && b.get(after)
            .is_some_and(|&c| c == b'=' || c.is_ascii_alphanumeric())
    {
        out.push('&');
        return;
    }
    out.push(ch);
    *pos = after + usize::from(semi);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cues(s: &str) -> Vec<Cue> {
        parse(s.as_bytes()).expect("valid").cues
    }

    fn el(kind: CueTag, children: Vec<CueNode>) -> CueNode {
        CueNode::Element {
            kind,
            classes: Vec::new(),
            annotation: None,
            children,
        }
    }

    fn text(s: &str) -> CueNode {
        CueNode::Text(s.to_owned())
    }

    #[test]
    fn signature_variants() {
        for ok in [
            "WEBVTT",
            "WEBVTT\n",
            "WEBVTT header text\n",
            "WEBVTT\theader",
            "\u{FEFF}WEBVTT\n",
            "WEBVTT\r\n",
            "WEBVTT\r",
        ] {
            assert!(parse(ok.as_bytes()).is_ok(), "{ok:?}");
        }
        for bad in [
            "",
            "WEBVT",
            "webvtt",
            "WEBVTTX",
            " WEBVTT",
            "WEBVTT-",
            "\u{FEFF}\u{FEFF}WEBVTT",
            "\0WEBVTT",
        ] {
            assert_eq!(parse(bad.as_bytes()), Err(VttError::NotWebVtt), "{bad:?}");
        }
        assert_eq!(parse(&[0xFF, 0xFE, 0x00]), Err(VttError::NotWebVtt));
    }

    #[test]
    fn basic_cues_and_ids() {
        let c = cues(
            "WEBVTT\n\n1\n00:00.000 --> 00:01.500\nHello\nWorld\n\n00:02.000 --> 00:03.000\nBye\n",
        );
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].id, "1");
        assert_eq!((c[0].start, c[0].end), (0.0, 1.5));
        assert_eq!(c[0].text, "Hello\nWorld");
        assert_eq!(c[1].id, "");
        assert_eq!(c[1].text, "Bye");
    }

    #[test]
    fn header_ignored_and_arrow_in_header_starts_cue() {
        let c = cues("WEBVTT\nKind: captions\nLanguage: en\n\n00:01.000 --> 00:02.000\nx");
        assert_eq!(c.len(), 1);
        // An arrow line straight after the signature line ends the header.
        let c = cues("WEBVTT\n00:01.000 --> 00:02.000\nx");
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].text, "x");
        let c = cues("WEBVTT\nheader\n00:01.000 --> 00:02.000\nx");
        assert_eq!(c.len(), 1);
    }

    #[test]
    fn line_endings_bom_and_nul() {
        let c = cues("\u{FEFF}WEBVTT\r\n\r\n00:00.000 --> 00:01.000\r\na\rb\r\n\r\n");
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].text, "a\nb");
        let c = cues("WEBVTT\r\r00:00.000 --> 00:01.000\ra\0b");
        assert_eq!(c[0].text, "a\u{FFFD}b");
        // Invalid UTF-8 is replaced.
        let mut bytes = b"WEBVTT\n\n00:00.000 --> 00:01.000\n".to_vec();
        bytes.extend_from_slice(&[0xC3, b'x']);
        let f = parse(&bytes).unwrap();
        assert_eq!(f.cues[0].text, "\u{FFFD}x");
    }

    #[test]
    fn timestamps_valid() {
        assert_eq!(parse_timestamp("00:00.000"), Some(0.0));
        assert_eq!(parse_timestamp("01:02.003"), Some(62.003));
        assert_eq!(parse_timestamp("01:02:03.004"), Some(3723.004));
        assert_eq!(parse_timestamp("100:00:00.000"), Some(360_000.0));
        assert_eq!(parse_timestamp("1:00:00.000"), Some(3600.0));
        // Two digits above 59 are hours.
        assert_eq!(parse_timestamp("60:00:00.000"), Some(216_000.0));
        let huge = parse_timestamp("99999999999999999999999:00:00.000").unwrap();
        assert!(huge.is_finite());
    }

    #[test]
    fn timestamps_invalid() {
        for bad in [
            "",
            "0:00.000",
            "00:0.000",
            "00:00.00",
            "00:00.0000",
            "00:00,000",
            "00:60.000",
            "00:60:00.000",
            "00:00:60.000",
            "60:00.000",
            "1:00.000",
            "00:00:00:00.000",
            "-00:00.000",
            "00:00.000x",
            "aa:bb.ccc",
        ] {
            assert_eq!(parse_timestamp(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn timing_line_parsing() {
        let c = cues("WEBVTT\n\n  00:01.000\t-->\t00:02.000  \nx");
        assert_eq!((c[0].start, c[0].end), (1.0, 2.0));
        let c = cues("WEBVTT\n\n00:01.000-->00:02.000\nx");
        assert_eq!(c.len(), 1);
        // Bad timings drop the block.
        assert!(cues("WEBVTT\n\n00:01.00 --> 00:02.000\nx").is_empty());
        assert!(cues("WEBVTT\n\n00:01.000 -> 00:02.000 -->\nx").is_empty());
        assert!(
            cues("WEBVTT\n\nid\n00:01.000 --> 0:02.000\nx\n\n00:03.000 --> 00:04.000\ny").len()
                == 1
        );
        // End before start is kept, as the spec does.
        let c = cues("WEBVTT\n\n00:05.000 --> 00:01.000\nx");
        assert_eq!((c[0].start, c[0].end), (5.0, 1.0));
    }

    #[test]
    fn arrow_in_text_starts_new_cue() {
        let c = cues("WEBVTT\n\n00:00.000 --> 00:01.000\na\n00:02.000 --> 00:03.000\nb");
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].text, "a");
        assert_eq!(c[1].text, "b");
        // Two arrow lines: the second starts a new block.
        let c = cues("WEBVTT\n\n00:00.000 --> 00:01.000\n00:02.000 --> 00:03.000\nb");
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].text, "");
        assert_eq!(c[1].start, 2.0);
        // id line, arrow, text containing a bad arrow.
        let c = cues("WEBVTT\n\nid\n00:00.000 --> 00:01.000\nfoo --> bar\nbaz");
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].text, "");
    }

    #[test]
    fn settings_parsed() {
        let line = "WEBVTT\n\n00:00.000 --> 00:01.000 vertical:rl line:-2,end position:25%,line-right size:50% align:left\nx";
        let s = &cues(line)[0].settings;
        assert_eq!(s.vertical, Some(Vertical::Rl));
        assert_eq!(s.line, Some(LinePosition::Lines(-2.0)));
        assert_eq!(s.line_align, LineAlign::End);
        assert_eq!(s.position, Some(25.0));
        assert_eq!(s.position_align, PositionAlign::LineRight);
        assert_eq!(s.size, 50.0);
        assert_eq!(s.align, TextAlign::Left);

        let s =
            &cues("WEBVTT\n\n00:00.000 --> 00:01.000 line:12.5%,center vertical:lr align:end\nx")
                [0]
            .settings;
        assert_eq!(s.line, Some(LinePosition::Percent(12.5)));
        assert_eq!(s.line_align, LineAlign::Center);
        assert_eq!(s.vertical, Some(Vertical::Lr));
        assert_eq!(s.align, TextAlign::End);

        let d = CueSettings::default();
        assert_eq!(cues("WEBVTT\n\n00:00.000 --> 00:01.000\nx")[0].settings, d);
    }

    #[test]
    fn settings_invalid_ignored() {
        for bad in [
            "line:1.",
            "line:.5",
            "line:1-",
            "line:1..2",
            "line:--1",
            "line:abc",
            "line:101%",
            "line:1,middle",
            "position:101%",
            "position:-1%",
            "position:50",
            "position:50%,start",
            "size:150%",
            "size:50",
            "align:middle",
            "vertical:x",
            ":rl",
            "vertical:",
            "foo:bar",
            "line:1e3",
        ] {
            let s = &cues(&format!("WEBVTT\n\n00:00.000 --> 00:01.000 {bad}\nx"))[0].settings;
            assert_eq!(s, &CueSettings::default(), "{bad:?}");
        }
        // Later valid values override earlier ones.
        let s = &cues("WEBVTT\n\n00:00.000 --> 00:01.000 align:start align:bogus align:right\nx")
            [0]
        .settings;
        assert_eq!(s.align, TextAlign::Right);
        let s = &cues("WEBVTT\n\n00:00.000 --> 00:01.000 position:0%,center line:0\nx")[0].settings;
        assert_eq!(s.position, Some(0.0));
        assert_eq!(s.position_align, PositionAlign::Center);
        assert_eq!(s.line, Some(LinePosition::Lines(0.0)));
    }

    #[test]
    fn note_blocks_skipped() {
        let c = cues(
            "WEBVTT\n\nNOTE this is a comment\nmore\n\nNOTE\nanother\n\n00:00.000 --> 00:01.000\nx\n\nNOTE trailing",
        );
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].text, "x");
    }

    #[test]
    fn style_blocks() {
        let f = parse(
            b"WEBVTT\n\nSTYLE\n::cue { color: red }\n::cue(b) { x: y }\n\nSTYLE \t\n.a{}\n\n00:00.000 --> 00:01.000\nx\n\nSTYLE\n.late{}\n",
        )
        .unwrap();
        assert_eq!(
            f.styles,
            vec![
                "::cue { color: red }\n::cue(b) { x: y }".to_owned(),
                ".a{}".to_owned()
            ]
        );
        assert_eq!(f.cues.len(), 1);
        // "STYLE" with trailing text is not a style block.
        let f = parse(b"WEBVTT\n\nSTYLEX\n.a{}\n").unwrap();
        assert!(f.styles.is_empty());
        // Style block containing an arrow line ends there.
        let f = parse(b"WEBVTT\n\nSTYLE\n.a{}\n00:00.000 --> 00:01.000\nx").unwrap();
        assert_eq!(f.styles, vec![".a{}".to_owned()]);
        assert_eq!(f.cues.len(), 1);
    }

    #[test]
    fn region_blocks() {
        let f = parse(
            b"WEBVTT\n\nREGION\nid:fred width:40% lines:3\nregionanchor:0%,100% viewportanchor:10%,90% scroll:up\n\n\
              REGION\nid:bob width:200% lines:x regionanchor:5% scroll:down\n\n\
              00:00.000 --> 00:01.000 region:fred\na\n\n\
              00:00.000 --> 00:01.000 region:nobody\nb\n\n\
              00:00.000 --> 00:01.000 region:fred size:50%\nc\n\n\
              REGION\nid:late\n",
        )
        .unwrap();
        assert_eq!(f.regions.len(), 2);
        let r = &f.regions[0];
        assert_eq!(r.id, "fred");
        assert_eq!(r.width, 40.0);
        assert_eq!(r.lines, 3);
        assert_eq!(r.region_anchor, (0.0, 100.0));
        assert_eq!(r.viewport_anchor, (10.0, 90.0));
        assert!(r.scroll_up);
        let r = &f.regions[1];
        assert_eq!(r.id, "bob");
        assert_eq!(r.width, 100.0);
        assert_eq!(r.lines, 3);
        assert_eq!(r.region_anchor, (0.0, 100.0));
        assert!(!r.scroll_up);
        assert_eq!(f.cues[0].settings.region.as_deref(), Some("fred"));
        assert_eq!(f.cues[1].settings.region, None);
        assert_eq!(f.cues[2].settings.region, None);
    }

    #[test]
    fn garbage_is_recovered() {
        let f =
            parse(b"WEBVTT\n\nfoo\nbar\n\n-->\n\n00:00.000 --> 00:01.000\nok\n\n\n\nzzz").unwrap();
        assert_eq!(f.cues.len(), 1);
        assert_eq!(f.cues[0].text, "ok");
        for input in [
            &b"WEBVTT\n-->\n-->\n-->"[..],
            b"WEBVTT\n\n\n\n",
            b"WEBVTT \xff\xfe\n\n\xff --> \xff\n",
            b"WEBVTT\n\nSTYLE",
            b"WEBVTT\n\nREGION\n",
            b"WEBVTT\n\n00:00.000 --> 00:01.000",
        ] {
            assert!(parse(input).is_ok());
        }
        assert_eq!(
            parse(b"WEBVTT\n\n00:00.000 --> 00:01.000")
                .unwrap()
                .cues
                .len(),
            1
        );
    }

    #[test]
    fn cue_text_tags() {
        assert_eq!(
            parse_cue_text("a <b>bold <i>both</i></b> c"),
            vec![
                text("a "),
                el(
                    CueTag::Bold,
                    vec![text("bold "), el(CueTag::Italic, vec![text("both")])]
                ),
                text(" c"),
            ]
        );
        assert_eq!(
            parse_cue_text("<v.loud.x Roger  Bingham>Hi"),
            vec![CueNode::Element {
                kind: CueTag::Voice,
                classes: vec!["loud".into(), "x".into()],
                annotation: Some("Roger Bingham".into()),
                children: vec![text("Hi")],
            }]
        );
        assert_eq!(
            parse_cue_text("<lang en-GB>colour</lang><c.yellow.bg_blue>x</c>"),
            vec![
                CueNode::Element {
                    kind: CueTag::Lang,
                    classes: vec![],
                    annotation: Some("en-GB".into()),
                    children: vec![text("colour")],
                },
                CueNode::Element {
                    kind: CueTag::Class,
                    classes: vec!["yellow".into(), "bg_blue".into()],
                    annotation: None,
                    children: vec![text("x")],
                },
            ]
        );
        // Unknown tags and stray end tags are ignored; open tags are closed.
        assert_eq!(
            parse_cue_text("<foo>a</i><u>b"),
            vec![text("a"), el(CueTag::Underline, vec![text("b")])]
        );
        // Tag names are case-sensitive.
        assert_eq!(parse_cue_text("<B>x</B>"), vec![text("x")]);
    }

    #[test]
    fn cue_text_ruby_and_timestamps() {
        assert_eq!(
            parse_cue_text("<ruby>漢<rt>kan</ruby>!"),
            vec![
                el(
                    CueTag::Ruby,
                    vec![text("漢"), el(CueTag::RubyText, vec![text("kan")])]
                ),
                text("!"),
            ]
        );
        // rt outside ruby is ignored.
        assert_eq!(parse_cue_text("<rt>x</rt>"), vec![text("x")]);
        assert_eq!(
            parse_cue_text("a<00:01.500>b<1:2.3>c<00:00:02.000>"),
            vec![
                text("a"),
                CueNode::Timestamp(1.5),
                text("bc"),
                CueNode::Timestamp(2.0)
            ]
        );
    }

    #[test]
    fn cue_text_entities() {
        assert_eq!(
            cue_plain_text("&amp;&lt;&gt;&lrm;&rlm;&nbsp;"),
            "&<>\u{200E}\u{200F}\u{A0}"
        );
        assert_eq!(
            cue_plain_text("&#65;&#x42;&#X63;&#0;&#x110000;&#128;"),
            "ABc\u{FFFD}\u{FFFD}\u{20AC}"
        );
        assert_eq!(cue_plain_text("&#65 &#x;&#;"), "A &#x;&#;");
        assert_eq!(
            cue_plain_text("&amp &ampx &lrm &bogus; & &;"),
            "& &x &lrm &bogus; & &;"
        );
        assert_eq!(cue_plain_text("&notanentity;"), "&notanentity;");
        // In annotations, a semicolon-less reference before an alnum is literal.
        let n = parse_cue_text("<v A&ampB &amp; C&lt>x");
        let CueNode::Element { annotation, .. } = &n[0] else {
            panic!("{n:?}")
        };
        assert_eq!(annotation.as_deref(), Some("A&ampB & C<"));
    }

    #[test]
    fn cue_plain_text_flattening() {
        assert_eq!(
            cue_plain_text("<v Bob><b>Hi</b>\nthere</v> <00:01.000>you"),
            "Hi\nthere you"
        );
        assert_eq!(
            cue_plain_lines("a\n<i>b</i>"),
            vec!["a".to_owned(), "b".to_owned()]
        );
        assert_eq!(cue_plain_text("x < y"), "x ");
        assert_eq!(cue_plain_text("1 &lt; 2"), "1 < 2");
        assert_eq!(cue_plain_text("<ruby>base<rt>reading</rt></ruby>"), "base");
        assert_eq!(cue_plain_text(""), "");
    }

    #[test]
    fn cue_text_depth_capped() {
        let deep = "<b>".repeat(10_000) + "x" + &"</b>".repeat(10_000);
        let nodes = parse_cue_text(&deep);
        fn depth(n: &[CueNode]) -> usize {
            n.iter()
                .map(|n| match n {
                    CueNode::Element { children, .. } => 1 + depth(children),
                    _ => 0,
                })
                .max()
                .unwrap_or(0)
        }
        assert_eq!(depth(&nodes), MAX_CUE_DEPTH);
        assert_eq!(cue_plain_text(&deep), "x");
    }

    #[test]
    fn long_lines_and_many_cues_are_bounded() {
        let mut s = String::from("WEBVTT\n\n");
        for _ in 0..(MAX_CUES + 10) {
            s.push_str("00:00.000 --> 00:01.000\n");
        }
        assert_eq!(cues(&s).len(), MAX_CUES);
        let long = format!(
            "WEBVTT\n\n00:00.000 --> 00:01.000 {}\n{}",
            "region:a ".repeat(100_000),
            "x".repeat(1 << 20)
        );
        let c = cues(&long);
        assert_eq!(c[0].text.len(), 1 << 20);
    }
}
