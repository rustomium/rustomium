//! `@page` rules (CSS Paged Media 3): the page box size and margins.
//!
//! <https://drafts.csswg.org/css-page-3/>
//!
//! Supported: the `size` and `margin` (and `margin-*`) descriptors, the
//! page selectors `:first`, `:left`, `:right` and `:blank` (blank pages
//! are never made, so `:blank` rules never apply), and rules inside
//! `@media`, `@supports` and `@layer` blocks (layer order is not taken into
//! account: later rules of equal specificity win). Named pages and the
//! page-margin boxes (`@top-center` and the like) are parsed and ignored.

use std::sync::Arc;

use rustomium_css_parser::{BlockItem, ComponentValue, parse_block_contents_from};

use crate::input::{Input, split_commas};
use crate::media::MediaContext;
use crate::stylesheet::{CssRule, Stylesheet};
use crate::values::{Context, SpecifiedLP, parse_length, parse_length_percentage};

/// CSS px per inch.
const PX_PER_IN: f32 = 96.0;
/// CSS px per millimetre.
const PX_PER_MM: f32 = PX_PER_IN / 25.4;

/// A page selector of an `@page` rule.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PageSelector {
    /// A page name (named pages are not supported: such a selector never
    /// matches).
    pub name: Option<Arc<str>>,
    /// `:first`.
    pub first: bool,
    /// `:left`.
    pub left: bool,
    /// `:right`.
    pub right: bool,
    /// `:blank`.
    pub blank: bool,
}

impl PageSelector {
    /// Specificity (CSS Paged Media 3 §3.5): (name, `:first`/`:blank`,
    /// `:left`/`:right`).
    fn specificity(&self) -> (u32, u32, u32) {
        (
            u32::from(self.name.is_some()),
            u32::from(self.first) + u32::from(self.blank),
            u32::from(self.left) + u32::from(self.right),
        )
    }

    /// Whether the selector matches page `index` (0-based; the first page
    /// is a right page in a left-to-right document).
    fn matches(&self, index: usize) -> bool {
        if self.name.is_some() || self.blank {
            return false;
        }
        if self.first && index != 0 {
            return false;
        }
        let right = index.is_multiple_of(2);
        !(self.left && right || self.right && !right)
    }
}

/// The `size` descriptor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PageSize {
    /// `auto`: the user agent's page size.
    Auto,
    /// `portrait` / `landscape` alone: the user agent's size in that
    /// orientation (`true`: landscape).
    Orientation(bool),
    /// A size in CSS px (width, height), from lengths or a named size with
    /// its orientation applied.
    Size(f32, f32),
}

/// A margin value.
#[derive(Debug, Clone, PartialEq)]
pub enum PageMargin {
    /// `auto` (zero for the page box).
    Auto,
    /// A length or percentage (of the page box width for left and right,
    /// height for top and bottom).
    Value(SpecifiedLP),
}

/// One `@page` rule.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PageRule {
    /// The selectors (empty: every page).
    pub selectors: Vec<PageSelector>,
    /// `size`.
    pub size: Option<PageSize>,
    /// `margin-top`, `-right`, `-bottom`, `-left`.
    pub margin: [Option<PageMargin>; 4],
    /// The other declarations, as written (name, value), for CSSOM.
    pub declarations: Vec<(Arc<str>, Vec<ComponentValue>)>,
}

/// A named page size in millimetres (portrait).
pub fn named_size(name: &str) -> Option<(f32, f32)> {
    let mm = |w: f32, h: f32| Some((w * PX_PER_MM, h * PX_PER_MM));
    let inch = |w: f32, h: f32| Some((w * PX_PER_IN, h * PX_PER_IN));
    match name.to_ascii_lowercase().as_str() {
        "a5" => mm(148.0, 210.0),
        "a4" => mm(210.0, 297.0),
        "a3" => mm(297.0, 420.0),
        "b5" => mm(176.0, 250.0),
        "b4" => mm(250.0, 353.0),
        "jis-b5" => mm(182.0, 257.0),
        "jis-b4" => mm(257.0, 364.0),
        "letter" => inch(8.5, 11.0),
        "legal" => inch(8.5, 14.0),
        "ledger" => inch(11.0, 17.0),
        _ => None,
    }
}

/// Parses the prelude of an `@page` rule: a comma-separated list of
/// `<page-selector>`s (`None`: invalid, the rule is dropped).
pub(crate) fn parse_page_selectors(prelude: &[ComponentValue]) -> Option<Vec<PageSelector>> {
    if prelude.iter().all(ComponentValue::is_whitespace) {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    for part in split_commas(prelude) {
        let mut sel = PageSelector::default();
        let mut input = Input::new(part);
        input.skip_ws();
        // (A name, then pseudo-classes without whitespace between.)
        if let Some(ComponentValue::Token(rustomium_css_parser::Token::Ident(name), _)) =
            input.peek_raw()
        {
            sel.name = Some(Arc::from(&**name));
            input.next_raw();
        }
        let mut any = sel.name.is_some();
        while let Some(v) = input.peek_raw() {
            if v.is_whitespace() {
                input.next_raw();
                continue;
            }
            let ComponentValue::Token(rustomium_css_parser::Token::Colon, _) = v else {
                return None;
            };
            input.next_raw();
            let Some(ComponentValue::Token(rustomium_css_parser::Token::Ident(p), _)) =
                input.next_raw()
            else {
                return None;
            };
            match p.to_ascii_lowercase().as_str() {
                "first" => sel.first = true,
                "left" => sel.left = true,
                "right" => sel.right = true,
                "blank" => sel.blank = true,
                _ => return None,
            }
            any = true;
        }
        if !any {
            return None;
        }
        out.push(sel);
    }
    Some(out)
}

/// Parses the block of an `@page` rule.
pub(crate) fn parse_page_rule(
    selectors: Vec<PageSelector>,
    block: Vec<ComponentValue>,
) -> PageRule {
    let mut rule = PageRule {
        selectors,
        ..PageRule::default()
    };
    for item in parse_block_contents_from(block) {
        // (Page-margin boxes are at-rules: ignored.)
        let BlockItem::Declaration(d) = item else {
            continue;
        };
        let name = d.name.to_ascii_lowercase();
        let ok = match name.as_str() {
            "size" => parse_size(&d.value).map(|s| rule.size = Some(s)).is_some(),
            "margin" => parse_margin_shorthand(&d.value)
                .map(|m| rule.margin = m.map(Some))
                .is_some(),
            "margin-top" | "margin-right" | "margin-bottom" | "margin-left" => {
                let i = ["margin-top", "margin-right", "margin-bottom", "margin-left"]
                    .iter()
                    .position(|n| *n == name)
                    .unwrap_or(0);
                parse_one_margin(&d.value)
                    .map(|m| rule.margin[i] = Some(m))
                    .is_some()
            }
            _ => false,
        };
        if !ok {
            rule.declarations.push((Arc::from(name.as_str()), d.value));
        }
    }
    rule
}

/// `size: <length>{1,2} | auto | [<page-size> || [portrait | landscape]]`.
fn parse_size(values: &[ComponentValue]) -> Option<PageSize> {
    let mut input = Input::new(values);
    let ctx = Context::default();
    let length = |input: &mut Input<'_>| -> Option<f32> {
        match parse_length(input)? {
            SpecifiedLP::Length(l) => {
                let px = l.to_px(&ctx);
                // (Font-relative lengths use the initial font size.)
                (px.is_finite() && px > 0.0).then_some(px)
            }
            _ => None,
        }
    };
    if let Some(w) = length(&mut input) {
        let h = length(&mut input).unwrap_or(w);
        return input.is_exhausted().then_some(PageSize::Size(w, h));
    }
    let mut named = None;
    let mut orientation = None;
    while let Some(word) = input.ident() {
        let w = word.to_ascii_lowercase();
        match w.as_str() {
            "auto" if named.is_none() && orientation.is_none() => {
                return input.is_exhausted().then_some(PageSize::Auto);
            }
            "portrait" | "landscape" if orientation.is_none() => {
                orientation = Some(w == "landscape");
            }
            _ if named.is_none() => named = Some(named_size(&w)?),
            _ => return None,
        }
    }
    if !input.is_exhausted() {
        return None;
    }
    match (named, orientation) {
        (Some((w, h)), Some(true)) => Some(PageSize::Size(h.max(w), w.min(h))),
        (Some((w, h)), _) => Some(PageSize::Size(w, h)),
        (None, Some(l)) => Some(PageSize::Orientation(l)),
        (None, None) => None,
    }
}

fn parse_one_margin(values: &[ComponentValue]) -> Option<PageMargin> {
    let mut input = Input::new(values);
    let m = margin_value(&mut input)?;
    input.is_exhausted().then_some(m)
}

fn margin_value(input: &mut Input<'_>) -> Option<PageMargin> {
    if input
        .try_parse(|i| i.expect_ident("auto").then_some(()))
        .is_some()
    {
        return Some(PageMargin::Auto);
    }
    parse_length_percentage(input).map(PageMargin::Value)
}

/// `margin` with one to four values (top, right, bottom, left).
fn parse_margin_shorthand(values: &[ComponentValue]) -> Option<[PageMargin; 4]> {
    let mut input = Input::new(values);
    let mut v = Vec::new();
    while !input.is_exhausted() && v.len() < 4 {
        v.push(margin_value(&mut input)?);
    }
    if !input.is_exhausted() {
        return None;
    }
    let get = |i: usize| v.get(i).cloned();
    match v.len() {
        1 => Some([get(0)?, get(0)?, get(0)?, get(0)?]),
        2 => Some([get(0)?, get(1)?, get(0)?, get(1)?]),
        3 => Some([get(0)?, get(1)?, get(2)?, get(1)?]),
        4 => Some([get(0)?, get(1)?, get(2)?, get(3)?]),
        _ => None,
    }
}

/// The `@page` rules of `sheets` (in order) that apply for `media`.
pub fn page_rules(sheets: &[Arc<Stylesheet>], media: &MediaContext) -> Vec<Arc<PageRule>> {
    fn walk(
        rules: &[CssRule],
        sheet: &Stylesheet,
        media: &MediaContext,
        depth: u32,
        out: &mut Vec<Arc<PageRule>>,
    ) {
        if depth > 16 {
            return;
        }
        for r in rules {
            match r {
                CssRule::Page(p) => out.push(p.clone()),
                CssRule::Media(mq, inner) if mq.evaluate(media) => {
                    walk(inner, sheet, media, depth + 1, out);
                }
                CssRule::Supports(true, inner) | CssRule::LayerBlock(_, inner) => {
                    walk(inner, sheet, media, depth + 1, out);
                }
                CssRule::Import(i) => {
                    if let Some(import) = sheet.imports.get(*i)
                        && import.supports
                        && import.media.evaluate(media)
                        && let Some(s) = &import.stylesheet
                    {
                        walk(&s.rules, s, media, depth + 1, out);
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    for s in sheets {
        walk(&s.rules, s, media, 0, &mut out);
    }
    out
}

/// The used page style of one page.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PageStyle {
    /// The page size the rules ask for (`None`: `auto`, the user agent's).
    pub size: Option<PageSize>,
    /// The margins (top, right, bottom, left; `None`: not set by any rule).
    pub margin: [Option<PageMargin>; 4],
}

impl PageStyle {
    /// The margins in px for a page box of `size` (`default` where no rule
    /// sets them; `auto` is zero).
    pub fn margins_px(&self, size: (f32, f32), default: [f32; 4]) -> [f32; 4] {
        let ctx = Context {
            viewport_width: size.0,
            viewport_height: size.1,
            ..Context::default()
        };
        let mut out = default;
        for (i, m) in self.margin.iter().enumerate() {
            let basis = if i % 2 == 1 { size.0 } else { size.1 };
            out[i] = match m {
                None => default[i],
                Some(PageMargin::Auto) => 0.0,
                Some(PageMargin::Value(v)) => {
                    let lp = v.compute(&ctx);
                    let px = lp.px + lp.fraction * basis;
                    if px.is_finite() { px } else { default[i] }
                }
            };
        }
        out
    }
}

/// The page style of page `index` (0-based) from `rules` in order: each
/// descriptor from the matching rule of highest specificity, the later
/// rule among equals.
pub fn page_style(rules: &[Arc<PageRule>], index: usize) -> PageStyle {
    let mut matched: Vec<((u32, u32, u32), usize, &PageRule)> = Vec::new();
    for (order, r) in rules.iter().enumerate() {
        let spec = if r.selectors.is_empty() {
            Some((0, 0, 0))
        } else {
            r.selectors
                .iter()
                .filter(|s| s.matches(index))
                .map(PageSelector::specificity)
                .max()
        };
        if let Some(spec) = spec {
            matched.push((spec, order, r));
        }
    }
    matched.sort_by_key(|&(spec, order, _)| (spec, order));
    let mut out = PageStyle::default();
    for (_, _, r) in matched {
        if let Some(s) = r.size {
            out.size = Some(s);
        }
        for i in 0..4 {
            if let Some(m) = &r.margin[i] {
                out.margin[i] = Some(m.clone());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stylesheet::Origin;

    fn rules(css: &str, print: bool) -> Vec<Arc<PageRule>> {
        let sheet = Arc::new(Stylesheet::parse(css, Origin::Author, None));
        let media = MediaContext {
            device: crate::computed::Device {
                viewport_width: 800.0,
                viewport_height: 600.0,
                device_pixel_ratio: 1.0,
                color_scheme: crate::computed::ColorScheme::Light,
            },
            scripting: true,
            screen: None,
            print,
        };
        page_rules(&[sheet], &media)
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.05
    }

    #[test]
    fn sizes() {
        let s = |css: &str| page_style(&rules(css, true), 0).size;
        assert_eq!(s("@page { size: auto }"), Some(PageSize::Auto));
        assert_eq!(
            s("@page { size: landscape }"),
            Some(PageSize::Orientation(true))
        );
        let Some(PageSize::Size(w, h)) = s("@page { size: A4 }") else {
            panic!("A4");
        };
        assert!(close(w, 793.7) && close(h, 1122.5), "{w} {h}");
        let Some(PageSize::Size(w, h)) = s("@page { size: letter landscape }") else {
            panic!("letter");
        };
        assert!(close(w, 1056.0) && close(h, 816.0));
        assert_eq!(
            s("@page { size: 4in 6in }"),
            Some(PageSize::Size(384.0, 576.0))
        );
        assert_eq!(
            s("@page { size: 100px }"),
            Some(PageSize::Size(100.0, 100.0))
        );
        // Invalid values are ignored.
        assert_eq!(s("@page { size: A4 A5 }"), None);
        assert_eq!(s("@page { size: -1in }"), None);
        assert_eq!(s("@page { size: 10% }"), None);
    }

    #[test]
    fn margins_and_selectors() {
        let r = rules(
            "@page { margin: 1in 2cm } @page :first { margin-top: 10% } \
             @page :left { margin-left: auto } @page foo { margin: 0 }",
            true,
        );
        let first = page_style(&r, 0).margins_px((800.0, 1000.0), [5.0; 4]);
        assert!(close(first[0], 100.0), "{first:?}");
        assert!(close(first[1], 75.59) && close(first[2], 96.0));
        let second = page_style(&r, 1).margins_px((800.0, 1000.0), [5.0; 4]);
        assert!(close(second[0], 96.0) && second[3] == 0.0, "{second:?}");
        let third = page_style(&r, 2).margins_px((800.0, 1000.0), [5.0; 4]);
        assert!(close(third[3], 75.59), "{third:?}");
        // Defaults where nothing is set.
        assert_eq!(
            page_style(&[], 0).margins_px((1.0, 1.0), [7.0; 4]),
            [7.0; 4]
        );
    }

    #[test]
    fn media_and_invalid_preludes() {
        assert_eq!(rules("@media print { @page { size: a5 } }", true).len(), 1);
        assert!(rules("@media screen { @page { size: a5 } }", true).is_empty());
        assert!(rules("@media print { @page { size: a5 } }", false).is_empty());
        assert!(rules("@page :nope { size: a5 }", true).is_empty());
        assert!(rules("@page : first { size: a5 }", true).is_empty());
        assert_eq!(rules("@page :first, :left { size: a5 }", true).len(), 1);
    }
}
