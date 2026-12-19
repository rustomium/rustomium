//! Test support: a tiny style resolver producing [`ComputedValues`] so layout
//! and paint can be tested without the real cascade (decision D-13 lets the
//! two be built in parallel).
//!
//! **This is not a CSS implementation.** It understands a small UA
//! stylesheet for common HTML elements, author rules with compound
//! selectors (`tag`, `.class`, `#id`, optional `::before`/`::after`/
//! `::marker`) joined by descendant combinators, the `style` attribute, and
//! a subset of properties with `px`/`em`/`rem`/`%`/`pt`/`vw`/`vh` units.
//! Specificity is `(ids, classes, tags)`; ties go to the later rule.
//! Invalid declarations are ignored.

use std::collections::HashMap;
use std::sync::Arc;

use rustomium_dom::{Dom, NodeData, NodeId};
use rustomium_style::computed::*;

/// A [`StyleLookup`] built by [`SimpleStyler::new`].
#[derive(Debug, Default)]
pub struct SimpleStyler {
    styles: HashMap<NodeId, ElementStyles>,
}

impl StyleLookup for SimpleStyler {
    fn element_styles(&self, element: NodeId) -> Option<&ElementStyles> {
        self.styles.get(&element)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pseudo {
    None,
    Before,
    After,
    Marker,
}

#[derive(Debug, Clone, Default)]
struct Compound {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
}

#[derive(Debug, Clone)]
struct Selector {
    /// Rightmost compound last.
    parts: Vec<Compound>,
    pseudo: Pseudo,
    specificity: (u32, u32, u32),
}

/// A matched rule: specificity, source order, declarations.
type Matched = ((u32, u32, u32), usize, Vec<(String, String)>);

#[derive(Debug, Clone)]
struct Rule {
    selectors: Vec<Selector>,
    decls: Vec<(String, String)>,
    order: usize,
}

const UA_SHEET: &str = r#"
head, script, style, title, meta, link, template, noscript { display: none }
html, body, div, p, h1, h2, h3, h4, h5, h6, ul, ol, blockquote, pre, section, article, header,
footer, nav, main, aside, figure, figcaption, address, dl, dt, form, fieldset, hr, center { display: block }
li { display: list-item }
table { display: table }
tr { display: table-row }
td, th { display: table-cell }
body { margin: 8px }
p, ul, ol, dl, pre, blockquote, figure { margin-top: 1em; margin-bottom: 1em }
blockquote, figure { margin-left: 40px; margin-right: 40px }
dd { display: block; margin-left: 40px }
h1 { font-size: 2em; margin-top: 0.67em; margin-bottom: 0.67em; font-weight: bold }
h2 { font-size: 1.5em; margin-top: 0.83em; margin-bottom: 0.83em; font-weight: bold }
h3 { font-size: 1.17em; margin-top: 1em; margin-bottom: 1em; font-weight: bold }
h4 { margin-top: 1.33em; margin-bottom: 1.33em; font-weight: bold }
h5 { font-size: 0.83em; margin-top: 1.67em; margin-bottom: 1.67em; font-weight: bold }
h6 { font-size: 0.67em; margin-top: 2.33em; margin-bottom: 2.33em; font-weight: bold }
ul, ol { padding-left: 40px }
ol { list-style-type: decimal }
ul ul { list-style-type: circle }
pre { white-space: pre; font-family: monospace }
code, kbd, samp, tt { font-family: monospace }
b, strong, th { font-weight: bold }
i, em, cite, var { font-style: italic }
u, ins { text-decoration: underline }
s, strike, del { text-decoration: line-through }
sub { vertical-align: sub; font-size: 0.83em }
sup { vertical-align: super; font-size: 0.83em }
small { font-size: 0.83em }
a { color: #0000ee; text-decoration: underline }
center { text-align: center }
hr { border-style: inset; border-width: 1px; margin-top: 0.5em; margin-bottom: 0.5em; margin-left: auto; margin-right: auto; color: gray }
"#;

fn split_top_level(s: &str, sep: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut start = 0;
    for (i, c) in s.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None => match c {
                '"' | '\'' => quote = Some(c),
                '(' => depth += 1,
                ')' => depth -= 1,
                c if c == sep && depth == 0 => {
                    out.push(&s[start..i]);
                    start = i + c.len_utf8();
                }
                _ => {}
            },
        }
    }
    out.push(&s[start..]);
    out
}

fn parse_decls(s: &str) -> Vec<(String, String)> {
    split_top_level(s, ';')
        .into_iter()
        .filter_map(|d| {
            let (k, v) = d.split_once(':')?;
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim().trim_end_matches("!important").trim().to_owned();
            (!k.is_empty() && !v.is_empty()).then_some((k, v))
        })
        .collect()
}

fn parse_compound(s: &str) -> Option<Compound> {
    let mut c = Compound::default();
    let mut rest = s;
    let take_ident = |r: &str| -> (String, usize) {
        let end = r
            .char_indices()
            .find(|(_, ch)| !(ch.is_alphanumeric() || *ch == '-' || *ch == '_'))
            .map_or(r.len(), |(i, _)| i);
        (r[..end].to_ascii_lowercase(), end)
    };
    if rest.starts_with('*') {
        rest = &rest[1..];
    } else if !rest.starts_with(['.', '#']) {
        let (t, n) = take_ident(rest);
        if t.is_empty() {
            return None;
        }
        c.tag = Some(t);
        rest = &rest[n..];
    }
    while !rest.is_empty() {
        let first = rest.chars().next()?;
        let (ident, n) = take_ident(&rest[1..]);
        if ident.is_empty() {
            return None;
        }
        match first {
            '.' => c.classes.push(ident),
            '#' => c.id = Some(ident),
            _ => return None,
        }
        rest = &rest[1 + n..];
    }
    Some(c)
}

fn parse_selector(s: &str) -> Option<Selector> {
    let s = s.trim();
    let (body, pseudo) = if let Some(i) = s.find("::") {
        let p = match &s[i + 2..] {
            "before" => Pseudo::Before,
            "after" => Pseudo::After,
            "marker" => Pseudo::Marker,
            _ => return None,
        };
        (&s[..i], p)
    } else {
        (s, Pseudo::None)
    };
    let parts: Vec<Compound> = body
        .split_whitespace()
        .map(parse_compound)
        .collect::<Option<Vec<_>>>()?;
    if parts.is_empty() {
        return None;
    }
    let mut spec = (0, 0, 0);
    for p in &parts {
        spec.0 += u32::from(p.id.is_some());
        spec.1 += p.classes.len() as u32;
        spec.2 += u32::from(p.tag.is_some());
    }
    if pseudo != Pseudo::None {
        spec.2 += 1;
    }
    Some(Selector {
        parts,
        pseudo,
        specificity: spec,
    })
}

fn parse_sheet(css: &str, order_base: usize) -> Vec<Rule> {
    let mut rules = Vec::new();
    let mut rest = css;
    // Strip comments.
    let mut cleaned = String::with_capacity(css.len());
    while let Some(i) = rest.find("/*") {
        cleaned.push_str(&rest[..i]);
        rest = rest[i + 2..].split_once("*/").map_or("", |(_, r)| r);
    }
    cleaned.push_str(rest);
    let mut s = cleaned.as_str();
    while let Some(open) = s.find('{') {
        let Some(close) = s[open..].find('}') else {
            break;
        };
        let sel = &s[..open];
        let body = &s[open + 1..open + close];
        let selectors: Vec<Selector> = sel.split(',').filter_map(parse_selector).collect();
        if !selectors.is_empty() {
            rules.push(Rule {
                selectors,
                decls: parse_decls(body),
                order: order_base + rules.len(),
            });
        }
        s = &s[open + close + 1..];
    }
    rules
}

fn matches_compound(dom: &Dom, node: NodeId, c: &Compound) -> bool {
    let Some(el) = dom.element(node) else {
        return false;
    };
    if let Some(t) = &c.tag
        && !el.local_name.eq_ignore_ascii_case(t)
    {
        return false;
    }
    if let Some(id) = &c.id
        && el
            .attribute("id")
            .is_none_or(|v| !v.eq_ignore_ascii_case(id))
    {
        return false;
    }
    if !c.classes.is_empty() {
        let classes = el.attribute("class").unwrap_or("");
        for want in &c.classes {
            if !classes
                .split_ascii_whitespace()
                .any(|k| k.eq_ignore_ascii_case(want))
            {
                return false;
            }
        }
    }
    true
}

fn matches(dom: &Dom, node: NodeId, sel: &Selector) -> bool {
    let Some((last, ancestors)) = sel.parts.split_last() else {
        return false;
    };
    if !matches_compound(dom, node, last) {
        return false;
    }
    let mut current = dom.parent_element(node);
    for part in ancestors.iter().rev() {
        loop {
            let Some(a) = current else {
                return false;
            };
            current = dom.parent_element(a);
            if matches_compound(dom, a, part) {
                break;
            }
        }
    }
    true
}

impl SimpleStyler {
    /// Resolves styles for every element of `document` with the UA sheet,
    /// `author_css` and `style` attributes.
    pub fn new(dom: &Dom, document: NodeId, author_css: &str) -> Self {
        let ua = parse_sheet(UA_SHEET, 0);
        let author = parse_sheet(author_css, 100_000);
        let mut styler = SimpleStyler::default();
        let root = match dom.data(document) {
            NodeData::Element(_) => Some(document),
            _ => dom.document_element(document),
        };
        let Some(root) = root else {
            return styler;
        };
        let initial = Arc::new(ComputedValues::initial());
        // Iterative pre-order walk: (element, parent style, is_root).
        let mut stack: Vec<(NodeId, Arc<ComputedValues>, bool)> = vec![(root, initial, true)];
        while let Some((node, parent, is_root)) = stack.pop() {
            let collect = |rules: &[Rule], pseudo: Pseudo| -> Vec<Matched> {
                let mut v = Vec::new();
                for r in rules {
                    for s in &r.selectors {
                        if s.pseudo == pseudo && matches(dom, node, s) {
                            v.push((s.specificity, r.order, r.decls.clone()));
                        }
                    }
                }
                v
            };
            let mut ua_matched = collect(&ua, Pseudo::None);
            ua_matched.sort_by_key(|m| (m.0, m.1));
            let mut author_matched = collect(&author, Pseudo::None);
            author_matched.sort_by_key(|m| (m.0, m.1));
            let mut decls: Vec<(String, String)> = Vec::new();
            for m in ua_matched.into_iter().chain(author_matched) {
                decls.extend(m.2);
            }
            if let Some(style_attr) = dom.get_attribute(node, "style") {
                decls.extend(parse_decls(style_attr));
            }
            let mut cv = compute(&parent, &decls);
            if is_root {
                blockify(&mut cv);
            }
            let cv = Arc::new(cv);
            let pseudo_style = |p: Pseudo| -> Option<Arc<ComputedValues>> {
                let mut m = collect(&author, p);
                if m.is_empty() {
                    return None;
                }
                m.sort_by_key(|m| (m.0, m.1));
                let decls: Vec<(String, String)> = m.into_iter().flat_map(|m| m.2).collect();
                let mut s = compute(&cv, &decls);
                if p != Pseudo::Marker && !matches!(s.content, Content::Items(_)) {
                    return None;
                }
                if p == Pseudo::Marker {
                    s.display = Display::INLINE;
                }
                Some(Arc::new(s))
            };
            let styles = ElementStyles {
                primary: cv.clone(),
                before: pseudo_style(Pseudo::Before),
                after: pseudo_style(Pseudo::After),
                marker: pseudo_style(Pseudo::Marker),
                selection: None,
                backdrop: None,
                highlights: Vec::new(),
            };
            styler.styles.insert(node, styles);
            if matches!(cv.display, Display::None) {
                continue;
            }
            let children: Vec<NodeId> = dom.element_children(node).collect();
            for c in children.into_iter().rev() {
                stack.push((c, cv.clone(), false));
            }
        }
        styler
    }
}

fn blockify(cv: &mut ComputedValues) {
    cv.display = match cv.display {
        Display::Normal {
            outside: DisplayOutside::Inline,
            inside,
            list_item,
        } => Display::Normal {
            outside: DisplayOutside::Block,
            inside: if inside == DisplayInside::FlowRoot {
                DisplayInside::Flow
            } else {
                inside
            },
            list_item,
        },
        Display::Internal(_) => Display::BLOCK,
        d => d,
    };
}

struct Units {
    font_size: f32,
    root_font_size: f32,
}

fn parse_number(s: &str) -> Option<f32> {
    let v: f32 = s.trim().parse().ok()?;
    v.is_finite().then_some(v)
}

fn parse_lp(s: &str, u: &Units) -> Option<LengthPercentage> {
    let s = s.trim().to_ascii_lowercase();
    if s == "0" {
        return Some(LengthPercentage::ZERO);
    }
    let split = s
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_digit() || *c == '.' || *c == '-' || *c == '+'))
        .map_or(s.len(), |(i, _)| i);
    let (n, unit) = s.split_at(split);
    let n = parse_number(n)?;
    Some(match unit {
        "px" => LengthPercentage::px(n),
        "em" => LengthPercentage::px(n * u.font_size),
        "rem" => LengthPercentage::px(n * u.root_font_size),
        "pt" => LengthPercentage::px(n * 96.0 / 72.0),
        "vw" => LengthPercentage::px(n * 8.0),
        "vh" => LengthPercentage::px(n * 6.0),
        "%" => LengthPercentage::percent(n),
        _ => return None,
    })
}

fn parse_lpa(s: &str, u: &Units) -> Option<LengthPercentageAuto> {
    if s.trim().eq_ignore_ascii_case("auto") {
        Some(LengthPercentageAuto::Auto)
    } else {
        parse_lp(s, u).map(LengthPercentageAuto::LengthPercentage)
    }
}

fn parse_size(s: &str, u: &Units) -> Option<Size> {
    Some(match s.trim().to_ascii_lowercase().as_str() {
        "auto" => Size::Auto,
        "min-content" => Size::MinContent,
        "max-content" => Size::MaxContent,
        "fit-content" => Size::FitContent,
        other => Size::LengthPercentage(parse_lp(other, u)?),
    })
}

fn parse_max(s: &str, u: &Units) -> Option<MaxSize> {
    Some(match s.trim().to_ascii_lowercase().as_str() {
        "none" => MaxSize::None,
        "min-content" => MaxSize::MinContent,
        "max-content" => MaxSize::MaxContent,
        "fit-content" => MaxSize::FitContent,
        other => MaxSize::LengthPercentage(parse_lp(other, u)?),
    })
}

/// Parses a colour (`#rgb`, `#rrggbb`, `#rrggbbaa`, `rgb()`/`rgba()`, a few names).
pub fn parse_color(s: &str, current: Rgba) -> Option<Rgba> {
    let s = s.trim().to_ascii_lowercase();
    if let Some(hex) = s.strip_prefix('#') {
        let d = |i: usize, n: usize| u8::from_str_radix(hex.get(i..i + n)?, 16).ok();
        return match hex.len() {
            3 => {
                let r = d(0, 1)?;
                let g = d(1, 1)?;
                let b = d(2, 1)?;
                Some(Rgba::rgb8(r * 17, g * 17, b * 17))
            }
            6 | 8 => {
                let mut c = Rgba::rgb8(d(0, 2)?, d(2, 2)?, d(4, 2)?);
                if hex.len() == 8 {
                    c.a = f32::from(d(6, 2)?) / 255.0;
                }
                Some(c)
            }
            _ => None,
        };
    }
    if let Some(args) = s.strip_prefix("rgba(").or_else(|| s.strip_prefix("rgb(")) {
        let args = args.trim_end_matches(')');
        let parts: Vec<&str> = args
            .split([',', ' ', '/'])
            .filter(|p| !p.trim().is_empty())
            .collect();
        if parts.len() < 3 {
            return None;
        }
        let ch = |p: &str| -> Option<f32> {
            let p = p.trim();
            if let Some(pc) = p.strip_suffix('%') {
                Some(parse_number(pc)? / 100.0)
            } else {
                Some(parse_number(p)? / 255.0)
            }
        };
        let a = match parts.get(3) {
            Some(p) => {
                let p = p.trim();
                if let Some(pc) = p.strip_suffix('%') {
                    parse_number(pc)? / 100.0
                } else {
                    parse_number(p)?
                }
            }
            None => 1.0,
        };
        return Some(Rgba {
            r: ch(parts[0])?.clamp(0.0, 1.0),
            g: ch(parts[1])?.clamp(0.0, 1.0),
            b: ch(parts[2])?.clamp(0.0, 1.0),
            a: a.clamp(0.0, 1.0),
        });
    }
    let hex = match s.as_str() {
        "currentcolor" => return Some(current),
        "transparent" => return Some(Rgba::TRANSPARENT),
        "black" => 0x000000,
        "white" => 0xffffff,
        "red" => 0xff0000,
        "green" => 0x008000,
        "lime" => 0x00ff00,
        "blue" => 0x0000ff,
        "yellow" => 0xffff00,
        "orange" => 0xffa500,
        "purple" => 0x800080,
        "gray" | "grey" => 0x808080,
        "silver" => 0xc0c0c0,
        "lightgray" | "lightgrey" => 0xd3d3d3,
        "darkgray" | "darkgrey" => 0xa9a9a9,
        "gainsboro" => 0xdcdcdc,
        "whitesmoke" => 0xf5f5f5,
        "navy" => 0x000080,
        "teal" => 0x008080,
        "maroon" => 0x800000,
        "olive" => 0x808000,
        "aqua" | "cyan" => 0x00ffff,
        "fuchsia" | "magenta" => 0xff00ff,
        "crimson" => 0xdc143c,
        "gold" => 0xffd700,
        "pink" => 0xffc0cb,
        "brown" => 0xa52a2a,
        "coral" => 0xff7f50,
        "tomato" => 0xff6347,
        "salmon" => 0xfa8072,
        "steelblue" => 0x4682b4,
        "skyblue" => 0x87ceeb,
        "lightblue" => 0xadd8e6,
        "lightyellow" => 0xffffe0,
        "lightgreen" => 0x90ee90,
        "darkgreen" => 0x006400,
        "darkblue" => 0x00008b,
        "darkred" => 0x8b0000,
        "indigo" => 0x4b0082,
        "slategray" => 0x708090,
        "rebeccapurple" => 0x663399,
        "beige" => 0xf5f5dc,
        "wheat" => 0xf5deb3,
        "ivory" => 0xfffff0,
        "orchid" => 0xda70d6,
        "seagreen" => 0x2e8b57,
        "royalblue" => 0x4169e1,
        "chocolate" => 0xd2691e,
        "khaki" => 0xf0e68c,
        "lavender" => 0xe6e6fa,
        "mintcream" => 0xf5fffa,
        "honeydew" => 0xf0fff0,
        "aliceblue" => 0xf0f8ff,
        "linen" => 0xfaf0e6,
        _ => return None,
    };
    Some(Rgba::rgb8((hex >> 16) as u8, (hex >> 8) as u8, hex as u8))
}

fn parse_border_style(s: &str) -> Option<BorderStyle> {
    Some(match s {
        "none" => BorderStyle::None,
        "hidden" => BorderStyle::Hidden,
        "dotted" => BorderStyle::Dotted,
        "dashed" => BorderStyle::Dashed,
        "solid" => BorderStyle::Solid,
        "double" => BorderStyle::Double,
        "groove" => BorderStyle::Groove,
        "ridge" => BorderStyle::Ridge,
        "inset" => BorderStyle::Inset,
        "outset" => BorderStyle::Outset,
        _ => return None,
    })
}

fn parse_border_width(s: &str, u: &Units) -> Option<f32> {
    match s {
        "thin" => Some(1.0),
        "medium" => Some(3.0),
        "thick" => Some(5.0),
        _ => parse_lp(s, u)
            .filter(|l| !l.has_percentage())
            .map(|l| l.px.max(0.0)),
    }
}

/// `(width, style, color)` parts of a border shorthand; `None` parts are unset.
fn parse_border(
    v: &str,
    u: &Units,
    current: Rgba,
) -> (Option<f32>, Option<BorderStyle>, Option<Rgba>) {
    let mut w = None;
    let mut st = None;
    let mut c = None;
    for tok in split_top_level(v, ' ')
        .into_iter()
        .filter(|t| !t.is_empty())
    {
        let t = tok.to_ascii_lowercase();
        if let Some(s) = parse_border_style(&t) {
            st = Some(s);
        } else if let Some(x) = parse_border_width(&t, u) {
            w = Some(x);
        } else if let Some(col) = parse_color(&t, current) {
            c = Some(col);
        }
    }
    (w, st, c)
}

/// Expands 1–4 values to (top, right, bottom, left).
fn four<T: Copy>(vals: &[T]) -> Option<(T, T, T, T)> {
    match *vals {
        [a] => Some((a, a, a, a)),
        [a, b] => Some((a, b, a, b)),
        [a, b, c] => Some((a, b, c, b)),
        [a, b, c, d] => Some((a, b, c, d)),
        _ => None,
    }
}

fn tokens(v: &str) -> Vec<&str> {
    split_top_level(v, ' ')
        .into_iter()
        .filter(|t| !t.trim().is_empty())
        .collect()
}

fn parse_family(v: &str) -> Vec<FontFamily> {
    split_top_level(v, ',')
        .into_iter()
        .filter_map(|f| {
            let f = f.trim();
            if f.is_empty() {
                return None;
            }
            let unquoted = f.trim_matches(['"', '\'']);
            if unquoted.len() != f.len() {
                return Some(FontFamily::Named(Arc::from(unquoted)));
            }
            Some(match f.to_ascii_lowercase().as_str() {
                "serif" => FontFamily::Generic(GenericFamily::Serif),
                "sans-serif" => FontFamily::Generic(GenericFamily::SansSerif),
                "monospace" => FontFamily::Generic(GenericFamily::Monospace),
                "cursive" => FontFamily::Generic(GenericFamily::Cursive),
                "fantasy" => FontFamily::Generic(GenericFamily::Fantasy),
                "system-ui" => FontFamily::Generic(GenericFamily::SystemUi),
                "ui-monospace" => FontFamily::Generic(GenericFamily::UiMonospace),
                "emoji" => FontFamily::Generic(GenericFamily::Emoji),
                "math" => FontFamily::Generic(GenericFamily::Math),
                _ => FontFamily::Named(Arc::from(f)),
            })
        })
        .collect()
}

fn parse_content(v: &str) -> Option<Content> {
    let v = v.trim();
    match v {
        "normal" => return Some(Content::Normal),
        "none" => return Some(Content::None),
        _ => {}
    }
    let mut items = Vec::new();
    for tok in tokens(v) {
        let t = tok.trim();
        if (t.starts_with('"') && t.ends_with('"') || t.starts_with('\'') && t.ends_with('\''))
            && t.len() >= 2
        {
            let inner = &t[1..t.len() - 1];
            items.push(ContentItem::String(Arc::from(unescape(inner).as_str())));
        } else if t == "open-quote" {
            items.push(ContentItem::OpenQuote);
        } else if t == "close-quote" {
            items.push(ContentItem::CloseQuote);
        } else {
            // `counter()` / `counters()`.
            let args = t
                .strip_prefix("counters(")
                .or_else(|| t.strip_prefix("counter("))
                .and_then(|a| a.strip_suffix(')'))?;
            let args: Vec<&str> = split_top_level(args, ',')
                .into_iter()
                .map(str::trim)
                .collect();
            let name: Arc<str> = Arc::from(*args.first()?);
            let style = |i: usize| {
                args.get(i)
                    .map_or(Some(ListStyleType::Decimal), |s| parse_list_type(s))
            };
            if t.starts_with("counters(") {
                let sep = args.get(1)?.trim_matches(['"', '\'']);
                items.push(ContentItem::Counters(name, Arc::from(sep), style(2)?));
            } else {
                items.push(ContentItem::Counter(name, style(1)?));
            }
        }
    }
    Some(Content::Items(Arc::from(items)))
}

fn unescape(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let mut hex = String::new();
        while let Some(&h) = chars.peek() {
            if h.is_ascii_hexdigit() && hex.len() < 6 {
                hex.push(h);
                chars.next();
            } else {
                break;
            }
        }
        if hex.is_empty() {
            if let Some(n) = chars.next() {
                out.push(n);
            }
        } else {
            if chars.peek() == Some(&' ') {
                chars.next();
            }
            if let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                out.push(ch);
            }
        }
    }
    out
}

fn parse_display(v: &str) -> Option<Display> {
    let n = |outside, inside, list_item| Display::Normal {
        outside,
        inside,
        list_item,
    };
    use DisplayInside as I;
    use DisplayOutside as O;
    Some(match v {
        "none" => Display::None,
        "contents" => Display::Contents,
        "block" => n(O::Block, I::Flow, false),
        "inline" => n(O::Inline, I::Flow, false),
        "inline-block" => n(O::Inline, I::FlowRoot, false),
        "flow-root" => n(O::Block, I::FlowRoot, false),
        "list-item" => n(O::Block, I::Flow, true),
        "table" => n(O::Block, I::Table, false),
        "inline-table" => n(O::Inline, I::Table, false),
        "flex" => n(O::Block, I::Flex, false),
        "inline-flex" => n(O::Inline, I::Flex, false),
        "grid" => n(O::Block, I::Grid, false),
        "inline-grid" => n(O::Inline, I::Grid, false),
        "table-row" => Display::Internal(DisplayInternal::TableRow),
        "table-cell" => Display::Internal(DisplayInternal::TableCell),
        "table-row-group" => Display::Internal(DisplayInternal::TableRowGroup),
        "table-caption" => Display::Internal(DisplayInternal::TableCaption),
        _ => return None,
    })
}

fn parse_list_type(v: &str) -> Option<ListStyleType> {
    Some(match v {
        "none" => ListStyleType::None,
        "disc" => ListStyleType::Disc,
        "circle" => ListStyleType::Circle,
        "square" => ListStyleType::Square,
        "decimal" => ListStyleType::Decimal,
        "decimal-leading-zero" => ListStyleType::DecimalLeadingZero,
        "lower-alpha" | "lower-latin" => ListStyleType::LowerAlpha,
        "upper-alpha" | "upper-latin" => ListStyleType::UpperAlpha,
        "lower-roman" => ListStyleType::LowerRoman,
        "upper-roman" => ListStyleType::UpperRoman,
        "lower-greek" => ListStyleType::LowerGreek,
        s if s.starts_with('"') => ListStyleType::String(Arc::from(s.trim_matches('"'))),
        _ => return None,
    })
}

fn font_size_keyword(v: &str, parent: f32) -> Option<f32> {
    Some(match v {
        "xx-small" => 9.0,
        "x-small" => 10.0,
        "small" => 13.0,
        "medium" => 16.0,
        "large" => 18.0,
        "x-large" => 24.0,
        "xx-large" => 32.0,
        "smaller" => parent / 1.2,
        "larger" => parent * 1.2,
        _ => return None,
    })
}

/// Computes values for an element from its parent's and its declarations.
fn compute(parent: &ComputedValues, decls: &[(String, String)]) -> ComputedValues {
    let mut cv = ComputedValues::inherited_from(parent);
    let root_font_size = 16.0;
    // font-size first (em in other properties refers to it).
    let mut font = (*cv.font).clone();
    let parent_units = Units {
        font_size: parent.font.size,
        root_font_size,
    };
    for (k, v) in decls {
        let lv = v.to_ascii_lowercase();
        match k.as_str() {
            "font-size" => {
                if let Some(px) = font_size_keyword(&lv, parent.font.size) {
                    font.size = px;
                } else if let Some(l) = parse_lp(&lv, &parent_units) {
                    font.size = l.resolve(parent.font.size).max(0.0);
                }
            }
            "font-family" => {
                let f = parse_family(v);
                if !f.is_empty() {
                    font.family = Arc::from(f);
                }
            }
            "font-weight" => {
                font.weight = match lv.as_str() {
                    "normal" => 400.0,
                    "bold" => 700.0,
                    "bolder" => (parent.font.weight + 300.0).min(900.0),
                    "lighter" => (parent.font.weight - 300.0).max(100.0),
                    n => parse_number(n).unwrap_or(font.weight),
                };
            }
            "font-style" => {
                font.style = match lv.as_str() {
                    "italic" => FontStyle::Italic,
                    "oblique" => FontStyle::Oblique(14.0),
                    _ => FontStyle::Normal,
                };
            }
            "color" => {
                if let Some(c) = parse_color(&lv, parent.color) {
                    cv.color = c;
                }
            }
            _ => {}
        }
    }
    if *cv.font != font {
        cv.font = Arc::new(font);
    }
    let u = Units {
        font_size: cv.font.size,
        root_font_size,
    };
    // currentcolor-dependent initial values follow the element's colour.
    cv.text_decoration_color = cv.color;
    for side in [
        &mut cv.border.top,
        &mut cv.border.right,
        &mut cv.border.bottom,
        &mut cv.border.left,
    ] {
        side.color = cv.color;
        side.width = 3.0;
    }
    let current = cv.color;
    for (k, v) in decls {
        let lv = v.trim().to_ascii_lowercase();
        let lv = lv.as_str();
        match k.as_str() {
            "display" => {
                if let Some(d) = parse_display(lv) {
                    cv.display = d;
                }
            }
            "position" => {
                cv.position = match lv {
                    "relative" => Position::Relative,
                    "absolute" => Position::Absolute,
                    "fixed" => Position::Fixed,
                    "sticky" => Position::Sticky,
                    _ => Position::Static,
                }
            }
            "float" => {
                cv.float = match lv {
                    "left" => Float::Left,
                    "right" => Float::Right,
                    _ => Float::None,
                }
            }
            "clear" => {
                cv.clear = match lv {
                    "left" => Clear::Left,
                    "right" => Clear::Right,
                    "both" => Clear::Both,
                    _ => Clear::None,
                }
            }
            "box-sizing" => {
                cv.box_sizing = if lv == "border-box" {
                    BoxSizing::BorderBox
                } else {
                    BoxSizing::ContentBox
                }
            }
            "overflow" | "overflow-x" | "overflow-y" => {
                let o = match lv {
                    "hidden" => Overflow::Hidden,
                    "clip" => Overflow::Clip,
                    "scroll" => Overflow::Scroll,
                    "auto" => Overflow::Auto,
                    _ => Overflow::Visible,
                };
                if k != "overflow-y" {
                    cv.overflow_x = o;
                }
                if k != "overflow-x" {
                    cv.overflow_y = o;
                }
            }
            "top" | "right" | "bottom" | "left" => {
                if let Some(x) = parse_lpa(lv, &u) {
                    match k.as_str() {
                        "top" => cv.inset.top = x,
                        "right" => cv.inset.right = x,
                        "bottom" => cv.inset.bottom = x,
                        _ => cv.inset.left = x,
                    }
                }
            }
            "z-index" => cv.z_index = lv.parse::<i32>().ok(),
            "width" => cv.width = parse_size(lv, &u).unwrap_or(cv.width),
            "height" => cv.height = parse_size(lv, &u).unwrap_or(cv.height),
            "min-width" => cv.min_width = parse_size(lv, &u).unwrap_or(cv.min_width),
            "min-height" => cv.min_height = parse_size(lv, &u).unwrap_or(cv.min_height),
            "max-width" => cv.max_width = parse_max(lv, &u).unwrap_or(cv.max_width),
            "max-height" => cv.max_height = parse_max(lv, &u).unwrap_or(cv.max_height),
            "margin" => {
                let vals: Option<Vec<_>> =
                    tokens(lv).into_iter().map(|t| parse_lpa(t, &u)).collect();
                if let Some((t, r, b, l)) = vals.as_deref().and_then(four) {
                    cv.margin = Sides {
                        top: t,
                        right: r,
                        bottom: b,
                        left: l,
                    };
                }
            }
            "margin-top" | "margin-right" | "margin-bottom" | "margin-left" => {
                if let Some(x) = parse_lpa(lv, &u) {
                    match &k[7..] {
                        "top" => cv.margin.top = x,
                        "right" => cv.margin.right = x,
                        "bottom" => cv.margin.bottom = x,
                        _ => cv.margin.left = x,
                    }
                }
            }
            "padding" => {
                let vals: Option<Vec<_>> =
                    tokens(lv).into_iter().map(|t| parse_lp(t, &u)).collect();
                if let Some((t, r, b, l)) = vals.as_deref().and_then(four) {
                    cv.padding = Sides {
                        top: t,
                        right: r,
                        bottom: b,
                        left: l,
                    };
                }
            }
            "padding-top" | "padding-right" | "padding-bottom" | "padding-left" => {
                if let Some(x) = parse_lp(lv, &u) {
                    match &k[8..] {
                        "top" => cv.padding.top = x,
                        "right" => cv.padding.right = x,
                        "bottom" => cv.padding.bottom = x,
                        _ => cv.padding.left = x,
                    }
                }
            }
            "border" | "border-top" | "border-right" | "border-bottom" | "border-left" => {
                let (w, st, c) = parse_border(lv, &u, current);
                let side = BorderSide {
                    width: w.unwrap_or(3.0),
                    style: st.unwrap_or(BorderStyle::None),
                    color: c.unwrap_or(current),
                };
                match k.as_str() {
                    "border" => cv.border = Sides::all(side),
                    "border-top" => cv.border.top = side,
                    "border-right" => cv.border.right = side,
                    "border-bottom" => cv.border.bottom = side,
                    _ => cv.border.left = side,
                }
            }
            "border-width" => {
                let vals: Option<Vec<_>> = tokens(lv)
                    .into_iter()
                    .map(|t| parse_border_width(t, &u))
                    .collect();
                if let Some((t, r, b, l)) = vals.as_deref().and_then(four) {
                    cv.border.top.width = t;
                    cv.border.right.width = r;
                    cv.border.bottom.width = b;
                    cv.border.left.width = l;
                }
            }
            "border-style" => {
                let vals: Option<Vec<_>> = tokens(lv).into_iter().map(parse_border_style).collect();
                if let Some((t, r, b, l)) = vals.as_deref().and_then(four) {
                    cv.border.top.style = t;
                    cv.border.right.style = r;
                    cv.border.bottom.style = b;
                    cv.border.left.style = l;
                }
            }
            "border-color" => {
                let vals: Option<Vec<_>> = tokens(lv)
                    .into_iter()
                    .map(|t| parse_color(t, current))
                    .collect();
                if let Some((t, r, b, l)) = vals.as_deref().and_then(four) {
                    cv.border.top.color = t;
                    cv.border.right.color = r;
                    cv.border.bottom.color = b;
                    cv.border.left.color = l;
                }
            }
            "border-radius" => {
                let vals: Option<Vec<_>> =
                    tokens(lv).into_iter().map(|t| parse_lp(t, &u)).collect();
                if let Some((a, b, c, d)) = vals.as_deref().and_then(four) {
                    cv.border_radius = Corners {
                        top_left: (a, a),
                        top_right: (b, b),
                        bottom_right: (c, c),
                        bottom_left: (d, d),
                    };
                }
            }
            "vertical-align" => {
                cv.vertical_align = match lv {
                    "baseline" => VerticalAlign::Baseline,
                    "sub" => VerticalAlign::Sub,
                    "super" => VerticalAlign::Super,
                    "text-top" => VerticalAlign::TextTop,
                    "text-bottom" => VerticalAlign::TextBottom,
                    "middle" => VerticalAlign::Middle,
                    "top" => VerticalAlign::Top,
                    "bottom" => VerticalAlign::Bottom,
                    other => parse_lp(other, &u)
                        .map(VerticalAlign::LengthPercentage)
                        .unwrap_or(cv.vertical_align),
                }
            }
            "background" | "background-color" => {
                if let Some(c) = tokens(lv).into_iter().find_map(|t| parse_color(t, current)) {
                    cv.background_color = c;
                }
            }
            // `outline: <width>px <style> <color>` (solid/dashed/dotted/none/auto).
            "outline" => {
                use rustomium_style::outline::OutlineStyle;
                for t in tokens(lv) {
                    match t {
                        "none" => cv.outline.style = OutlineStyle::None,
                        "auto" => cv.outline.style = OutlineStyle::Auto,
                        "solid" => cv.outline.style = OutlineStyle::Border(BorderStyle::Solid),
                        "dashed" => cv.outline.style = OutlineStyle::Border(BorderStyle::Dashed),
                        "dotted" => cv.outline.style = OutlineStyle::Border(BorderStyle::Dotted),
                        t if t.ends_with("px") => {
                            if let Ok(v) = t.trim_end_matches("px").parse::<f32>() {
                                cv.outline.width = v;
                            }
                        }
                        t => {
                            if let Some(c) = parse_color(t, current) {
                                cv.outline.color = Some(c);
                            }
                        }
                    }
                }
            }
            "outline-offset" => {
                if let Ok(v) = lv.trim().trim_end_matches("px").parse::<f32>() {
                    cv.outline.offset = v;
                }
            }
            "opacity" => {
                if let Some(o) = parse_number(lv) {
                    cv.opacity = o.clamp(0.0, 1.0);
                }
            }
            "text-decoration" | "text-decoration-line" => {
                let mut line = TextDecorationLine::default();
                for t in tokens(lv) {
                    match t {
                        "underline" => line.underline = true,
                        "overline" => line.overline = true,
                        "line-through" => line.line_through = true,
                        "solid" => cv.text_decoration_style = TextDecorationStyle::Solid,
                        "double" => cv.text_decoration_style = TextDecorationStyle::Double,
                        "dotted" => cv.text_decoration_style = TextDecorationStyle::Dotted,
                        "dashed" => cv.text_decoration_style = TextDecorationStyle::Dashed,
                        "wavy" => cv.text_decoration_style = TextDecorationStyle::Wavy,
                        other => {
                            if let Some(c) = parse_color(other, current) {
                                cv.text_decoration_color = c;
                            }
                        }
                    }
                }
                cv.text_decoration_line = line;
            }
            "text-decoration-color" => {
                if let Some(c) = parse_color(lv, current) {
                    cv.text_decoration_color = c;
                }
            }
            "text-decoration-style" => {
                cv.text_decoration_style = match lv {
                    "double" => TextDecorationStyle::Double,
                    "dotted" => TextDecorationStyle::Dotted,
                    "dashed" => TextDecorationStyle::Dashed,
                    "wavy" => TextDecorationStyle::Wavy,
                    _ => TextDecorationStyle::Solid,
                }
            }
            "counter-reset" | "counter-increment" | "counter-set" => {
                use rustomium_style::counters::CounterEntry;
                let mut list: Vec<CounterEntry> = Vec::new();
                for t in tokens(v) {
                    if let Ok(n) = t.parse::<i32>() {
                        if let Some(last) = list.last_mut() {
                            last.value = Some(n);
                        }
                    } else if t != "none" {
                        let (name, reversed) = match t
                            .strip_prefix("reversed(")
                            .and_then(|r| r.strip_suffix(')'))
                        {
                            Some(n) => (n, true),
                            None => (t, false),
                        };
                        list.push(CounterEntry {
                            name: Arc::from(name),
                            value: None,
                            reversed,
                        });
                    }
                }
                let list = (!list.is_empty()).then(|| Arc::from(list));
                match k.as_str() {
                    "counter-reset" => cv.counter_reset = list,
                    "counter-increment" => cv.counter_increment = list,
                    _ => cv.counter_set = list,
                }
            }
            "contain" => {
                use rustomium_style::ui::Contain as C;
                let bits = lv.split_whitespace().fold(0, |b, w| {
                    b | match w {
                        "strict" => C::SIZE | C::LAYOUT | C::STYLE | C::PAINT,
                        "content" => C::LAYOUT | C::STYLE | C::PAINT,
                        "size" => C::SIZE,
                        "inline-size" => C::INLINE_SIZE,
                        "layout" => C::LAYOUT,
                        "style" => C::STYLE,
                        "paint" => C::PAINT,
                        _ => 0,
                    }
                });
                cv.contain = C::from_bits(bits);
            }
            "content-visibility" => {
                use rustomium_style::ui::ContentVisibility as V;
                cv.content_visibility = match lv.trim() {
                    "auto" => V::Auto,
                    "hidden" => V::Hidden,
                    _ => V::Visible,
                };
            }
            "container-type" => {
                use rustomium_style::container::ContainerType;
                cv.container.ty = match lv.trim() {
                    "size" => ContainerType::Size,
                    "inline-size" => ContainerType::InlineSize,
                    _ => ContainerType::Normal,
                };
            }
            "content" => {
                if let Some(c) = parse_content(v) {
                    cv.content = c;
                }
            }
            "line-height" => {
                cv.line_height = if lv == "normal" {
                    LineHeight::Normal
                } else if let Some(n) = parse_number(lv) {
                    LineHeight::Number(n)
                } else if let Some(l) = parse_lp(lv, &u) {
                    LineHeight::Length(l.resolve(cv.font.size))
                } else {
                    cv.line_height
                }
            }
            "text-align" => {
                cv.text_align = match lv {
                    "left" => TextAlign::Left,
                    "right" => TextAlign::Right,
                    "center" => TextAlign::Center,
                    "justify" => TextAlign::Justify,
                    "end" => TextAlign::End,
                    _ => TextAlign::Start,
                }
            }
            "text-indent" => cv.text_indent = parse_lp(lv, &u).unwrap_or(cv.text_indent),
            "direction" => {
                cv.direction = if lv == "rtl" {
                    Direction::Rtl
                } else {
                    Direction::Ltr
                }
            }
            "white-space" => {
                let (c, w) = match lv {
                    "pre" => (WhiteSpaceCollapse::Preserve, TextWrapMode::Nowrap),
                    "nowrap" => (WhiteSpaceCollapse::Collapse, TextWrapMode::Nowrap),
                    "pre-wrap" => (WhiteSpaceCollapse::Preserve, TextWrapMode::Wrap),
                    "pre-line" => (WhiteSpaceCollapse::PreserveBreaks, TextWrapMode::Wrap),
                    "break-spaces" => (WhiteSpaceCollapse::BreakSpaces, TextWrapMode::Wrap),
                    _ => (WhiteSpaceCollapse::Collapse, TextWrapMode::Wrap),
                };
                cv.white_space_collapse = c;
                cv.text_wrap_mode = w;
            }
            "word-break" => {
                use rustomium_style::ui::WordBreak;
                cv.word_break = match lv {
                    "break-all" => WordBreak::BreakAll,
                    "keep-all" => WordBreak::KeepAll,
                    "break-word" => WordBreak::BreakWord,
                    _ => WordBreak::Normal,
                }
            }
            "line-break" => {
                use rustomium_style::ui::LineBreak;
                cv.line_break = match lv {
                    "loose" => LineBreak::Loose,
                    "normal" => LineBreak::Normal,
                    "strict" => LineBreak::Strict,
                    "anywhere" => LineBreak::Anywhere,
                    _ => LineBreak::Auto,
                }
            }
            "wrap-inside" => {
                use rustomium_style::ui::WrapInside;
                cv.wrap_inside = if lv == "avoid" {
                    WrapInside::Avoid
                } else {
                    WrapInside::Auto
                }
            }
            "hyphens" => {
                use rustomium_style::ui::Hyphens;
                cv.hyphens = match lv {
                    "none" => Hyphens::None,
                    "auto" => Hyphens::Auto,
                    _ => Hyphens::Manual,
                }
            }
            "overflow-wrap" | "word-wrap" => {
                cv.overflow_wrap = match lv {
                    "break-word" => OverflowWrap::BreakWord,
                    "anywhere" => OverflowWrap::Anywhere,
                    _ => OverflowWrap::Normal,
                }
            }
            "text-transform" => {
                cv.text_transform = match lv {
                    "uppercase" => TextTransform::Uppercase,
                    "lowercase" => TextTransform::Lowercase,
                    "capitalize" => TextTransform::Capitalize,
                    _ => TextTransform::None,
                }
            }
            "letter-spacing" => {
                cv.letter_spacing = if lv == "normal" {
                    0.0
                } else {
                    parse_lp(lv, &u).map_or(cv.letter_spacing, |l| l.px)
                }
            }
            "word-spacing" => {
                cv.word_spacing = if lv == "normal" {
                    0.0
                } else {
                    parse_lp(lv, &u).map_or(cv.word_spacing, |l| l.px)
                }
            }
            "visibility" => {
                cv.visibility = match lv {
                    "hidden" => Visibility::Hidden,
                    "collapse" => Visibility::Collapse,
                    _ => Visibility::Visible,
                }
            }
            "list-style-type" => {
                if let Some(t) = parse_list_type(lv) {
                    cv.list_style_type = t;
                }
            }
            "list-style-position" => {
                cv.list_style_position = if lv == "inside" {
                    ListStylePosition::Inside
                } else {
                    ListStylePosition::Outside
                }
            }
            "list-style" => {
                for t in tokens(lv) {
                    if t == "inside" {
                        cv.list_style_position = ListStylePosition::Inside;
                    } else if t == "outside" {
                        cv.list_style_position = ListStylePosition::Outside;
                    } else if let Some(ty) = parse_list_type(t) {
                        cv.list_style_type = ty;
                    }
                }
            }
            "text-overflow" => {
                use rustomium_style::truncation::{OverflowSide, TextOverflow};
                let side = |t: &str| match t {
                    "ellipsis" => OverflowSide::Ellipsis,
                    s if s.starts_with('"') => OverflowSide::String(Arc::from(s.trim_matches('"'))),
                    _ => OverflowSide::Clip,
                };
                let t = tokens(v);
                cv.text_overflow = t.first().map(|f| {
                    Arc::new(TextOverflow {
                        first: side(f),
                        second: t.get(1).map(|s| side(s)),
                    })
                });
            }
            // (The used clamp of `line-clamp: <n>`.)
            "line-clamp" => {
                cv.clamp_lines = lv.parse().unwrap_or(0);
                cv.block_ellipsis = rustomium_style::truncation::BlockEllipsis::Ellipsis;
            }
            _ => {}
        }
    }
    // Contract: border widths are 0 for `none`/`hidden`.
    for side in [
        &mut cv.border.top,
        &mut cv.border.right,
        &mut cv.border.bottom,
        &mut cv.border.left,
    ] {
        if matches!(side.style, BorderStyle::None | BorderStyle::Hidden) {
            side.width = 0.0;
        }
    }
    // Blockification of floats and absolutely positioned boxes (CSS 2 §9.7).
    if cv.float != Float::None || matches!(cv.position, Position::Absolute | Position::Fixed) {
        blockify(&mut cv);
        if matches!(cv.position, Position::Absolute | Position::Fixed) {
            cv.float = Float::None;
        }
    }
    cv
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styles_from_sheet_and_attribute() {
        let (dom, doc) = Dom::parse_html(
            "<div id=a class='x y' style='padding: 1px 2px'><p>hi</p><span>s</span></div>",
            Default::default(),
        );
        let styler = SimpleStyler::new(
            &dom,
            doc,
            "div.x { width: 50%; margin: 0 auto } #a p { color: red } span::before { content: 'b' }",
        );
        let div = dom
            .descendants(doc)
            .find(|&n| dom.is_html_element(n, "div"))
            .expect("div");
        let s = styler.element_styles(div).expect("styled");
        assert_eq!(
            s.primary.width,
            Size::LengthPercentage(LengthPercentage::percent(50.0))
        );
        assert_eq!(s.primary.margin.left, LengthPercentageAuto::Auto);
        assert_eq!(s.primary.padding.right, LengthPercentage::px(2.0));
        let p = dom
            .descendants(doc)
            .find(|&n| dom.is_html_element(n, "p"))
            .expect("p");
        let ps = styler.element_styles(p).expect("p styled");
        assert_eq!(ps.primary.color, Rgba::rgb8(255, 0, 0));
        assert_eq!(
            ps.primary.margin.top,
            LengthPercentageAuto::LengthPercentage(LengthPercentage::px(16.0))
        );
        let span = dom
            .descendants(doc)
            .find(|&n| dom.is_html_element(n, "span"))
            .expect("span");
        assert!(styler.element_styles(span).expect("span").before.is_some());
    }
}
