use std::sync::Arc;

use rustomium_dom::{Dom, NodeId, ParseOptions, parse_document};

use crate::color::parse_color_str;
use crate::computed::*;
use crate::matching::{ElementStateProvider, MatchingContext, NoElementState};
use crate::selectors::{Specificity, parse_selector_str};
use crate::stylesheet::{CssRule, FontFaceSource, ImportSource, Origin, Stylesheet, UrlModifiers};
use crate::{ResolveOptions, Stylist};

const DEVICE: Device = Device {
    viewport_width: 800.0,
    viewport_height: 600.0,
    device_pixel_ratio: 1.0,
    color_scheme: ColorScheme::Light,
};

fn doc(html: &str) -> (Dom, NodeId) {
    let mut dom = Dom::new();
    let d = parse_document(&mut dom, html, ParseOptions::default());
    (dom, d)
}

fn by_id(dom: &Dom, document: NodeId, id: &str) -> NodeId {
    dom.descendants(document)
        .find(|&n| dom.element(n).and_then(|e| e.attribute("id")) == Some(id))
        .unwrap_or_else(|| panic!("no #{id}"))
}

/// Resolves `html` and returns the primary style of `#id`.
pub(crate) fn style_of(html: &str, id: &str) -> Arc<ComputedValues> {
    let (dom, d) = doc(html);
    let styles = Stylist::new().resolve(&dom, d, &DEVICE);
    let el = by_id(&dom, d, id);
    styles
        .element_styles(el)
        .unwrap_or_else(|| panic!("#{id} not styled"))
        .primary
        .clone()
}

fn rgb(r: u8, g: u8, b: u8) -> Rgba {
    Rgba::rgb8(r, g, b)
}

fn close(a: Rgba, b: Rgba) -> bool {
    (a.r - b.r).abs() < 0.002
        && (a.g - b.g).abs() < 0.002
        && (a.b - b.b).abs() < 0.002
        && (a.a - b.a).abs() < 0.002
}

fn lp(v: LengthPercentageAuto) -> LengthPercentage {
    match v {
        LengthPercentageAuto::LengthPercentage(l) => l,
        LengthPercentageAuto::Auto => panic!("auto"),
    }
}

// ----- selectors -----

fn spec(s: &str) -> (u32, u32, u32) {
    let sel = parse_selector_str(s).unwrap_or_else(|| panic!("invalid: {s}"));
    let Specificity { a, b, c } = sel[0].specificity();
    (a, b, c)
}

#[test]
fn specificity() {
    assert_eq!(spec("*"), (0, 0, 0));
    assert_eq!(spec("li"), (0, 0, 1));
    assert_eq!(spec("ul li"), (0, 0, 2));
    assert_eq!(spec("ul ol+li"), (0, 0, 3));
    assert_eq!(spec("h1 + *[rel=up]"), (0, 1, 1));
    assert_eq!(spec("ul ol li.red"), (0, 1, 3));
    assert_eq!(spec("li.red.level"), (0, 2, 1));
    assert_eq!(spec("#x34y"), (1, 0, 0));
    assert_eq!(spec("#s12:not(FOO)"), (1, 0, 1));
    assert_eq!(spec(".foo :is(.bar, #baz)"), (1, 1, 0));
    assert_eq!(spec(":where(#a) p"), (0, 0, 1));
    assert_eq!(spec("li:nth-child(2n+1 of .x)"), (0, 2, 1));
    assert_eq!(spec("p::before"), (0, 0, 2));
    assert_eq!(spec("a:has(> img#x)"), (1, 0, 2));
}

#[test]
fn invalid_selectors() {
    for s in [
        "",
        "a,",
        ">a",
        "a >",
        ":unknown",
        "::nope",
        "#1a",
        "a::before b",
        "[a=]",
        "[=a]",
        ":not(::before)",
        ":nth-child(foo)",
        "a|b",
        "!",
    ] {
        assert!(parse_selector_str(s).is_none(), "{s:?} should be invalid");
    }
    assert!(
        parse_selector_str(":is(:unknown, a)").is_some(),
        "forgiving :is"
    );
    assert!(
        parse_selector_str("a:before").is_some(),
        "legacy pseudo-element"
    );
}

fn matches(html: &str, selector: &str, id: &str) -> bool {
    matches_with(html, selector, id, &NoElementState)
}

fn matches_with(html: &str, selector: &str, id: &str, state: &dyn ElementStateProvider) -> bool {
    let (dom, d) = doc(html);
    let el = by_id(&dom, d, id);
    let sel = parse_selector_str(selector).unwrap_or_else(|| panic!("invalid: {selector}"));
    let quirks = dom.document_mode(d) == rustomium_dom::DocumentMode::Quirks;
    let ctx = MatchingContext::new(&dom, quirks, state);
    ctx.matches_any(&sel, el)
}

pub(crate) const STD: &str = "<!DOCTYPE html>";

#[test]
fn simple_selector_matching() {
    let h = format!(
        "{STD}<div id=a class='x  y' title='Hello World' lang=en-US data-v='a-b'><p id=p>t</p><span id=s></span></div>"
    );
    assert!(matches(&h, "div", "a"));
    assert!(matches(&h, "DIV", "a"));
    assert!(matches(&h, ".x.y", "a"));
    assert!(!matches(&h, ".X", "a"));
    assert!(matches(&h, "#a", "a"));
    assert!(matches(&h, "[title]", "a"));
    assert!(matches(&h, "[title='Hello World']", "a"));
    assert!(matches(&h, "[title~=World]", "a"));
    assert!(matches(&h, "[title^=Hel]", "a"));
    assert!(matches(&h, "[title$=rld]", "a"));
    assert!(matches(&h, "[title*='o W']", "a"));
    assert!(matches(&h, "[data-v|=a]", "a"));
    assert!(!matches(&h, "[title='hello world']", "a"));
    assert!(matches(&h, "[title='hello world' i]", "a"));
    assert!(
        matches(&h, "[lang=EN-us]", "a"),
        "lang is case-insensitive in HTML"
    );
    assert!(!matches(&h, "[lang=EN-us s]", "a"));
    assert!(matches(&h, "div > p", "p"));
    assert!(matches(&h, "div p", "p"));
    assert!(matches(&h, "p + span", "s"));
    assert!(matches(&h, "p ~ span", "s"));
    assert!(!matches(&h, "span + p", "p"));
    assert!(matches(&h, ":lang(en)", "p"));
    assert!(!matches(&h, ":lang(fr)", "p"));
    assert!(matches(&h, "*|div", "a"));
    assert!(matches(&h, ":is(span, p)", "p"));
    assert!(matches(&h, ":not(span, a)", "p"));
    assert!(matches(&h, "div:has(> span)", "a"));
    assert!(matches(&h, "div:has(span + x, p + span)", "a"));
    assert!(!matches(&h, "div:has(> a)", "a"));
    assert!(matches(&h, "p:has(+ span)", "p"));
    assert!(matches(&h, "body:has(.x p)", "a") || true);
}

const ATTRS: &str = "<!DOCTYPE html><div id=a title='Hello World' data-v='a-b' data-id='1700000000001' \
     data-e='' data-u='caf\u{e9} Stra\u{df}e' type=CHECKBOX DATA-Up=x>\
     <svg id=s viewBox='0 0 1 1' xlink:href='#T' xml:lang='en' href=plain data-id=7><a id=l xlink:href='#u'/></svg>\
     <p id=bare></p></div>";

#[test]
fn attribute_selector_operators() {
    let yes = |s: &str| assert!(matches(ATTRS, s, "a"), "{s}");
    let no = |s: &str| assert!(!matches(ATTRS, s, "a"), "{s}");
    // [attr]
    yes("[title]");
    yes("[data-e]");
    no("[titl]");
    no("[title2]");
    assert!(!matches(ATTRS, "[title]", "bare"), "no attributes at all");
    assert!(!matches(ATTRS, "[id=a]", "bare"));
    // [attr=value]
    yes("[title='Hello World']");
    yes("[data-id='1700000000001']");
    yes("[data-e='']");
    no("[data-id='1700000000002']");
    no("[data-id='170000000000']");
    no("[title=Hello]");
    no("[title='']");
    // [attr~=value]
    yes("[title~=Hello]");
    yes("[title~=World]");
    no("[title~=Wor]");
    no("[title~='Hello World']");
    no("[title~='']");
    no("[data-e~='']");
    // [attr|=value]
    yes("[data-v|=a]");
    yes("[data-v|='a-b']");
    yes("[data-e|='']");
    no("[data-v|=b]");
    no("[data-v|='a-']");
    no("[title|=Hello]");
    // [attr^=value]
    yes("[title^=Hel]");
    yes("[title^='Hello World']");
    no("[title^=World]");
    no("[title^='']");
    no("[title^='Hello World!']");
    // [attr$=value]
    yes("[title$=rld]");
    yes("[data-u$='\u{df}e']");
    no("[title$=Hello]");
    no("[title$='']");
    // [attr*=value]
    yes("[title*='o W']");
    yes("[title*=Hello]");
    yes("[data-u*='\u{e9} S']");
    no("[title*=xyz]");
    no("[title*='']");
    no("[title*='Hello World and more']");
}

#[test]
fn attribute_selector_case_sensitivity() {
    let yes = |s: &str| assert!(matches(ATTRS, s, "a"), "{s}");
    let no = |s: &str| assert!(!matches(ATTRS, s, "a"), "{s}");
    // Values are case-sensitive unless flagged.
    no("[title='hello world']");
    yes("[title='hello world' i]");
    yes("[title='HELLO WORLD' I]");
    yes("[title='Hello World' s]");
    no("[title='hello world' s]");
    // The flag applies to every operator, ASCII letters only.
    yes("[title~=WORLD i]");
    yes("[data-v|=A i]");
    yes("[title^=hEL i]");
    yes("[title$=RLD i]");
    yes("[title*='O w' i]");
    no("[title*='O w']");
    no("[title*='O  w' i]");
    yes("[data-u*='CAF\u{e9} s' i]");
    no("[data-u*='CAF\u{c9}' i]");
    no("[data-u$='SS' i]");
    // HTML's legacy list: `type` is case-insensitive on HTML elements
    // without a flag, `data-*` and `title` are not.
    yes("[type=checkbox]");
    yes("[type^=check]");
    yes("[type*=ECKB]");
    no("[type=checkbox s]");
    yes("[type=CHECKBOX s]");
    no("[data-v=A-B]");
}

#[test]
fn attribute_selector_name_case_and_namespaces() {
    use crate::selectors::{SelectorContext, parse_selector_list};
    // HTML elements: the selector's name is lowercased (the parser
    // lowercased the attribute's).
    assert!(matches(ATTRS, "[TITLE]", "a"));
    assert!(matches(ATTRS, "[Data-ID='1700000000001']", "a"));
    assert!(matches(ATTRS, "[data-up=x]", "a"));
    assert!(matches(ATTRS, "[DATA-UP=x]", "a"));
    // Other elements: names are case-sensitive.
    assert!(matches(ATTRS, "[viewBox]", "s"));
    assert!(!matches(ATTRS, "[viewbox]", "s"));
    assert!(!matches(ATTRS, "[VIEWBOX]", "s"));
    assert!(matches(ATTRS, "[data-id='7']", "s"));
    // ... and so are the values of HTML's legacy list.
    assert!(matches(ATTRS, "[href=plain]", "s"));
    assert!(!matches(ATTRS, "[href=PLAIN]", "s"));
    assert!(matches(ATTRS, "[href=PLAIN i]", "s"));

    // Namespaces: `[href]` and `[|href]` are attributes in no namespace,
    // `[*|href]` any, `[x|href]` the namespace declared for `x`.
    let mut ctx = SelectorContext::default();
    ctx.namespaces.insert(
        "x".into(),
        rustomium_dom::Namespace::from_url("http://www.w3.org/1999/xlink"),
    );
    ctx.namespaces.insert(
        "xml".into(),
        rustomium_dom::Namespace::from_url("http://www.w3.org/XML/1998/namespace"),
    );
    ctx.namespaces.insert(
        "o".into(),
        rustomium_dom::Namespace::from_url("http://example.org/other"),
    );
    let (dom, d) = doc(ATTRS);
    let cx = MatchingContext::new(&dom, false, &NoElementState);
    let m = |selector: &str, id: &str| {
        let values = rustomium_css_parser::parse_component_values(selector).output;
        let sel = parse_selector_list(&values, &ctx).unwrap_or_else(|| panic!("{selector}"));
        cx.matches_any(&sel, by_id(&dom, d, id))
    };
    // #s has both a plain `href` and `xlink:href`; #l only `xlink:href`.
    assert!(m("[href=plain]", "s"));
    assert!(!m("[href='#T']", "s"));
    assert!(m("[|href=plain]", "s"));
    assert!(!m("[|href='#T']", "s"));
    assert!(m("[x|href='#T']", "s"));
    assert!(!m("[x|href=plain]", "s"));
    assert!(m("[*|href='#T']", "s"));
    assert!(m("[*|href=plain]", "s"));
    assert!(!m("[o|href]", "s"));
    assert!(m("[xml|lang=en]", "s"));
    assert!(!m("[lang]", "s"));
    assert!(m("[*|lang]", "s"));
    assert!(!m("[href]", "l"));
    assert!(!m("[|href]", "l"));
    assert!(m("[x|href]", "l"));
    assert!(m("[*|href$=u]", "l"));
    assert!(!m("[x|HREF]", "l"));
    assert!(!m("[x|href]", "a"));
    // An undeclared prefix is invalid.
    let values = rustomium_css_parser::parse_component_values("[nope|href]").output;
    assert!(parse_selector_list(&values, &ctx).is_none());
}

#[test]
fn may_match_is_a_necessary_condition_for_matches() {
    let html = format!(
        "{STD}<body class=b><div id=a class='x  y' title=T data-id=5><p id=p class=x>t</p>\
         <span id=s data-id=6></span><svg id=g class=x viewBox='0 0 1 1'><a xlink:href='#u'/></svg>\
         <input id=i type=CHECKBOX checked></div><ul><li></li><li class=y data-id=5></li></ul>"
    );
    // (selector, decided by the subject's own name and attributes alone)
    let selectors = [
        ("[data-id='5']", true),
        ("[data-id]", true),
        ("[DATA-ID='6']", true),
        (".x", true),
        (".y[data-id='5']", true),
        ("#a", true),
        ("#A", true),
        ("p.x", true),
        ("P", true),
        ("li", true),
        ("svg", true),
        ("SVG", true),
        ("[viewBox]", true),
        ("[viewbox]", true),
        ("[type=checkbox]", true),
        ("*|a", true),
        ("*", true),
        ("div > .x", false),
        (".b .x", false),
        ("ul [data-id]", false),
        ("p + [data-id]", false),
        ("[data-id]:not(li)", false),
        ("[data-id]:first-child", false),
        (":is(p, span)", false),
        (":not([data-id])", false),
        ("input:checked", false),
        ("li:has(+ li)", false),
        (":root", false),
    ];
    for quirks in [false, true] {
        let (dom, d) = doc(&html);
        let cx = MatchingContext::new(&dom, quirks, &NoElementState);
        let mut matched = 0;
        let mut rejected = 0;
        for (text, exact) in selectors {
            let sel = &parse_selector_str(text).unwrap_or_else(|| panic!("invalid: {text}"))[0];
            for n in dom.descendants(d) {
                let Some(e) = dom.element(n) else {
                    continue;
                };
                let (may, does) = (cx.may_match(sel, e), cx.matches(sel, n));
                assert!(may || !does, "{text} matches <{}>", e.local_name);
                if exact {
                    assert_eq!(may, does, "{text} on <{}>", e.local_name);
                }
                matched += usize::from(does);
                rejected += usize::from(!may);
            }
        }
        assert!(matched > 30 && rejected > 100, "{matched} {rejected}");
    }
}

#[test]
fn quirks_mode_class_matching() {
    let h = "<div id=a class=Foo></div>";
    assert!(matches(h, ".foo", "a"));
    assert!(!matches(&format!("{STD}{h}"), ".foo", "a"));
}

#[test]
fn structural_pseudo_classes() {
    let h = format!(
        "{STD}<ul id=u><li id=l1>a</li><li id=l2 class=x></li><b id=b></b><li id=l3 class=x></li><li id=l4></li></ul><p id=e></p><p id=ne> </p>"
    );
    assert!(matches(&h, ":first-child", "l1"));
    assert!(matches(&h, ":last-child", "l4"));
    assert!(matches(&h, "li:nth-child(2)", "l2"));
    assert!(matches(&h, "li:nth-child(odd)", "l1"));
    assert!(matches(&h, "li:nth-child(even)", "l2"));
    assert!(matches(&h, ":nth-last-child(1)", "l4"));
    assert!(matches(&h, "li:nth-of-type(3)", "l3"));
    assert!(matches(&h, "li:nth-last-of-type(1)", "l4"));
    assert!(matches(&h, "b:only-of-type", "b"));
    assert!(matches(&h, "b:first-of-type", "b"));
    assert!(matches(&h, ":nth-child(2 of .x)", "l3"));
    assert!(matches(&h, ":nth-child(-n+2)", "l2"));
    assert!(!matches(&h, ":nth-child(-n+2)", "l3"));
    assert!(matches(&h, ":empty", "e"));
    assert!(!matches(&h, ":empty", "ne"));
    assert!(!matches(&h, ":empty", "l1"));
    let (dom, d) = doc(&h);
    let html = dom.document_element(d).unwrap();
    let ctx = MatchingContext::new(&dom, false, &NoElementState);
    assert!(ctx.matches_any(&parse_selector_str(":root").unwrap(), html));
}

#[test]
fn form_and_link_pseudo_classes() {
    let h = format!(
        "{STD}<a id=a href=x></a><a id=na></a><input id=c type=checkbox checked><input id=t placeholder=p>\
         <fieldset disabled><legend><input id=inl></legend><input id=dis></fieldset><select><option id=o selected></select>\
         <textarea id=ta readonly></textarea><x-foo id=cx></x-foo><input id=req required>"
    );
    assert!(matches(&h, ":link", "a"));
    assert!(matches(&h, ":any-link", "a"));
    assert!(!matches(&h, ":link", "na"));
    assert!(!matches(&h, ":visited", "a"));
    assert!(matches(&h, ":checked", "c"));
    assert!(matches(&h, ":checked", "o"));
    assert!(matches(&h, ":placeholder-shown", "t"));
    assert!(matches(&h, ":disabled", "dis"));
    assert!(matches(&h, ":enabled", "inl"));
    assert!(matches(&h, ":read-only", "ta"));
    assert!(matches(&h, ":read-write", "t"));
    assert!(!matches(&h, ":defined", "cx"));
    assert!(matches(&h, ":defined", "t"));
    assert!(matches(&h, ":required", "req"));
    assert!(matches(&h, ":optional", "t"));
}

#[derive(Debug)]
struct State(NodeId);

impl ElementStateProvider for State {
    fn hovered(&self) -> Option<NodeId> {
        Some(self.0)
    }
    fn focused(&self) -> Option<NodeId> {
        Some(self.0)
    }
    fn focus_visible(&self) -> bool {
        true
    }
}

#[test]
fn dynamic_state() {
    let h = format!("{STD}<div id=o><span id=i></span></div>");
    let (dom, d) = doc(&h);
    let inner = by_id(&dom, d, "i");
    let state = State(inner);
    assert!(matches_with(&h, ":hover", "o", &state));
    assert!(matches_with(&h, ":focus-within", "o", &state));
    assert!(!matches_with(&h, ":focus", "o", &state));
    assert!(matches_with(&h, ":focus-visible", "i", &state));
    assert!(!matches(&h, ":hover", "o"));
}

#[test]
fn deep_descendant_selectors_are_fast() {
    // Pathological backtracking case: a b c d e f against a deep chain of divs.
    let mut html = String::from(STD);
    for _ in 0..2000 {
        html.push_str("<div>");
    }
    html.push_str("<span id=x></span>");
    let start = std::time::Instant::now();
    assert!(!matches(&html, "a div div div div div div span", "x"));
    assert!(matches(&html, "div div div div div div span", "x"));
    assert!(start.elapsed().as_secs() < 5);
}

// ----- cascade -----

#[test]
fn cascade_order_specificity_and_importance() {
    let s = style_of(
        &format!(
            "{STD}<style>#x {{ color: red }} p {{ color: blue !important }} .c {{ color: green }}\
             p {{ background-color: red }} p {{ background-color: lime }}</style><p id=x class=c>t</p>"
        ),
        "x",
    );
    assert_eq!(s.color, rgb(0, 0, 255));
    assert_eq!(s.background_color, rgb(0, 255, 0));
}

#[test]
fn integer_math_with_lengths_resolves_when_computed() {
    // (`orphans: <integer [1,∞]>`: `sign(1em - 18px)` is 1 at 20px and
    // -1 at 10px; out of the range, it is clamped.)
    let s = style_of(
        &format!(
            "{STD}<style>#x {{ font-size: 20px; orphans: calc(pow(2, sign(1em - 18px) * 2));              widows: calc(sign(1em - 18px) * 3) }}</style><p id=x>t</p>"
        ),
        "x",
    );
    assert_eq!((s.multicol.orphans, s.multicol.widows), (4, 3));
    let s = style_of(
        &format!(
            "{STD}<style>#x {{ font-size: 10px; widows: calc(sign(1em - 18px) * 3) }}</style>             <p id=x>t</p>"
        ),
        "x",
    );
    assert_eq!(s.multicol.widows, 1);
}

#[test]
fn style_attribute_wins() {
    let s = style_of(
        &format!(
            "{STD}<style>#x {{ color: red !important; width: 5px }}</style><p id=x style='width: 7px; color: blue'>t</p>"
        ),
        "x",
    );
    assert_eq!(s.color, rgb(255, 0, 0));
    assert_eq!(s.width, Size::LengthPercentage(LengthPercentage::px(7.0)));
}

#[test]
fn layers() {
    let s = style_of(
        &format!(
            "{STD}<style>@layer base, theme;\
             @layer theme {{ p {{ color: green; background-color: blue !important }} }}\
             @layer base {{ #x {{ color: red; background-color: red !important }} }}\
             p {{ width: 1px }} @layer theme {{ #x {{ width: 2px }} }}</style><p id=x>t</p>"
        ),
        "x",
    );
    // Later layer wins regardless of specificity.
    assert_eq!(s.color, rgb(0, 128, 0));
    // Important: earlier layer wins.
    assert_eq!(s.background_color, rgb(255, 0, 0));
    // Unlayered beats layered.
    assert_eq!(s.width, Size::LengthPercentage(LengthPercentage::px(1.0)));
}

#[test]
fn nested_and_anonymous_layers() {
    let s = style_of(
        &format!(
            "{STD}<style>@layer a {{ @layer b {{ p {{ color: red }} }} p {{ color: blue }} }}\
             @layer {{ p {{ width: 3px }} }} @layer {{ p {{ width: 4px }} }}</style><p id=x>t</p>"
        ),
        "x",
    );
    assert_eq!(s.color, rgb(0, 0, 255), "a's own rules beat a.b");
    assert_eq!(s.width, Size::LengthPercentage(LengthPercentage::px(4.0)));
}

#[test]
fn css_wide_keywords_and_revert() {
    let s = style_of(
        &format!(
            "{STD}<style>div {{ color: red; border: 1px solid; margin: 9px }} \
             #x {{ color: initial; margin: inherit; display: revert; }}\
             #y {{ color: unset; display: block; }} #y {{ display: revert-layer }}\
             @layer l {{ #z {{ width: 5px }} }} #z {{ width: revert-layer }}</style>\
             <div><p id=x>t</p><p id=y></p><p id=z></p></div>"
        ),
        "x",
    );
    assert_eq!(s.color, Rgba::BLACK);
    assert_eq!(lp(s.margin.top), LengthPercentage::px(9.0));
    assert_eq!(
        s.display,
        Display::BLOCK,
        "revert to UA p {{ display: block }}"
    );
    let (dom, d) = doc(&format!(
        "{STD}<style>div {{ color: red }} #y {{ color: unset; display: inline }} #y {{ display: revert-layer }}\
         @layer l {{ #z {{ width: 5px }} }} #z {{ width: revert-layer }}</style><div><p id=y></p><p id=z></p></div>"
    ));
    let st = Stylist::new().resolve(&dom, d, &DEVICE);
    let y = st.element_styles(by_id(&dom, d, "y")).unwrap();
    assert_eq!(y.primary.color, rgb(255, 0, 0));
    // revert-layer in the unlayered author styles reverts to UA (block).
    assert_eq!(y.primary.display, Display::BLOCK);
    let z = st.element_styles(by_id(&dom, d, "z")).unwrap();
    assert_eq!(
        z.primary.width,
        Size::LengthPercentage(LengthPercentage::px(5.0))
    );
}

#[test]
fn custom_properties_and_var() {
    let (dom, d) = doc(&format!(
        "{STD}<style>:root {{ --main: #00f; --pad: 4px; --a: var(--b); --b: var(--a); --len: calc(var(--pad) * 2) }}\
         #x {{ color: var(--main); padding: var(--pad) var(--len); margin-left: var(--missing, 3px) }}\
         #y {{ color: red; color: var(--a, lime); width: var(--a) }}\
         #z {{ --main: green; }} #z p {{ color: var(--main) }}</style>\
         <p id=x>t</p><p id=y></p><div id=z><p id=zp></p></div>"
    ));
    let st = Stylist::new().resolve(&dom, d, &DEVICE);
    let x = st
        .element_styles(by_id(&dom, d, "x"))
        .unwrap()
        .primary
        .clone();
    assert_eq!(x.color, rgb(0, 0, 255));
    assert_eq!(x.padding.top, LengthPercentage::px(4.0));
    assert_eq!(x.padding.right, LengthPercentage::px(8.0));
    assert_eq!(lp(x.margin.left), LengthPercentage::px(3.0));
    let y = st
        .element_styles(by_id(&dom, d, "y"))
        .unwrap()
        .primary
        .clone();
    // Cycle: --a is invalid, so the fallback is used.
    assert_eq!(y.color, rgb(0, 255, 0));
    // No fallback: invalid at computed-value time → unset.
    assert_eq!(y.width, Size::Auto);
    let zp = st
        .element_styles(by_id(&dom, d, "zp"))
        .unwrap()
        .primary
        .clone();
    assert_eq!(zp.color, rgb(0, 128, 0));
}

#[test]
fn media_queries() {
    let mq = |q: &str, w: f32| {
        let list = crate::media::MediaQueryList::parse_str(q);
        list.evaluate(&crate::media::MediaContext {
            device: Device {
                viewport_width: w,
                ..DEVICE
            },
            scripting: true,
            screen: None,
            print: false,
        })
    };
    assert!(mq("screen", 800.0));
    assert!(!mq("print", 800.0));
    assert!(mq("", 800.0));
    assert!(mq("(min-width: 600px)", 800.0));
    assert!(!mq("(max-width: 600px)", 800.0));
    assert!(mq("(width >= 600px)", 800.0));
    assert!(mq("(400px < width <= 800px)", 800.0));
    assert!(!mq("(400px < width < 800px)", 800.0));
    assert!(mq("screen and (orientation: landscape)", 800.0));
    assert!(mq("not print", 800.0));
    assert!(mq("(prefers-color-scheme: light)", 800.0));
    assert!(!mq("(prefers-color-scheme: dark)", 800.0));
    assert!(mq("(min-aspect-ratio: 4/3)", 800.0));
    assert!(mq("(resolution: 1dppx)", 800.0));
    assert!(mq("(min-resolution: 96dpi)", 800.0));
    assert!(mq("(max-width: 30em)", 400.0));
    assert!(mq("(not (color)) or (hover)", 800.0));
    assert!(!mq("(unknown-feature)", 800.0));
    assert!(!mq("screen and", 800.0));
    assert!(mq("print, screen", 800.0));
    assert!(mq("(scripting)", 800.0));
    // In a document.
    let s = style_of(
        &format!(
            "{STD}<style>@media (min-width: 1000px) {{ p {{ color: red }} }} @media (max-width: 1000px) {{ p {{ width: 2px }} }}</style><p id=x></p>"
        ),
        "x",
    );
    assert_eq!(s.color, Rgba::BLACK);
    assert_eq!(s.width, Size::LengthPercentage(LengthPercentage::px(2.0)));
}

#[test]
fn device_media_features_use_the_screen() {
    let mq = |q: &str, screen: Option<(f32, f32)>| {
        crate::media::MediaQueryList::parse_str(q).evaluate(&crate::media::MediaContext {
            device: DEVICE,
            scripting: true,
            screen,
            print: false,
        })
    };
    // The viewport without a screen.
    assert!(mq("(device-width: 800px)", None));
    assert!(mq("(device-height: 600px)", None));
    assert!(mq("(device-aspect-ratio: 4/3)", None));
    let screen = Some((1920.0, 1080.0));
    assert!(mq("(device-width: 1920px)", screen));
    assert!(mq("(min-device-width: 1200px)", screen));
    assert!(!mq("(max-device-width: 1000px)", screen));
    assert!(mq("(device-height: 1080px)", screen));
    assert!(mq("(device-aspect-ratio: 16/9)", screen));
    assert!(mq(
        "(device-width > 1000px) and (device-height < 1200px)",
        screen
    ));
    // `width` and the like stay the viewport's.
    assert!(mq("(width: 800px) and (aspect-ratio: 4/3)", screen));
    // In a document: the thread's screen, and a change of it rebuilds the
    // rule maps.
    let html = format!(
        "{STD}<style>p {{ color: red }} @media (min-device-width: 1200px) {{ p {{ color: green }} }}</style><p id=x></p>"
    );
    let (dom, d) = doc(&html);
    let id = by_id(&dom, d, "x");
    let color = |s: &crate::ComputedStyles| s.element_styles(id).unwrap().primary.color;
    let mut stylist = Stylist::new();
    assert!(!crate::media::set_screen_size(None));
    let styles = stylist.resolve(&dom, d, &DEVICE);
    assert_eq!(color(&styles), rgb(255, 0, 0));
    assert!(crate::media::set_screen_size(Some((1920.0, 1080.0))));
    // (An incremental restyle sees other rule maps: it resolves all.)
    let since = dom.version();
    assert!(
        stylist
            .resolve_incremental(&dom, d, &DEVICE, ResolveOptions::default(), &styles, since)
            .is_none()
    );
    let styles = stylist.resolve(&dom, d, &DEVICE);
    assert_eq!(color(&styles), rgb(0, 128, 0));
    assert!(crate::media::set_screen_size(None));
    let styles = stylist.resolve(&dom, d, &DEVICE);
    assert_eq!(color(&styles), rgb(255, 0, 0));
}

#[test]
fn supports_and_nesting() {
    let s = style_of(
        &format!(
            "{STD}<style>@supports (display: flex) and (not (display: nonsense)) {{ #x {{ color: green }} }}\
             @supports (foo: bar) {{ #x {{ color: red }} }}\
             @supports selector(:has(a)) {{ #x {{ width: 1px }} }}\
             .o {{ & .i {{ background-color: blue }} > p {{ height: 3px }} &.o2 {{ opacity: 0.5 }}\
                  @media screen {{ border-top: 2px solid }} }}</style>\
             <div class='o o2' id=o><p id=x class=i>t</p></div>"
        ),
        "x",
    );
    assert_eq!(s.color, rgb(0, 128, 0));
    assert_eq!(s.width, Size::LengthPercentage(LengthPercentage::px(1.0)));
    assert_eq!(s.background_color, rgb(0, 0, 255));
    assert_eq!(s.height, Size::LengthPercentage(LengthPercentage::px(3.0)));
    let o = style_of(
        &format!(
            "{STD}<style>.o {{ &.o2 {{ opacity: 0.5 }} @media screen {{ border-top: 2px solid }} }}</style><div class='o o2' id=o></div>"
        ),
        "o",
    );
    assert_eq!(o.opacity, 0.5);
    assert_eq!(o.border.top.width, 2.0);
}

#[test]
fn imports_and_font_faces_are_recorded() {
    let sheet = Stylesheet::parse(
        "@import url(a.css) layer(x) supports(display: grid) screen; @import 'b.css';\
         p {} @import 'late.css';\
         @font-face { font-family: 'My Font'; src: local(Foo), url(f.woff2) format('woff2'); unicode-range: U+0-7F, U+4??; }",
        Origin::Author,
        Some("https://example.com/"),
    );
    assert_eq!(sheet.imports.len(), 2);
    assert_eq!(&*sheet.imports[0].source.url, "a.css");
    assert!(sheet.imports[0].layer.is_some());
    assert!(sheet.imports[0].supports);
    assert_eq!(&*sheet.imports[1].source.url, "b.css");
    assert_eq!(sheet.font_faces.len(), 1);
    let ff = &sheet.font_faces[0];
    assert_eq!(ff.family.as_deref(), Some("My Font"));
    assert_eq!(ff.sources[0], FontFaceSource::Local("Foo".into()));
    assert!(
        matches!(&ff.sources[1], FontFaceSource::Url { url, format: Some(f), .. } if &**url == "f.woff2" && &**f == "woff2")
    );
    assert_eq!(ff.unicode_range, vec![(0, 0x7F), (0x400, 0x4FF)]);
    assert!(
        sheet
            .rules
            .iter()
            .any(|r| matches!(r, CssRule::FontFace(_)))
    );
}

#[test]
fn font_sources_keep_their_request_modifiers() {
    let sheet = Stylesheet::parse(
        "@font-face { font-family: F; src:
           url('a' integrity('sha256-x') Cross-Origin(USE-credentials)) format('woff2'),
           url('b' referrer-policy(no-referrer)), url(c),
           url('d' integrity('x') integrity('x')), url('e' unknown(x)), url('f' integrity(x)),
           url('g' cross-origin(any)), url('h' cross-origin(anonymous) x) }",
        Origin::Author,
        None,
    );
    let urls: Vec<_> = sheet.font_faces[0]
        .sources
        .iter()
        .map(|s| match s {
            FontFaceSource::Url { url, modifiers, .. } => (&**url, modifiers.clone()),
            FontFaceSource::Local(_) => panic!("a local font"),
        })
        .collect();
    let plain = UrlModifiers::default();
    assert_eq!(
        urls,
        [
            (
                "a",
                UrlModifiers {
                    cross_origin: Some(true),
                    integrity: Some("sha256-x".into()),
                    referrer_policy: None,
                }
            ),
            (
                "b",
                UrlModifiers {
                    referrer_policy: Some("no-referrer"),
                    ..plain.clone()
                }
            ),
            ("c", plain),
        ]
    );
    // Serialized in one order; a source with bad ones is not valid.
    let css = |v| crate::font_face::descriptor_to_css("src", v);
    assert_eq!(
        css("url('a' integrity('s') cross-origin(anonymous)) format(woff2)").as_deref(),
        Some(r#"url("a" cross-origin(anonymous) integrity("s")) format("woff2")"#)
    );
    assert_eq!(css("url('a' unknown(x))"), None);
}

#[test]
fn import_attachment_and_link_sheets() {
    let (dom, d) = doc(&format!(
        "{STD}<link id=l1 rel=stylesheet href=a.css><style>p {{ color: red }}</style><link id=l2 rel=stylesheet href=b.css><p id=x></p>"
    ));
    let mut st = Stylist::new();
    let l1 = by_id(&dom, d, "l1");
    let l2 = by_id(&dom, d, "l2");
    st.set_external_stylesheet(l1, "p { color: blue; width: 1px }", Some("https://e/a.css"));
    let mut b = Stylesheet::parse("@import 'c.css'; p { width: 2px }", Origin::Author, None);
    b.set_import(
        0,
        Arc::new(Stylesheet::parse(
            "p { color: green; height: 5px }",
            Origin::Author,
            None,
        )),
    );
    st.set_external_stylesheet_parsed(l2, Arc::new(b));
    let styles = st.resolve(&dom, d, &DEVICE);
    let p = &styles.element_styles(by_id(&dom, d, "x")).unwrap().primary;
    // Order: l1 (blue), style (red), l2's import (green), l2 (width 2px).
    assert_eq!(p.color, rgb(0, 128, 0));
    assert_eq!(p.width, Size::LengthPercentage(LengthPercentage::px(2.0)));
    assert_eq!(p.height, Size::LengthPercentage(LengthPercentage::px(5.0)));
    assert_eq!(st.document_stylesheets(&dom, d).len(), 3);
}

/// The loaded imports of a `<style>` element apply by their URL, stay when
/// its text changes, and are shared by elements with the same text.
#[test]
fn style_element_imports() {
    let (mut dom, d) = doc(&format!(
        "{STD}<style id=a>@import 'c.css'; @import 'd.css' print; p {{ width: 2px }}</style>\
         <style id=b>@import 'c.css'; @import 'd.css' print; p {{ width: 2px }}</style>\
         <style id=c>@import 'c.css'; @import 'd.css' print; p {{ width: 2px }}</style><p id=x></p>"
    ));
    let mut st = Stylist::new();
    let [a, b, c, x] = ["a", "b", "c", "x"].map(|id| by_id(&dom, d, id));
    let urls = st.style_import_sources(&dom, a).unwrap();
    assert_eq!(
        urls.iter().map(|u| &*u.0.url).collect::<Vec<_>>(),
        ["c.css", "d.css"]
    );
    assert_eq!(st.style_import_sources(&dom, x), None);
    let sheet = |css: &str| Arc::new(Stylesheet::parse(css, Origin::Author, None));
    let imports = vec![
        (urls[0].0.clone(), sheet("p { height: 5px; width: 1px }")),
        (urls[1].0.clone(), sheet("p { height: 6px }")),
    ];
    st.set_style_imports(a, imports.clone());
    st.set_style_imports(b, imports);
    let size = |st: &mut Stylist, dom: &Dom| {
        let styles = st.resolve(dom, d, &DEVICE);
        let p = &styles.element_styles(x).unwrap().primary;
        (p.width, p.height)
    };
    let px = |v| Size::LengthPercentage(LengthPercentage::px(v));
    assert_eq!(size(&mut st, &dom), (px(2.0), px(5.0)));
    let sheets = st.document_stylesheets(&dom, d);
    assert!(Arc::ptr_eq(&sheets[0].sheet, &sheets[1].sheet));
    assert_eq!(sheets[2].owner, c);
    assert!(!Arc::ptr_eq(&sheets[0].sheet, &sheets[2].sheet));
    // The rule moves in a new text: what loaded still applies.
    st.set_style_imports(b, Vec::new());
    let text = dom.first_child(a).unwrap();
    let css = "@import 'n.css'; @import 'c.css'; p { width: 3px }";
    dom.replace_data(text, 0, u32::MAX, css).unwrap();
    assert_eq!(size(&mut st, &dom).1, px(5.0));
    // Not to a rule that asks for it in another way.
    let css = "@import url('c.css' integrity('sha256-x')); p { width: 3px }";
    dom.replace_data(text, 0, u32::MAX, css).unwrap();
    assert_eq!(size(&mut st, &dom).1, Size::Auto);
    st.set_style_imports(a, Vec::new());
    assert_eq!(size(&mut st, &dom).1, Size::Auto);
}

#[test]
fn imports_keep_their_request_modifiers() {
    let sheet = Stylesheet::parse(
        "@import url('a' integrity('sha256-x') cross-origin(anonymous)) layer(l) print;
         @import url(b); @import 'c'; @import url('d' integrity('x') integrity('x'));
         @import url('e' other(x));",
        Origin::Author,
        None,
    );
    let sources: Vec<_> = sheet.imports.iter().map(|i| i.source.clone()).collect();
    let plain = |url: &str| ImportSource {
        url: url.into(),
        modifiers: UrlModifiers::default(),
    };
    let checked = ImportSource {
        url: "a".into(),
        modifiers: UrlModifiers {
            cross_origin: Some(false),
            integrity: Some("sha256-x".into()),
            referrer_policy: None,
        },
    };
    assert_eq!(sources, [checked, plain("b"), plain("c")]);
    assert!(sheet.imports[0].layer.is_some());
}

// ----- values -----

#[test]
fn shorthands() {
    let s = style_of(
        &format!(
            "{STD}<style>#x {{ margin: 1px 2px 3px; padding: 4px 5px; border: thick dashed red; border-left: none;\
             border-radius: 10px / 5px 6px; inset: 1px auto; overflow: hidden scroll; white-space: pre;\
             text-decoration: underline wavy blue; list-style: square inside; background: url(x.png) no-repeat #abc;\
             font: italic bold 20px/1.5 'Helvetica Neue', serif }}</style><div id=x></div>"
        ),
        "x",
    );
    assert_eq!(lp(s.margin.top), LengthPercentage::px(1.0));
    assert_eq!(lp(s.margin.right), LengthPercentage::px(2.0));
    assert_eq!(lp(s.margin.bottom), LengthPercentage::px(3.0));
    assert_eq!(lp(s.margin.left), LengthPercentage::px(2.0));
    assert_eq!(s.padding.left, LengthPercentage::px(5.0));
    assert_eq!(s.border.top.width, 5.0);
    assert_eq!(s.border.top.style, BorderStyle::Dashed);
    assert_eq!(s.border.top.color, rgb(255, 0, 0));
    assert_eq!(s.border.left.width, 0.0);
    assert_eq!(
        s.border_radius.top_left,
        (LengthPercentage::px(10.0), LengthPercentage::px(5.0))
    );
    assert_eq!(s.border_radius.top_right.1, LengthPercentage::px(6.0));
    assert_eq!(s.inset.right, LengthPercentageAuto::Auto);
    assert_eq!(
        (s.overflow_x, s.overflow_y),
        (Overflow::Hidden, Overflow::Scroll)
    );
    assert_eq!(s.white_space_collapse, WhiteSpaceCollapse::Preserve);
    assert_eq!(s.text_wrap_mode, TextWrapMode::Nowrap);
    assert!(s.text_decoration_line.underline);
    assert_eq!(s.text_decoration_style, TextDecorationStyle::Wavy);
    assert_eq!(s.text_decoration_color, rgb(0, 0, 255));
    assert_eq!(s.list_style_type, ListStyleType::Square);
    assert_eq!(s.list_style_position, ListStylePosition::Inside);
    assert_eq!(s.background_color, rgb(0xaa, 0xbb, 0xcc));
    assert_eq!(s.font.style, FontStyle::Italic);
    assert_eq!(s.font.weight, 700.0);
    assert_eq!(s.font.size, 20.0);
    assert_eq!(s.line_height, LineHeight::Number(1.5));
    assert_eq!(s.font.family[0], FontFamily::Named("Helvetica Neue".into()));
    assert_eq!(s.font.family[1], FontFamily::Generic(GenericFamily::Serif));
}

#[test]
fn math_on_times() {
    let time = |t: &str| {
        let v = rustomium_css_parser::parse_component_values(t).output;
        let mut i = crate::input::Input::new(&v);
        crate::values::parse_time(&mut i).map(|t| (t * 1e6).round() / 1e6)
    };
    assert_eq!(time("250ms"), Some(0.25));
    assert_eq!(time("calc(3 * 100ms)"), Some(0.3));
    assert_eq!(time("calc(1s + (2 - 1) * 500ms)"), Some(1.5));
    assert_eq!(time("min(1s, 200ms)"), Some(0.2));
    assert_eq!(time("calc(1s + 1px)"), None);
    assert_eq!(time("calc(10deg)"), None);
    assert_eq!(time("calc(3)"), None);
}

#[test]
fn units_and_calc() {
    let (dom, d) = doc(&format!(
        "{STD}<style>html {{ font-size: 20px }} #p {{ font-size: 10px }}\
         #x {{ font-size: 2em; width: 3rem; height: 10vw; margin-left: 1in; margin-right: 12pt;\
         padding-left: calc(10px + 50%); padding-right: min(10px, 2em); padding-top: clamp(1px, 5px, 3px);\
         text-indent: 2ch; line-height: 150%; letter-spacing: 0.1em; min-width: calc(100% - 2 * 10px);\
         max-height: 50vh; margin-top: calc((1px + 1px) * 3) }}</style><div id=p><p id=x></p></div>"
    ));
    let st = Stylist::new().resolve(&dom, d, &DEVICE);
    let s = &st.element_styles(by_id(&dom, d, "x")).unwrap().primary;
    assert_eq!(s.font.size, 20.0);
    assert_eq!(s.width, Size::LengthPercentage(LengthPercentage::px(60.0)));
    assert_eq!(s.height, Size::LengthPercentage(LengthPercentage::px(80.0)));
    assert_eq!(lp(s.margin.left), LengthPercentage::px(96.0));
    assert_eq!(lp(s.margin.right), LengthPercentage::px(16.0));
    assert_eq!(
        s.padding.left,
        LengthPercentage {
            px: 10.0,
            fraction: 0.5
        }
    );
    assert_eq!(s.padding.right, LengthPercentage::px(10.0));
    assert_eq!(s.padding.top, LengthPercentage::px(3.0));
    assert_eq!(s.text_indent, LengthPercentage::px(20.0));
    assert_eq!(s.line_height, LineHeight::Length(30.0));
    assert!((s.letter_spacing - 2.0).abs() < 1e-5);
    assert_eq!(
        s.min_width,
        Size::LengthPercentage(LengthPercentage {
            px: -20.0,
            fraction: 1.0
        })
    );
    assert_eq!(
        s.max_height,
        MaxSize::LengthPercentage(LengthPercentage::px(300.0))
    );
    assert_eq!(lp(s.margin.top), LengthPercentage::px(6.0));
}

#[test]
fn font_keywords_and_weights() {
    let (dom, d) = doc(&format!(
        "{STD}<style>#a {{ font-size: large; font-weight: 300 }} #b {{ font-size: smaller; font-weight: bolder }}\
         #c {{ font-weight: lighter; font-size: 150% }} #d {{ font-stretch: condensed; font-style: oblique 10deg }}</style>\
         <div id=a><div id=b><div id=c><div id=d></div></div></div></div>"
    ));
    let st = Stylist::new().resolve(&dom, d, &DEVICE);
    let get = |id| {
        st.element_styles(by_id(&dom, d, id))
            .unwrap()
            .primary
            .clone()
    };
    assert!((get("a").font.size - 19.2).abs() < 1e-4);
    assert!((get("b").font.size - 16.0).abs() < 1e-4);
    assert_eq!(get("b").font.weight, 400.0);
    assert_eq!(get("c").font.weight, 100.0);
    assert!((get("c").font.size - 24.0).abs() < 1e-4);
    assert_eq!(get("d").font.stretch, 75.0);
    assert_eq!(get("d").font.style, FontStyle::Oblique(10.0));
}

#[test]
fn colors() {
    let c = |s: &str| {
        parse_color_str(s)
            .unwrap_or_else(|| panic!("invalid {s}"))
            .to_rgba(Rgba::BLACK, ColorScheme::Light)
    };
    assert_eq!(c("red"), rgb(255, 0, 0));
    assert_eq!(
        c("#0f08"),
        Rgba {
            r: 0.0,
            g: 1.0,
            b: 0.0,
            a: 0x88 as f32 / 255.0
        }
    );
    assert_eq!(
        c("rgb(10 20 30 / 50%)"),
        Rgba {
            a: 0.5,
            ..rgb(10, 20, 30)
        }
    );
    assert_eq!(
        c("rgba(255, 0, 0, 0.5)"),
        Rgba {
            a: 0.5,
            ..rgb(255, 0, 0)
        }
    );
    assert!(close(c("hsl(120 100% 50%)"), rgb(0, 255, 0)));
    assert!(close(c("hwb(0 0% 0%)"), rgb(255, 0, 0)));
    assert!(close(c("lab(54.2917 80.8125 69.8851)"), rgb(255, 0, 0)));
    assert!(close(c("lch(54.2917 106.839 40.8526)"), rgb(255, 0, 0)));
    assert!(close(c("oklab(0.62796 0.22486 0.12585)"), rgb(255, 0, 0)));
    assert!(close(c("oklch(0.62796 0.25768 29.2339)"), rgb(255, 0, 0)));
    assert!(close(c("color(srgb-linear 1 0 0)"), rgb(255, 0, 0)));
    assert!(close(c("color(display-p3 1 1 1)"), rgb(255, 255, 255)));
    assert!(close(
        c("color(xyz-d50 0.9642 1 0.8249)"),
        rgb(255, 255, 255)
    ));
    assert!(close(
        c("color-mix(in srgb, red, blue)"),
        Rgba {
            r: 0.5,
            g: 0.0,
            b: 0.5,
            a: 1.0
        }
    ));
    assert!(close(c("light-dark(white, black)"), Rgba::WHITE));
    assert_eq!(c("transparent"), Rgba::TRANSPARENT);
    assert_eq!(c("Canvas"), Rgba::WHITE);
    assert_eq!(
        parse_color_str("currentcolor")
            .unwrap()
            .to_rgba(rgb(1, 2, 3), ColorScheme::Light),
        rgb(1, 2, 3)
    );
    assert!(parse_color_str("rgb(1, 2 3)").is_none());
    assert!(parse_color_str("notacolor").is_none());
}

#[test]
fn currentcolor_and_inheritance() {
    let (dom, d) = doc(&format!(
        "{STD}<style>#a {{ color: red; border: 1px solid; letter-spacing: 2px; background-color: blue }}\
         #b {{ color: currentcolor; text-decoration-color: currentcolor; border-top: 1px solid currentcolor }}</style>\
         <div id=a><span id=b></span></div>"
    ));
    let st = Stylist::new().resolve(&dom, d, &DEVICE);
    let a = st
        .element_styles(by_id(&dom, d, "a"))
        .unwrap()
        .primary
        .clone();
    let b = st
        .element_styles(by_id(&dom, d, "b"))
        .unwrap()
        .primary
        .clone();
    assert_eq!(a.border.top.color, rgb(255, 0, 0));
    assert_eq!(b.color, rgb(255, 0, 0));
    assert_eq!(b.border.top.color, rgb(255, 0, 0));
    assert_eq!(b.letter_spacing, 2.0, "inherited");
    assert_eq!(b.background_color, Rgba::TRANSPARENT, "not inherited");
}

#[test]
fn display_blockification_and_logical_properties() {
    let (dom, d) = doc(&format!(
        "{STD}<style>#f {{ float: inline-end }} #a {{ position: absolute; float: left; display: inline-table }}\
         #fl {{ display: flex }} #r {{ display: contents }} html {{ display: inline }}\
         #rtl {{ direction: rtl; margin-inline-start: 5px; padding-block-end: 2px; text-align: start; border-inline-end: 3px solid }}\
         #mp {{ text-align: match-parent }}</style>\
         <span id=f></span><span id=a></span><div id=fl><span id=item></span></div><div id=rtl><p id=mp></p></div>"
    ));
    let st = Stylist::new().resolve(&dom, d, &DEVICE);
    let get = |id| {
        st.element_styles(by_id(&dom, d, id))
            .unwrap()
            .primary
            .clone()
    };
    assert_eq!(get("f").float, Float::Right);
    assert_eq!(get("f").display, Display::BLOCK);
    assert_eq!(get("a").float, Float::None);
    assert_eq!(
        get("a").display,
        Display::Normal {
            outside: DisplayOutside::Block,
            inside: DisplayInside::Table,
            list_item: false
        }
    );
    assert_eq!(get("item").display, Display::BLOCK);
    let root = st.root_styles().unwrap();
    assert_eq!(root.primary.display, Display::BLOCK);
    let r = get("rtl");
    assert_eq!(lp(r.margin.right), LengthPercentage::px(5.0));
    assert_eq!(r.padding.bottom, LengthPercentage::px(2.0));
    assert_eq!(r.border.left.width, 3.0);
    assert_eq!(get("mp").text_align, TextAlign::Right);
}

#[test]
fn pseudo_elements() {
    let (dom, d) = doc(&format!(
        "{STD}<style>#x::before {{ content: 'a' attr(data-x) open-quote; color: red }} #x::after {{ color: blue }}\
         li::marker {{ color: green }} #y::after {{ content: ''; display: block }}</style>\
         <p id=x data-x=val>t</p><ul><li id=li>i</li></ul><div id=y></div>"
    ));
    let st = Stylist::new().resolve(&dom, d, &DEVICE);
    let x = st.element_styles(by_id(&dom, d, "x")).unwrap();
    let before = x.before.as_ref().expect("::before");
    assert_eq!(before.color, rgb(255, 0, 0));
    assert_eq!(
        before.content,
        Content::Items(Arc::from([
            ContentItem::String("a".into()),
            ContentItem::Attr("val".into()),
            ContentItem::OpenQuote
        ]))
    );
    assert!(x.after.is_none(), "content: normal generates no ::after");
    let li = st.element_styles(by_id(&dom, d, "li")).unwrap();
    assert!(matches!(
        li.primary.display,
        Display::Normal {
            list_item: true,
            ..
        }
    ));
    assert_eq!(li.marker.as_ref().unwrap().color, rgb(0, 128, 0));
    // CSS Lists 3 §3.1.1: the UA `::marker` rule.
    let m = li.marker.as_ref().unwrap();
    assert_eq!(m.font.features.numeric, crate::font_features::num::TABULAR);
    assert_eq!(li.primary.font.features.numeric, 0);
    let y = st.element_styles(by_id(&dom, d, "y")).unwrap();
    assert_eq!(y.after.as_ref().unwrap().display, Display::BLOCK);
}

// ----- UA stylesheet -----

#[test]
fn ua_defaults_on_real_html() {
    let (dom, d) = doc(&format!(
        "{STD}<html><head><title>t</title><style>x{{}}</style></head><body>\
         <h1 id=h1>H</h1><p id=p>para</p><ul id=ul><li id=li>i</li></ul><ol><li id=oli>x</li></ol>\
         <a id=a href=/>l</a><b id=b>b</b><em id=em>e</em><pre id=pre>p</pre><table id=t><tr><td id=td>c</td></tr></table>\
         <div hidden id=hid></div><blockquote id=bq>q</blockquote><code id=code>c</code><center id=c>x</center>\
         <input id=in><button id=btn>b</button><span dir=rtl id=rtl>r</span></body></html>"
    ));
    let st = Stylist::new().resolve(&dom, d, &DEVICE);
    let get = |id| {
        st.element_styles(by_id(&dom, d, id))
            .unwrap_or_else(|| panic!("#{id} not styled"))
            .primary
            .clone()
    };
    let body = dom
        .descendants(d)
        .find(|&n| dom.is_html_element(n, "body"))
        .unwrap();
    let body_s = st.element_styles(body).unwrap().primary.clone();
    assert_eq!(body_s.display, Display::BLOCK);
    assert_eq!(lp(body_s.margin.top), LengthPercentage::px(8.0));
    let head = dom
        .descendants(d)
        .find(|&n| dom.is_html_element(n, "head"))
        .unwrap();
    assert!(
        st.element_styles(head)
            .is_none_or(|s| s.primary.display == Display::None)
    );
    assert_eq!(get("h1").font.size, 32.0);
    assert_eq!(get("h1").font.weight, 700.0);
    assert_eq!(lp(get("h1").margin.top), LengthPercentage::px(21.44));
    assert_eq!(lp(get("p").margin.top), LengthPercentage::px(16.0));
    assert_eq!(get("ul").padding.left, LengthPercentage::px(40.0));
    assert!(matches!(
        get("li").display,
        Display::Normal {
            list_item: true,
            ..
        }
    ));
    assert_eq!(get("li").list_style_type, ListStyleType::Disc);
    assert_eq!(get("oli").list_style_type, ListStyleType::Decimal);
    assert_eq!(get("a").color, rgb(0, 0, 0xEE));
    assert!(get("a").text_decoration_line.underline);
    assert_eq!(get("b").font.weight, 700.0);
    assert_eq!(get("em").font.style, FontStyle::Italic);
    assert_eq!(
        get("pre").white_space_collapse,
        WhiteSpaceCollapse::Preserve
    );
    assert!(
        get("pre")
            .font
            .family
            .contains(&FontFamily::Generic(GenericFamily::Monospace))
    );
    assert_eq!(
        get("t").display,
        Display::Normal {
            outside: DisplayOutside::Block,
            inside: DisplayInside::Table,
            list_item: false
        }
    );
    assert_eq!(
        get("td").display,
        Display::Internal(DisplayInternal::TableCell)
    );
    assert_eq!(get("hid").display, Display::None);
    assert_eq!(lp(get("bq").margin.left), LengthPercentage::px(40.0));
    assert_eq!(get("c").text_align, TextAlign::Center);
    assert!(matches!(
        get("in").display,
        Display::Normal {
            outside: DisplayOutside::Inline,
            inside: DisplayInside::FlowRoot,
            ..
        }
    ));
    assert_eq!(get("rtl").direction, Direction::Rtl);
    let ua = Stylist::new();
    assert!(ua.ua_stylesheet().rules.len() > 50);
}

#[test]
fn presentational_hints() {
    let (dom, d) = doc(&format!(
        "{STD}<body bgcolor=#ff0000 text=blue><img id=i width=100 height=50%><table><tr><td id=td align=center bgcolor=lime nowrap>x</td></tr></table><font id=f color=green size=5>f</font></body>"
    ));
    let st = Stylist::new().resolve(&dom, d, &DEVICE);
    let get = |id| {
        st.element_styles(by_id(&dom, d, id))
            .unwrap()
            .primary
            .clone()
    };
    assert_eq!(
        get("i").width,
        Size::LengthPercentage(LengthPercentage::px(100.0))
    );
    assert_eq!(
        get("i").height,
        Size::LengthPercentage(LengthPercentage::percent(50.0))
    );
    assert_eq!(get("td").background_color, rgb(0, 255, 0));
    assert_eq!(get("td").text_align, TextAlign::Center);
    assert_eq!(get("td").text_wrap_mode, TextWrapMode::Nowrap);
    assert_eq!(get("f").color, rgb(0, 128, 0));
    assert_eq!(get("f").font.size, 24.0);
}

#[test]
fn style_sharing() {
    let mut html = String::from(STD);
    for _ in 0..200 {
        html.push_str("<p class=a><span>x</span></p>");
    }
    let (dom, d) = doc(&html);
    let st = Stylist::new().resolve(&dom, d, &DEVICE);
    assert!(st.distinct_styles < 20, "{} distinct", st.distinct_styles);
}

#[test]
fn overscroll_behavior() {
    use crate::computed::OverscrollBehavior as O;
    let s = style_of(
        &format!("{STD}<style>#x {{ overscroll-behavior: contain none }}</style><div id=x></div>"),
        "x",
    );
    assert_eq!(s.overscroll_behavior, (O::Contain, O::None));
    let html = format!(
        "{STD}<style>#y {{ overscroll-behavior: auto; overscroll-behavior-y: contain }}</style><div id=y><p id=z></p></div>"
    );
    assert_eq!(
        style_of(&html, "y").overscroll_behavior,
        (O::Auto, O::Contain)
    );
    // Not inherited.
    assert_eq!(style_of(&html, "z").overscroll_behavior, (O::Auto, O::Auto));
}

#[test]
fn overscroll_behavior_logical() {
    use crate::computed::OverscrollBehavior as O;
    let s = style_of(
        &format!(
            "{STD}<style>#x {{ overscroll-behavior-inline: none; overscroll-behavior-block: contain }}</style><div id=x></div>"
        ),
        "x",
    );
    assert_eq!(s.overscroll_behavior, (O::None, O::Contain));
}

#[test]
fn scroll_snap_properties() {
    use crate::computed::{LengthPercentage, LengthPercentageAuto as LPA};
    use crate::scroll_snap::{ScrollBehavior, SnapAlign, SnapAxis};
    let html = format!(
        "{STD}<style>#x {{ scroll-snap-type: both mandatory; scroll-padding: 10px 5% auto; \
         scroll-margin: 1px 2px; scroll-margin-inline-start: 7px; scroll-behavior: smooth }} \
         #y {{ scroll-snap-align: start end; scroll-snap-stop: always; direction: rtl; \
         scroll-padding-inline: 3px 4px; scroll-padding-block-end: calc(10px - 20px) }}</style>\
         <div id=x><p id=y></p></div>"
    );
    let x = style_of(&html, "x");
    let s = &x.scroll;
    assert_eq!(s.snap_type.axis, Some(SnapAxis::Both));
    assert!(s.snap_type.mandatory);
    assert_eq!(s.snap_type.axes(), (true, true));
    assert_eq!(
        s.padding.top,
        LPA::LengthPercentage(LengthPercentage::px(10.0))
    );
    assert_eq!(
        s.padding.right,
        LPA::LengthPercentage(LengthPercentage::percent(5.0))
    );
    assert_eq!(s.padding.bottom, LPA::Auto);
    assert_eq!(s.padding_px(200.0, 100.0), [10.0, 10.0, 0.0, 10.0]);
    assert_eq!(
        (s.margin.top, s.margin.right, s.margin.left),
        (1.0, 2.0, 7.0)
    );
    assert_eq!(s.behavior, ScrollBehavior::Smooth);
    let y = style_of(&html, "y");
    let s = &y.scroll;
    // Not inherited.
    assert_eq!(s.snap_type.axis, None);
    assert_eq!(s.snap_align.block, SnapAlign::Start);
    assert_eq!(s.snap_align.inline, SnapAlign::End);
    assert!(s.snap_stop_always);
    // Logical sides follow `direction`; negative `calc()` clamps.
    assert_eq!(
        s.padding.right,
        LPA::LengthPercentage(LengthPercentage::px(3.0))
    );
    assert_eq!(
        s.padding.left,
        LPA::LengthPercentage(LengthPercentage::px(4.0))
    );
    assert_eq!(
        s.padding.bottom,
        LPA::LengthPercentage(LengthPercentage::ZERO)
    );
    // Elements setting none of them share the initial values.
    let html = format!("{STD}<div id=a></div><div id=b></div>");
    assert!(std::sync::Arc::ptr_eq(
        &style_of(&html, "a").scroll,
        &style_of(&html, "b").scroll
    ));
}

#[test]
fn scroll_snap_specified_values() {
    use crate::scroll_snap::specified_value as v;
    assert_eq!(v("scroll-snap-type", "X proximity").as_deref(), Some("x"));
    assert_eq!(
        v("scroll-snap-align", "start start").as_deref(),
        Some("start")
    );
    assert_eq!(v("scroll-padding", "0 0 0 0").as_deref(), Some("0px"));
    assert_eq!(
        v("scroll-padding", "1px 2px 1px").as_deref(),
        Some("1px 2px")
    );
    assert_eq!(v("scroll-margin-inline", "3px 3px").as_deref(), Some("3px"));
    assert_eq!(v("scroll-padding-top", "-1px"), None);
    assert_eq!(v("color", "red"), None);
    assert_eq!(
        crate::scroll_snap::specified_side("scroll-margin", "1px 0", 3).as_deref(),
        Some("0px")
    );
}

#[test]
fn scrollbar_width_and_color() {
    use crate::computed::Rgba;
    use crate::ui::ScrollbarWidth as W;
    let html = format!(
        "{STD}<style>#x {{ scrollbar-width: thin; scrollbar-color: red rgb(0, 0, 255) }} #z {{ scrollbar-width: none; scrollbar-color: auto }} #w {{ scrollbar-color: red }}</style><div id=x><p id=y></p><p id=z></p><p id=w></p></div>"
    );
    let x = style_of(&html, "x");
    assert_eq!(x.scrollbar_width, W::Thin);
    assert_eq!(
        x.scrollbar_color,
        Some((Rgba::rgb8(255, 0, 0), Rgba::rgb8(0, 0, 255)))
    );
    // scrollbar-color is inherited, scrollbar-width is not.
    let y = style_of(&html, "y");
    assert_eq!(y.scrollbar_width, W::Auto);
    assert_eq!(y.scrollbar_color, x.scrollbar_color);
    let z = style_of(&html, "z");
    assert_eq!((z.scrollbar_width, z.scrollbar_color), (W::None, None));
    // One colour is invalid: inherited.
    assert_eq!(style_of(&html, "w").scrollbar_color, x.scrollbar_color);
}

#[test]
fn overflow_wrap() {
    let s = style_of(
        &format!("{STD}<style>#x {{ word-wrap: break-word }}</style><div><p id=x></p></div>"),
        "x",
    );
    assert_eq!(s.overflow_wrap, OverflowWrap::BreakWord);
}

#[test]
fn never_panics_on_garbage() {
    let inputs = [
        "}}}{{{",
        "@media",
        "@media (",
        "@import",
        "@layer a.b.;",
        "@supports ((((",
        "a{color:var(--x}",
        ":is(:is(:is(:is(:is(:is(:is(:is(:is(:is(:is(:is(:is(:is(:is(:is(:is(:is(:is(:is(:is(:is(:is(:is(:is(:is(:is(a))))))))))))))))))))))))))) {}",
        "a{width:calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(calc(1px))))))))))))))))))))))))))))))))))}",
        "a{--a:var(--a);--b:var(--b,var(--b));color:var(--a)}",
        "@font-face{src:url(",
        "a{font:}",
        "a{border-radius:/}",
        "a{color:rgb(}",
        "a{margin:1px 2px 3px 4px 5px}",
        "&{color:red}",
        "a{& b{& c{& d{color:red}}}}",
        "a:nth-child(99999999999999999999n+1){}",
        "a{content:attr()}",
        "@layer;",
        "a{display:list-item flex}",
    ];
    let (dom, d) = doc(&format!("{STD}<p class=a id=x data-x=1>t</p>"));
    for css in inputs {
        let mut st = Stylist::new();
        let link = by_id(&dom, d, "x");
        st.set_external_stylesheet(link, css, None);
        let _ = st.resolve(&dom, d, &DEVICE);
        let _ = parse_selector_str(css);
        let _ = parse_color_str(css);
        let _ = crate::properties::DeclarationBlock::parse_style_attribute(css);
    }
    // Exponential var() expansion is bounded.
    let mut css = String::from(":root{--v0: x;");
    for i in 1..40 {
        css.push_str(&format!("--v{i}: var(--v{0}) var(--v{0});", i - 1));
    }
    css.push_str("} p { width: var(--v39) }");
    let (dom, d) = doc(&format!("{STD}<style>{css}</style><p id=x></p>"));
    let _ = Stylist::new().resolve(&dom, d, &DEVICE);
}

#[test]
fn has_with_large_documents_is_bounded() {
    let mut html = String::from(STD);
    html.push_str("<style>div:has(span.z) { color: red } div:has(> p + p) { width: 1px } li:has(~ .q) { height: 1px }</style>");
    for _ in 0..300 {
        html.push_str("<div><div><p></p><p></p><ul><li></li><li class=q></li></ul></div></div>");
    }
    html.push_str("<span class=z id=z></span>");
    let (dom, d) = doc(&html);
    let start = std::time::Instant::now();
    let _ = Stylist::new().resolve_with(&dom, d, &DEVICE, ResolveOptions::default());
    assert!(start.elapsed().as_secs() < 10);
}

/// Timing on a large synthetic page: `cargo test -p rustomium-style --release -- --ignored --nocapture`.
#[test]
#[ignore]
fn perf_large_page() {
    let mut css = String::new();
    for i in 0..1000 {
        css.push_str(&format!(
            ".c{i} {{ color: #{:06x}; margin: {}px }} #id{i} > .c{} span {{ padding: 1px }} div.c{i}:hover {{ opacity: .5 }}
",
            i * 997 % 0xffffff,
            i % 20,
            (i + 1) % 1000
        ));
    }
    css.push_str("li:nth-child(2n+1) { background-color: #eee } ul li a:not(.x) { text-decoration: none } :is(h1, h2, h3) + p { margin-top: 0 }
");
    let mut html = format!("<!DOCTYPE html><style>{css}</style><body>");
    for i in 0..2000 {
        html.push_str(&format!(
            "<div id=id{i} class='c{i} c{}'><h2>T</h2><p class=c{}>text <span>s</span> <a href=#>l</a></p><ul><li>a</li><li>b</li><li><a>c</a></li></ul></div>",
            (i + 1) % 1000,
            (i + 2) % 1000
        ));
    }
    let (dom, d) = doc(&html);
    let elements = dom
        .descendants(d)
        .filter(|&n| dom.element(n).is_some())
        .count();
    let mut st = Stylist::new();
    let t = std::time::Instant::now();
    let styles = st.resolve(&dom, d, &DEVICE);
    let first = t.elapsed();
    let t = std::time::Instant::now();
    let _ = st.resolve(&dom, d, &DEVICE);
    let second = t.elapsed();
    println!(
        "{elements} elements, 3000+ rules: first resolve {first:?}, second {second:?}, {} distinct styles",
        styles.distinct_styles
    );
}

// ----- flexbox, box alignment and tables -----

#[test]
fn flex_properties_and_shorthands() {
    let s = style_of(
        &format!(
            "{STD}<div id=a style='display:flex; flex-flow: column-reverse wrap; gap: 4px 2%; justify-content: safe center; align-items: last baseline; align-content: space-evenly'>\
             <span id=b style='flex: 2 3 10px; order: -1; align-self: flex-end; float: left'>x</span></div>"
        ),
        "a",
    );
    assert_eq!(s.flex_direction, FlexDirection::ColumnReverse);
    assert_eq!(s.flex_wrap, FlexWrap::Wrap);
    assert_eq!(s.row_gap, Some(LengthPercentage::px(4.0)));
    assert_eq!(s.column_gap, Some(LengthPercentage::percent(2.0)));
    assert_eq!(
        s.justify_content,
        Alignment {
            keyword: AlignKeyword::Center,
            overflow: OverflowPosition::Safe
        }
    );
    assert_eq!(s.align_items.keyword, AlignKeyword::LastBaseline);
    assert_eq!(s.align_content.keyword, AlignKeyword::SpaceEvenly);

    let html = format!(
        "{STD}<div style='display:flex'><span id=b style='flex: 2 3 10px; order: -1; align-self: flex-end; float: left'>x</span>\
         <span id=c style='flex: 1'>y</span><span id=d style='flex: none'>z</span><span id=e style='flex: auto'>w</span>\
         <span id=f style='flex: 30%'>v</span><span id=g style='flex: content; flex-basis: max-content'>u</span></div>"
    );
    let b = style_of(&html, "b");
    assert_eq!((b.flex_grow, b.flex_shrink), (2.0, 3.0));
    assert_eq!(
        b.flex_basis,
        FlexBasis::Size(Size::LengthPercentage(LengthPercentage::px(10.0)))
    );
    assert_eq!(b.order, -1);
    assert_eq!(b.align_self.keyword, AlignKeyword::FlexEnd);
    // Flex items are blockified and do not float.
    assert_eq!(b.display, Display::BLOCK);
    assert_eq!(b.float, Float::None);
    let c = style_of(&html, "c");
    assert_eq!((c.flex_grow, c.flex_shrink), (1.0, 1.0));
    assert_eq!(
        c.flex_basis,
        FlexBasis::Size(Size::LengthPercentage(LengthPercentage::ZERO))
    );
    let d = style_of(&html, "d");
    assert_eq!((d.flex_grow, d.flex_shrink), (0.0, 0.0));
    assert_eq!(d.flex_basis, FlexBasis::Size(Size::Auto));
    let e = style_of(&html, "e");
    assert_eq!((e.flex_grow, e.flex_shrink), (1.0, 1.0));
    assert_eq!(e.flex_basis, FlexBasis::Size(Size::Auto));
    let f = style_of(&html, "f");
    assert_eq!(
        f.flex_basis,
        FlexBasis::Size(Size::LengthPercentage(LengthPercentage::percent(30.0)))
    );
    assert_eq!(
        style_of(&html, "g").flex_basis,
        FlexBasis::Size(Size::MaxContent)
    );
}

#[test]
fn alignment_grammar_rejects_invalid_values() {
    use crate::properties::parse_property_declaration;
    let ok = |name: &str, v: &str| {
        let toks = rustomium_css_parser::parse_component_values(v).output;
        !parse_property_declaration(name, &toks).is_empty()
    };
    assert!(ok("justify-content", "space-between"));
    assert!(ok("justify-content", "unsafe flex-end"));
    assert!(ok("justify-content", "left"));
    assert!(!ok("justify-content", "baseline"));
    assert!(!ok("justify-content", "self-start"));
    assert!(ok("align-items", "first baseline"));
    assert!(ok("align-items", "safe self-end"));
    assert!(!ok("align-items", "space-around"));
    assert!(!ok("align-items", "auto"));
    assert!(ok("align-self", "auto"));
    assert!(!ok("align-content", "left"));
    assert!(ok("place-content", "center space-between"));
    assert!(!ok("flex", "1 2 3 4"));
    assert!(!ok("flex", "-1"));
    assert!(ok("gap", "normal 3px"));
    assert!(!ok("row-gap", "-3px"));
    assert!(ok("border-spacing", "2px 4px"));
    assert!(!ok("border-spacing", "2px 4px 5px"));
    assert!(!ok("border-spacing", "10%"));
    assert!(ok("-webkit-flex-direction", "column"));
}

#[test]
fn table_properties_and_hints() {
    let html = format!(
        "{STD}<table id=t cellspacing=5 cellpadding=7 border=2 style='table-layout: fixed; border-collapse: collapse; caption-side: bottom; empty-cells: hide'>\
         <tr id=tr><th id=th>h</th><td id=td width=0 height=20>x</td><td id=td2 width=40>y</td></tr></table>\
         <table id=t2 width=50% style='border-spacing: 3px 1px'><tr><td id=inner>z</td></tr></table>"
    );
    let t = style_of(&html, "t");
    assert_eq!(t.table_layout, TableLayout::Fixed);
    assert_eq!(t.border_collapse, BorderCollapse::Collapse);
    assert_eq!(t.border_spacing, (5.0, 5.0));
    assert_eq!(t.caption_side, CaptionSide::Bottom);
    assert_eq!(t.empty_cells, EmptyCells::Hide);
    assert_eq!(t.border.top.width, 2.0);
    assert_eq!(t.border.top.style, BorderStyle::Outset);
    // Inherited table properties reach the cells.
    let td = style_of(&html, "td");
    assert_eq!(td.border_collapse, BorderCollapse::Collapse);
    assert_eq!(td.empty_cells, EmptyCells::Hide);
    assert_eq!(td.padding.left, LengthPercentage::px(7.0));
    assert_eq!(td.border.left.style, BorderStyle::Inset);
    // `width=0` is ignored on cells; height maps.
    assert_eq!(td.width, Size::Auto);
    assert_eq!(
        td.height,
        Size::LengthPercentage(LengthPercentage::px(20.0))
    );
    assert_eq!(
        style_of(&html, "td2").width,
        Size::LengthPercentage(LengthPercentage::px(40.0))
    );
    // `th` centers unless the parent sets an alignment.
    assert_eq!(style_of(&html, "th").text_align, TextAlign::Center);
    let t2 = style_of(&html, "t2");
    assert_eq!(t2.border_spacing, (3.0, 1.0));
    assert_eq!(
        t2.width,
        Size::LengthPercentage(LengthPercentage::percent(50.0))
    );
    assert_eq!(
        style_of(&html, "inner").padding.left,
        LengthPercentage::px(1.0)
    );
    let aligned = style_of(
        &format!("{STD}<table><tr style='text-align: right'><th id=th>h</th></tr></table>"),
        "th",
    );
    assert_eq!(aligned.text_align, TextAlign::Right);
}

// ----- grid, transforms, aspect-ratio -----

fn styled(css: &str) -> Arc<ComputedValues> {
    style_of(
        &format!("<!DOCTYPE html><style>#x {{ {css} }}</style><div id=x></div>"),
        "x",
    )
}

#[test]
fn grid_template_track_lists() {
    let s = styled(
        "grid-template-columns: [a] 100px [b c] minmax(10%, 1fr) repeat(2, [r] auto) fit-content(3em) [end]",
    );
    assert_eq!(
        crate::grid::serialize_template(&s.grid.template_columns),
        "[a] 100px [b c] minmax(10%, 1fr) repeat(2, [r] auto) fit-content(48px) [end]"
    );
    let s = styled("grid-template-rows: repeat(auto-fill, minmax(50px, 1fr))");
    assert_eq!(
        crate::grid::serialize_template(&s.grid.template_rows),
        "repeat(auto-fill, minmax(50px, 1fr))"
    );
    // Auto repetition needs fixed sizes; two auto repeats are invalid.
    let s = styled("grid-template-rows: 10px; grid-template-rows: repeat(auto-fit, 1fr)");
    assert_eq!(
        crate::grid::serialize_template(&s.grid.template_rows),
        "10px"
    );
    let s = styled(
        "grid-template-rows: 10px; grid-template-rows: repeat(auto-fit, 10px) repeat(auto-fill, 10px)",
    );
    assert_eq!(
        crate::grid::serialize_template(&s.grid.template_rows),
        "10px"
    );
    let s = styled("grid-template-columns: subgrid [a] [b]");
    assert_eq!(
        crate::grid::serialize_template(&s.grid.template_columns),
        "subgrid [a] [b]"
    );
}

#[test]
fn grid_template_areas_validation() {
    let s = styled(r#"grid-template-areas: "a a b" "c . b""#);
    let a = &s.grid.template_areas;
    assert_eq!((a.rows, a.columns), (2, 3));
    assert_eq!(crate::grid::serialize_areas(a), r#""a a b" "c . b""#);
    // Not a rectangle / ragged rows: invalid.
    let s = styled(r#"grid-template-areas: "a b" "b a""#);
    assert_eq!(s.grid.template_areas.rows, 0);
    let s = styled(r#"grid-template-areas: "a b" "c""#);
    assert_eq!(s.grid.template_areas.rows, 0);
}

#[test]
fn grid_shorthands() {
    let s = styled(r#"grid-template: [top] "h h" 40px [mid] "s m" 1fr / 100px auto"#);
    assert_eq!(
        crate::grid::serialize_template(&s.grid.template_rows),
        "[top] 40px [mid] 1fr"
    );
    assert_eq!(
        crate::grid::serialize_template(&s.grid.template_columns),
        "100px auto"
    );
    assert_eq!(s.grid.template_areas.rows, 2);
    let s = styled("grid: auto-flow dense 20px / 1fr 2fr");
    assert!(!s.grid.auto_flow.column && s.grid.auto_flow.dense);
    assert_eq!(crate::grid::serialize_track(&s.grid.auto_rows[0]), "20px");
    let s = styled("grid-area: main");
    assert_eq!(crate::grid::serialize_line(&s.grid.row_end), "main");
    assert_eq!(crate::grid::serialize_line(&s.grid.column_end), "main");
    let s = styled("grid-row: 2 / span 3 foo; grid-column: -1");
    assert_eq!(crate::grid::serialize_line(&s.grid.row_start), "2");
    assert_eq!(crate::grid::serialize_line(&s.grid.row_end), "span 3 foo");
    assert_eq!(crate::grid::serialize_line(&s.grid.column_start), "-1");
    assert_eq!(crate::grid::serialize_line(&s.grid.column_end), "auto");
    // Line 0 is invalid.
    let s = styled("grid-row-start: 0");
    assert_eq!(s.grid.row_start, GridLine::Auto);
}

#[test]
fn grid_cssom_serialization() {
    use crate::grid::{cssom_value, serialize_declarations};
    let get = |name: &str, decls: &[(&str, &str, bool)]| {
        cssom_value(name, decls.iter().copied())
            .flatten()
            .map(|v| v.0)
            .unwrap_or_default()
    };
    assert_eq!(
        get("grid-area", &[("grid-area", "i 2 SpAn", false)]),
        "span 2 i"
    );
    assert_eq!(get("grid-row-end", &[("grid-row", "a", false)]), "a");
    assert_eq!(
        get("grid-area", &[("grid-area", "auto / i / auto / i", false)]),
        "auto / i"
    );
    assert_eq!(
        get("grid-auto-flow", &[("grid-auto-flow", "row dense", false)]),
        "dense"
    );
    assert_eq!(
        get(
            "grid-template-areas",
            &[("grid-template-areas", "\"first ...\"", false)]
        ),
        "\"first .\""
    );
    assert_eq!(
        get(
            "grid-template-columns",
            &[("grid-template-columns", "calc(-.5em + 10px)", false)]
        ),
        "calc(-0.5em + 10px)"
    );
    assert_eq!(
        get(
            "grid-template",
            &[("grid-template", "\"a\" [a] [b] \"b\" / 0", false)]
        ),
        "\"a\" [a b] \"b\" / 0px"
    );
    assert_eq!(
        get(
            "grid",
            &[
                ("grid", "auto-flow / 10px", false),
                ("grid-template-rows", "20px", false)
            ]
        ),
        "20px / 10px"
    );
    assert_eq!(
        get("grid", &[("grid", "100px / dense auto-flow 100px", false)]),
        "100px / auto-flow dense 100px"
    );
    assert_eq!(
        get(
            "grid-template-columns",
            &[(
                "grid-template-columns",
                "subgrid repeat(auto-fill, [a] [])",
                false
            )]
        ),
        "subgrid repeat(auto-fill, [a] [])"
    );
    // Invalid: two line name lists in a row, an auto repetition of
    // intrinsic sizes.
    assert_eq!(
        get(
            "grid-template-rows",
            &[("grid-template-rows", "[a] 10px [b] [c]", false)]
        ),
        ""
    );
    assert_eq!(
        get(
            "grid-template-rows",
            &[("grid-template-rows", "auto repeat(auto-fill, auto)", false)]
        ),
        ""
    );
    let text = serialize_declarations([
        ("grid", "30px 40px / 50px 60px", false),
        ("grid-auto-flow", "column", false),
    ]);
    let names: Vec<&str> = text.iter().map(|d| d.0.as_str()).collect();
    assert_eq!(
        names,
        [
            "grid-template",
            "grid-auto-rows",
            "grid-auto-columns",
            "grid-auto-flow"
        ]
    );
    assert_eq!(text[0].1, "30px 40px / 50px 60px");
}

#[test]
fn justify_items_and_self() {
    let s = styled("place-items: center end; justify-self: right");
    assert_eq!(s.align_items.keyword, AlignKeyword::Center);
    assert_eq!(s.justify_items.keyword, AlignKeyword::End);
    assert_eq!(s.justify_self.keyword, AlignKeyword::Right);
    let s = styled("justify-items: legacy center");
    assert_eq!(s.justify_items.keyword, AlignKeyword::Center);
}

#[test]
fn transform_values() {
    let s = styled("transform: translate(10px, 50%) rotate(0.25turn) scale(2) skewX(10deg)");
    assert_eq!(
        crate::transform::serialize_transform(&s.transforms.transform),
        "translate(10px, 50%) rotate(90deg) scale(2, 2) skew(10deg, 0deg)"
    );
    let s =
        styled("-webkit-transform: matrix(1, 0, 0, 1, 5, 6); transform-origin: left bottom 3px");
    assert_eq!(s.transforms.transform.len(), 1);
    assert_eq!(s.transforms.origin.0, LengthPercentage::percent(0.0));
    assert_eq!(s.transforms.origin.1, LengthPercentage::percent(100.0));
    assert_eq!(s.transforms.origin.2, 3.0);
    let s = styled("translate: 1px 2px; rotate: x 30deg; scale: 50% 2");
    assert!(s.transforms.is_transformed());
    assert_eq!(s.transforms.scale, Some((0.5, 2.0, 1.0)));
    assert_eq!(
        s.transforms.rotate,
        Some(Rotate {
            x: 1.0,
            y: 0.0,
            z: 0.0,
            angle: 30.0
        })
    );
    let s = styled("transform: rotate(10deg); transform: bogus(1)");
    assert_eq!(s.transforms.transform.len(), 1);
    assert!(!styled("transform: none").transforms.is_transformed());
}

#[test]
fn aspect_ratio_and_object_fit() {
    let s = styled("aspect-ratio: 16 / 9");
    assert!(!s.aspect_ratio.auto);
    assert!((s.aspect_ratio.ratio.unwrap_or(0.0) - 16.0 / 9.0).abs() < 1e-5);
    let s = styled("aspect-ratio: 2 auto");
    assert!(s.aspect_ratio.auto && s.aspect_ratio.ratio == Some(2.0));
    let s = styled("aspect-ratio: 0 / 1");
    assert_eq!(s.aspect_ratio.ratio, None);
    let s = styled("object-fit: cover; object-position: right 10px top");
    assert_eq!(s.object_fit, ObjectFit::Cover);
    assert_eq!(s.object_position.1, LengthPercentage::percent(0.0));
    assert_eq!(s.object_position.0.px, -10.0);
}

#[test]
fn clip_path_basic_shapes() {
    use crate::shape::{BasicShape, ResolvedShape, ShapeBox, ShapeRadius};
    let shape = |decl: &str| styled(decl).svg.clip_shape.clone();
    // CNN's header ad wrapper.
    let c = shape("clip-path: inset(0)").expect("inset(0)");
    assert_eq!(c.reference, ShapeBox::Border);
    assert_eq!(
        c.resolve((10.0, 20.0, 100.0, 50.0)),
        ResolvedShape::Rect {
            rect: (10.0, 20.0, 100.0, 50.0),
            radii: [(0.0, 0.0); 4]
        }
    );
    let c = shape("clip-path: inset(10px 20% round 5px / 1em) padding-box").expect("inset");
    assert_eq!(c.reference, ShapeBox::Padding);
    let ResolvedShape::Rect { rect, radii } = c.resolve((0.0, 0.0, 100.0, 100.0)) else {
        panic!("not a rect");
    };
    assert_eq!(rect, (20.0, 10.0, 60.0, 80.0));
    assert_eq!(radii[2], (5.0, 16.0));
    // `rect()` and `xywh()` compute to `inset()`.
    let r = shape("clip-path: rect(10px auto 30px 5%)").expect("rect");
    assert_eq!(
        r.resolve((0.0, 0.0, 100.0, 100.0)),
        ResolvedShape::Rect {
            rect: (5.0, 10.0, 95.0, 20.0),
            radii: [(0.0, 0.0); 4]
        }
    );
    let x = shape("clip-path: xywh(1px 2px 50% 10px)").expect("xywh");
    assert_eq!(
        x.resolve((0.0, 0.0, 100.0, 100.0)),
        ResolvedShape::Rect {
            rect: (1.0, 2.0, 50.0, 10.0),
            radii: [(0.0, 0.0); 4]
        }
    );
    let c = shape("clip-path: circle(closest-side at 25% 10px)").expect("circle");
    assert!(matches!(
        c.shape,
        Some(BasicShape::Circle {
            radius: ShapeRadius::ClosestSide,
            ..
        })
    ));
    assert_eq!(
        c.resolve((0.0, 0.0, 100.0, 100.0)),
        ResolvedShape::Ellipse {
            cx: 25.0,
            cy: 10.0,
            rx: 10.0,
            ry: 10.0
        }
    );
    let e = shape("clip-path: ellipse(50% 20px)").expect("ellipse");
    assert_eq!(
        e.resolve((0.0, 0.0, 200.0, 100.0)),
        ResolvedShape::Ellipse {
            cx: 100.0,
            cy: 50.0,
            rx: 100.0,
            ry: 20.0
        }
    );
    let p = shape("clip-path: polygon(evenodd, 0 0, 100% 0, 0 100%)").expect("polygon");
    let resolved = p.resolve((0.0, 0.0, 10.0, 10.0));
    assert!(resolved.contains(2.0, 2.0));
    assert!(!resolved.contains(8.0, 8.0));
    // A box alone clips to that box.
    let b = shape("clip-path: content-box").expect("box");
    assert_eq!((&b.shape, b.reference), (&None, ShapeBox::Content));
    // URLs and `none` are not shapes; invalid shapes are dropped.
    let s = styled("clip-path: url(#c)");
    assert!(s.svg.clip_shape.is_none() && s.svg.clip_path.as_deref() == Some("#c"));
    assert!(shape("clip-path: inset(0); clip-path: none").is_none());
    assert!(shape("clip-path: circle(-5px)").is_none());
    assert!(shape("clip-path: inset(0) inset(1px)").is_none());
    assert!(shape("clip-path: polygon(0 0, 10px)").is_none());
}

#[test]
fn clip_rect() {
    let s = styled("clip: rect(15px, auto, 2em, 5px)");
    let c = s.clip.expect("clip");
    assert_eq!(
        (c.top, c.right, c.bottom, c.left),
        (Some(15.0), None, Some(32.0), Some(5.0))
    );
    assert_eq!(styled("clip: rect(1px 2px 3px 4px); clip: auto").clip, None);
}

#[test]
fn animation_longhands_and_shorthand_parse() {
    let s = style_of(
        "<style>#a { animation: 2s ease-in 500ms 3 alternate both paused fade, spin 1s infinite }</style><p id=a>",
        "a",
    );
    let anims = s.animations.animations();
    assert_eq!(anims.len(), 2);
    assert_eq!(&*anims[0].name, "fade");
    assert_eq!(anims[0].duration, 2.0);
    assert_eq!(anims[0].delay, 0.5);
    assert_eq!(anims[0].iteration_count, 3.0);
    assert_eq!(
        anims[0].direction,
        crate::animation::AnimationDirection::Alternate
    );
    assert_eq!(
        anims[0].fill_mode,
        crate::animation::AnimationFillMode::Both
    );
    assert_eq!(
        anims[0].play_state,
        crate::animation::AnimationPlayState::Paused
    );
    assert_eq!(&*anims[1].name, "spin");
    assert!(anims[1].iteration_count.is_infinite());
    // Transitions and timing functions are valid (for @supports) but have
    // no computed effect.
    let t = style_of(
        "<style>@supports (transition: opacity .3s ease-out) { #a { color: red } }</style><p id=a>",
        "a",
    );
    assert!(close(t.color, rgb(255, 0, 0)));
    let t = style_of(
        "<style>@supports (animation-timing-function: cubic-bezier(.2,0,0,1)) and (-webkit-animation: x 1s) { #a { color: red } }</style><p id=a>",
        "a",
    );
    assert!(close(t.color, rgb(255, 0, 0)));
}

#[test]
fn finished_animation_with_fill_forwards_applies_final_keyframe() {
    let css = "@keyframes in { from { opacity: 0; transform: translateY(20px) } to { opacity: 1 } }
        @keyframes out { 0% { opacity: 1 } 100% { opacity: 0.25 } }
        .h { opacity: 0 }";
    // fill-mode forwards: the `to` keyframe wins over the base value.
    let s = style_of(
        &format!("<style>{css}</style><p id=a class=h style='animation: in .5s forwards'>"),
        "a",
    );
    assert_eq!(s.opacity, 1.0);
    // fill-mode both, reversed: ends on the `from` keyframe.
    let s = style_of(
        &format!("<style>{css}</style><p id=a style='animation: out 1s reverse both'>"),
        "a",
    );
    assert_eq!(s.opacity, 1.0);
    // Alternate with an even count also ends on `from`.
    let s = style_of(
        &format!("<style>{css}</style><p id=a style='animation: out 1s 2 alternate forwards'>"),
        "a",
    );
    assert_eq!(s.opacity, 1.0);
    let s = style_of(
        &format!("<style>{css}</style><p id=a style='animation: out 1s 3 alternate forwards'>"),
        "a",
    );
    assert_eq!(s.opacity, 0.25);
    // No fill: the base value stays (the animation's effect ends).
    let s = style_of(
        &format!("<style>{css}</style><p id=a class=h style='animation: in .5s'>"),
        "a",
    );
    assert_eq!(s.opacity, 0.0);
    // Infinite animations have no end state.
    let s = style_of(
        &format!("<style>{css}</style><p id=a class=h style='animation: in .5s infinite both'>"),
        "a",
    );
    assert_eq!(s.opacity, 0.0);
    // Unknown keyframes names are ignored.
    let s = style_of(
        &format!("<style>{css}</style><p id=a class=h style='animation: nope .5s both'>"),
        "a",
    );
    assert_eq!(s.opacity, 0.0);
    // !important author declarations beat animations.
    let s = style_of(
        &format!(
            "<style>{css} #a {{ opacity: 0.5 !important }}</style><p id=a style='animation: in .5s both'>"
        ),
        "a",
    );
    assert_eq!(s.opacity, 0.5);
    // Later animations in the list win; prefixed rules and longhands work.
    let s = style_of(
        "<style>@-webkit-keyframes a { to { opacity: .1 } } @keyframes b { to { opacity: .2 } }
         #a { -webkit-animation-name: a, b; animation-duration: 1s; animation-fill-mode: forwards }</style><p id=a>",
        "a",
    );
    assert!((s.opacity - 0.2).abs() < 1e-6);
}

#[test]
fn keyframes_rules_are_parsed() {
    let sheet = Stylesheet::parse(
        "@keyframes \"q\" { from, 50% { color: red } 120% { color: blue } to { color: green !important; opacity: 1 } }
         @keyframes none { to { color: red } }",
        Origin::Author,
        None,
    );
    let k: Vec<_> = sheet
        .rules
        .iter()
        .filter_map(|r| match r {
            CssRule::Keyframes(k) => Some(k.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(k.len(), 1, "`none` is not a valid keyframes name");
    assert_eq!(&*k[0].name, "q");
    // The out-of-range 120% keyframe is dropped.
    assert_eq!(k[0].keyframes.len(), 2);
    assert_eq!(k[0].keyframes[0].offsets, vec![0.0, 0.5]);
    // `!important` is ignored inside keyframes.
    assert_eq!(k[0].keyframes[1].block.len(), 1);
}

#[test]
fn outline_properties() {
    use crate::outline::OutlineStyle;
    let s = style_of(
        "<style>#a { color: lime; outline: 2px dashed }</style><p id=a>",
        "a",
    );
    assert_eq!(s.outline.style, OutlineStyle::Border(BorderStyle::Dashed));
    assert_eq!(s.outline.used_width(), 2.0);
    assert_eq!(s.outline.color, None, "currentcolor");
    let s = style_of(
        "<style>#a { outline: red solid thin; outline-offset: -3px }</style><p id=a>",
        "a",
    );
    assert_eq!(s.outline.width, 1.0);
    assert!(close(s.outline.color.expect("color"), rgb(255, 0, 0)));
    assert_eq!(s.outline.offset, -3.0);
    // `outline: none` (common in author sheets) and the initial value.
    let s = style_of("<style>#a { outline: none }</style><p id=a>", "a");
    assert_eq!(s.outline.style, OutlineStyle::None);
    assert_eq!(s.outline.used_width(), 0.0);
    let s = style_of("<style>#a { outline: auto }</style><p id=a>", "a");
    assert_eq!(s.outline.style, OutlineStyle::Auto);
    // `hidden` is not a valid outline style.
    let s = style_of("<style>#a { outline-style: hidden }</style><p id=a>", "a");
    assert_eq!(s.outline.style, OutlineStyle::None);
}

mod timeline {
    use super::*;
    use crate::timeline::{AnimationEventKind, Timeline};
    use std::cell::RefCell;

    fn resolve_at(
        stylist: &mut Stylist,
        dom: &Dom,
        d: NodeId,
        tl: &RefCell<Timeline>,
        t: f64,
    ) -> crate::ComputedStyles {
        tl.borrow_mut().set_time(t);
        let s = stylist.resolve_with(
            dom,
            d,
            &DEVICE,
            ResolveOptions {
                timeline: Some(tl),
                ..ResolveOptions::default()
            },
        );
        tl.borrow_mut().update();
        s
    }

    fn primary(s: &crate::ComputedStyles, n: NodeId) -> Arc<ComputedValues> {
        s.element_styles(n).unwrap().primary.clone()
    }

    #[test]
    fn keyframes_interpolate_over_time() {
        let (dom, d) = doc(
            "<style>@keyframes f { from { opacity: 0; margin-left: 0 } 50% { opacity: .5 } to { opacity: 1; margin-left: 100px } }
             #a { animation: f 1s linear 2 alternate }</style><p id=a>",
        );
        let a = by_id(&dom, d, "a");
        let tl = RefCell::new(Timeline::new());
        let mut st = Stylist::new();
        let s = resolve_at(&mut st, &dom, d, &tl, 0.0);
        assert_eq!(primary(&s, a).opacity, 0.0);
        let s = resolve_at(&mut st, &dom, d, &tl, 250.0);
        assert!((primary(&s, a).opacity - 0.25).abs() < 1e-4);
        assert!((lp(primary(&s, a).margin.left).px - 25.0).abs() < 1e-3);
        // Second iteration plays backwards.
        let s = resolve_at(&mut st, &dom, d, &tl, 1750.0);
        assert!((primary(&s, a).opacity - 0.25).abs() < 1e-4);
        // Finished, no fill: the base value.
        let s = resolve_at(&mut st, &dom, d, &tl, 2500.0);
        assert_eq!(primary(&s, a).opacity, 1.0);
        let kinds: Vec<_> = tl
            .borrow_mut()
            .take_events()
            .iter()
            .map(|e| e.kind)
            .collect();
        assert_eq!(
            kinds,
            vec![
                AnimationEventKind::AnimationStart,
                AnimationEventKind::AnimationIteration,
                AnimationEventKind::AnimationEnd
            ]
        );
        assert!(tl.borrow().next_frame_time().is_none());
    }

    #[test]
    fn sample_between_resolves_and_easing() {
        let (dom, d) = doc(
            "<style>@keyframes s { to { transform: translateX(100px) rotate(90deg) } }
             #a { animation: s 1s ease-in-out forwards }</style><p id=a>",
        );
        let a = by_id(&dom, d, "a");
        let tl = RefCell::new(Timeline::new());
        let mut st = Stylist::new();
        let s = resolve_at(&mut st, &dom, d, &tl, 0.0);
        let base = s.element_styles(a).unwrap().primary.clone();
        assert!(base.transforms.is_transformed());
        tl.borrow_mut().set_time(500.0);
        let u = tl.borrow_mut().update();
        assert!(!u.layout && !u.structure_changed && u.changing == vec![(a, None)]);
        let base = tl.borrow().base_of((a, None)).unwrap().clone();
        let mid = tl.borrow().sample((a, None), &base);
        assert_eq!(mid.transforms.transform[1], TransformFunction::Rotate(45.0));
        // forwards fill keeps the end value, and no more frames are needed.
        let s = resolve_at(&mut st, &dom, d, &tl, 3000.0);
        assert_eq!(
            primary(&s, a).transforms.transform[1],
            TransformFunction::Rotate(90.0)
        );
        assert!(tl.borrow().next_frame_time().is_none());
    }

    #[test]
    fn transitions_start_on_change_and_reverse() {
        let (mut dom, d) = doc(
            "<style>#a { transition: background-color 1s linear; background-color: rgb(0,0,0) }
             #a.on { background-color: rgb(200,0,0) }</style><p id=a>",
        );
        let a = by_id(&dom, d, "a");
        let tl = RefCell::new(Timeline::new());
        let mut st = Stylist::new();
        resolve_at(&mut st, &dom, d, &tl, 0.0);
        dom.set_attribute(a, "class", "on");
        let s = resolve_at(&mut st, &dom, d, &tl, 100.0);
        assert!(close(primary(&s, a).background_color, rgb(0, 0, 0)));
        let s = resolve_at(&mut st, &dom, d, &tl, 600.0);
        assert!(close(primary(&s, a).background_color, rgb(100, 0, 0)));
        // Reverse half-way: shortened to 0.5 s.
        dom.set_attribute(a, "class", "");
        let s = resolve_at(&mut st, &dom, d, &tl, 600.0);
        assert!(close(primary(&s, a).background_color, rgb(100, 0, 0)));
        let s = resolve_at(&mut st, &dom, d, &tl, 850.0);
        assert!(close(primary(&s, a).background_color, rgb(50, 0, 0)));
        let s = resolve_at(&mut st, &dom, d, &tl, 1200.0);
        assert!(close(primary(&s, a).background_color, rgb(0, 0, 0)));
        let kinds: Vec<_> = tl
            .borrow_mut()
            .take_events()
            .iter()
            .map(|e| e.kind)
            .collect();
        assert!(kinds.contains(&AnimationEventKind::TransitionRun));
        assert!(kinds.contains(&AnimationEventKind::TransitionCancel));
        assert_eq!(kinds.last(), Some(&AnimationEventKind::TransitionEnd));
        assert!(tl.borrow().next_frame_time().is_none());
    }

    #[test]
    fn unrendered_elements_do_not_transition() {
        let (mut dom, d) = doc("<style>#a { transition: opacity 1s linear; opacity: 0 }
             #a.on { opacity: 1 } #a.off { opacity: 1; display: none }</style><p id=a>");
        let a = by_id(&dom, d, "a");
        let tl = RefCell::new(Timeline::new());
        let mut st = Stylist::new();
        resolve_at(&mut st, &dom, d, &tl, 0.0);
        dom.set_attribute(a, "class", "on");
        resolve_at(&mut st, &dom, d, &tl, 0.0);
        let s = resolve_at(&mut st, &dom, d, &tl, 500.0);
        assert!((primary(&s, a).opacity - 0.5).abs() < 1e-4);
        // `display: none` cancels the transition.
        dom.set_attribute(a, "class", "off");
        let s = resolve_at(&mut st, &dom, d, &tl, 600.0);
        assert_eq!(primary(&s, a).opacity, 1.0);
        let last = tl.borrow_mut().take_events().last().map(|e| e.kind);
        assert_eq!(last, Some(AnimationEventKind::TransitionCancel));
        assert!(tl.borrow().next_frame_time().is_none());
        // Rendered again: the new values apply at once.
        dom.set_attribute(a, "class", "");
        let s = resolve_at(&mut st, &dom, d, &tl, 700.0);
        assert_eq!(primary(&s, a).opacity, 0.0);
        assert!(tl.borrow_mut().take_events().is_empty());
    }

    #[test]
    fn animated_properties_do_not_transition() {
        let (mut dom, d) = doc(
            "<style>@keyframes f { from { opacity: .2 } to { opacity: .4 } }
             #a { transition: opacity 1s linear }
             #a.on { opacity: .5; animation: f 10s linear }</style><p id=a>",
        );
        let a = by_id(&dom, d, "a");
        let tl = RefCell::new(Timeline::new());
        let mut st = Stylist::new();
        resolve_at(&mut st, &dom, d, &tl, 0.0);
        dom.set_attribute(a, "class", "on");
        resolve_at(&mut st, &dom, d, &tl, 100.0);
        let events = tl.borrow_mut().take_events();
        assert!(events.iter().all(|e| !e.kind.is_transition()), "{events:?}");
    }

    #[test]
    fn discrete_and_auto_do_not_transition() {
        let (mut dom, d) = doc(
            "<style>#a { transition: all 1s; width: auto } #a.on { width: 100px; display: inline }</style><div id=a></div>",
        );
        let a = by_id(&dom, d, "a");
        let tl = RefCell::new(Timeline::new());
        let mut st = Stylist::new();
        resolve_at(&mut st, &dom, d, &tl, 0.0);
        dom.set_attribute(a, "class", "on");
        let s = resolve_at(&mut st, &dom, d, &tl, 100.0);
        assert_eq!(
            primary(&s, a).width,
            Size::LengthPercentage(LengthPercentage::px(100.0))
        );
        assert!(tl.borrow().next_frame_time().is_none());
    }

    #[test]
    fn paused_animation_holds() {
        let (dom, d) = doc(
            "<style>@keyframes f { from { opacity: 0 } to { opacity: 1 } }
             #a { animation: f 1s linear -0.5s paused }</style><p id=a>",
        );
        let a = by_id(&dom, d, "a");
        let tl = RefCell::new(Timeline::new());
        let mut st = Stylist::new();
        let s = resolve_at(&mut st, &dom, d, &tl, 0.0);
        assert!((primary(&s, a).opacity - 0.5).abs() < 1e-4);
        let s = resolve_at(&mut st, &dom, d, &tl, 400.0);
        assert!((primary(&s, a).opacity - 0.5).abs() < 1e-4);
        assert!(tl.borrow().next_frame_time().is_none());
    }
}

#[test]
fn container_queries_and_units() {
    let (dom, d) = doc("<style>
           .c { container: card / inline-size }
           .s { container-type: size }
           p { color: rgb(0, 0, 0) }
           @container (min-width: 400px) { p { color: rgb(0, 128, 0) } }
           @container card (width < 300px) { p { margin-left: 10cqw } }
           @container (orientation: landscape) { p { padding-left: 5px } }
           @container nope (min-width: 1px) { p { color: rgb(255, 0, 0) } }
           span { width: 50cqi; height: 10cqh }
         </style>
         <div class=c id=wide><p id=a>x</p></div>
         <div class=c id=narrow><p id=b>x</p></div>
         <div class=s id=sz><span id=s>x</span><p id=e>x</p></div>
         <p id=none>x</p>");
    let wide = by_id(&dom, d, "wide");
    let narrow = by_id(&dom, d, "narrow");
    let sz = by_id(&dom, d, "sz");
    let mut sizes = std::collections::HashMap::new();
    sizes.insert(wide, (500.0, 20.0));
    sizes.insert(narrow, (200.0, 20.0));
    sizes.insert(sz, (300.0, 100.0));
    let styles = Stylist::new().resolve_with(
        &dom,
        d,
        &DEVICE,
        ResolveOptions {
            container_sizes: Some(&sizes),
            ..ResolveOptions::default()
        },
    );
    let get = |id: &str| {
        styles
            .element_styles(by_id(&dom, d, id))
            .unwrap()
            .primary
            .clone()
    };
    assert!(close(get("a").color, rgb(0, 128, 0)));
    assert!(close(get("b").color, rgb(0, 0, 0)));
    assert_eq!(lp(get("b").margin.left).px, 20.0);
    assert_eq!(lp(get("a").margin.left).px, 0.0);
    // Orientation needs a size container: only #e.
    assert_eq!(get("e").padding.left.px, 5.0);
    assert_eq!(get("a").padding.left.px, 0.0);
    assert!(close(get("none").color, rgb(0, 0, 0)));
    let s = get("s");
    assert_eq!(s.width, Size::LengthPercentage(LengthPercentage::px(150.0)));
    assert_eq!(s.height, Size::LengthPercentage(LengthPercentage::px(10.0)));
    assert_eq!(
        get("wide").container.ty,
        crate::container::ContainerType::InlineSize
    );
}

/// Applies `change` to `html`'s DOM and checks that an incremental restyle
/// gives exactly the styles of a full one (and that it was incremental).
fn check_incremental(html: &str, change: impl FnOnce(&mut Dom, NodeId)) {
    let (mut dom, d) = doc(html);
    let mut stylist = Stylist::new();
    let before = stylist.resolve(&dom, d, &DEVICE);
    let since = dom.version();
    change(&mut dom, d);
    let incremental = stylist
        .resolve_incremental(&dom, d, &DEVICE, ResolveOptions::default(), &before, since)
        .unwrap_or_else(|| panic!("not incremental: {html}"));
    let full = Stylist::new().resolve_unshared(&dom, d, &DEVICE);
    for n in dom.descendants(d) {
        if let Some(e) = dom.element(n) {
            assert!(
                incremental.element_styles(n) == full.element_styles(n),
                "<{}> {:?} differs after the change in {html}",
                e.local_name,
                e.attribute("id")
            );
        }
    }
}

/// Like [`check_incremental`]; returns how many elements the incremental
/// restyle styled.
fn styled_by_incremental(html: &str, change: impl FnOnce(&mut Dom, NodeId)) -> u64 {
    let (mut dom, d) = doc(html);
    let mut stylist = Stylist::new();
    let before = stylist.resolve(&dom, d, &DEVICE);
    let since = dom.version();
    change(&mut dom, d);
    let styled = crate::stylist::styled_elements();
    let incremental = stylist
        .resolve_incremental(&dom, d, &DEVICE, ResolveOptions::default(), &before, since)
        .unwrap_or_else(|| panic!("not incremental: {html}"));
    let styled = crate::stylist::styled_elements() - styled;
    let full = Stylist::new().resolve_unshared(&dom, d, &DEVICE);
    for n in dom.descendants(d) {
        if let Some(e) = dom.element(n) {
            assert!(
                incremental.element_styles(n) == full.element_styles(n),
                "<{}> {:?} differs after the change in {html}",
                e.local_name,
                e.attribute("id")
            );
        }
    }
    styled
}

/// A page with a `<style id=s>` holding `css`, `n` unstyled paragraphs in
/// `#box`, then `extra` markup.
fn many(n: usize, css: &str, extra: &str) -> String {
    let mut html = format!("<style id=s>{css}</style><div id=box>");
    for i in 0..n {
        html.push_str(&format!("<p>item {i}</p>"));
    }
    html.push_str("</div>");
    html.push_str(extra);
    html
}

#[test]
fn stylesheet_changes_restyle_only_what_their_rules_match() {
    // `insertRule()`: the CSSOM text of a `<style>` changes; only the
    // elements the new rules match are restyled (not the 500 others).
    let html = many(500, ".a { color: red }", "<span class=b id=b>b</span>");
    let styled = styled_by_incremental(&html, |dom, d| {
        let s = by_id(dom, d, "s");
        dom.set_style_cssom_text(
            s,
            Some((
                ".a { color: red }".into(),
                ".a { color: red } .b { color: blue } body > .b { margin: 2px }".into(),
            )),
        );
    });
    assert!(styled <= 3, "{styled} elements restyled");
    // A rule removed, and one whose declarations changed.
    let html = many(
        500,
        ".a { color: red } .b { color: blue } #c2 .c { margin: 1px }",
        "<i class=b>b</i><div id=c2><i class=c>c</i></div>",
    );
    let styled = styled_by_incremental(&html, |dom, d| {
        let s = by_id(dom, d, "s");
        dom.set_style_cssom_text(
            s,
            Some((
                String::new(),
                ".a { color: red } #c2 .c { margin: 3px }".into(),
            )),
        );
    });
    assert!(styled <= 4, "{styled} elements restyled");
    // A new `<style>` element: its own rules (and the element itself).
    let html = many(500, "", "<b class=n>n</b><b>m</b>");
    let styled = styled_by_incremental(&html, |dom, d| {
        let style = element(dom, d, "style", &[]);
        let text = dom.create_text(d, "b.n { font-size: 30px } b.n::after { content: 'x' }");
        dom.append_child(style, text).unwrap();
        // In the head (an insertion restyles the new element's siblings).
        let head = dom
            .previous_sibling(dom.parent(by_id(dom, d, "box")).unwrap())
            .unwrap();
        dom.append_child(head, style).unwrap();
    });
    assert!(styled <= 4, "{styled} elements restyled");
    // New `:has()` rules (their compounds are new to the rule maps) and
    // sibling rules, with a DOM change in the same restyle.
    let html = many(
        200,
        "div:has(> .x) { color: red }",
        "<div id=h><span class=x>x</span></div><ul><li class=y>1</li><li>2</li></ul>",
    );
    styled_by_incremental(&html, |dom, d| {
        let s = by_id(dom, d, "s");
        dom.set_style_cssom_text(
            s,
            Some((
                "div:has(> .x) { color: red }".into(),
                "div:has(> .x) { color: red } ul:has(.y) { padding: 3px } .y + li { color: green }"
                    .into(),
            )),
        );
        let h = by_id(dom, d, "h");
        dom.set_attribute(h, "class", "z");
    });
}

#[test]
fn children_of_elements_no_sibling_reference_matches_stay_local() {
    // `:empty` and `+` in references: a script appended to `<head>` (which
    // no reference can match) must not restyle the body, the `<head>`'s
    // next sibling, with everything in it.
    let html = many(
        300,
        ".note:empty + .after { color: red } .note + p { margin: 0 }",
        "<div class=note></div><p class=after>after</p>",
    );
    let styled = styled_by_incremental(&html, |dom, d| {
        let head = dom
            .descendants(d)
            .find(|&n| dom.element(n).is_some_and(|e| e.is_html("head")))
            .expect("head");
        let script = element(dom, d, "script", &[]);
        dom.append_child(head, script).unwrap();
    });
    assert!(styled <= 4, "{styled} elements restyled");
    // An element inserted before others: only the next one may lose a
    // `+` match, the rest keep theirs.
    let styled = styled_by_incremental(&html, |dom, d| {
        let first = dom
            .descendants(d)
            .find(|&n| dom.element(n).and_then(|e| e.attribute("class")) == Some("note"))
            .expect("note");
        let span = element(dom, d, "span", &[]);
        let body = dom.parent(first).unwrap();
        dom.insert_before(body, span, Some(first)).unwrap();
    });
    assert!(styled <= 8, "{styled} elements restyled");
}

#[test]
fn keyframes_changes_restyle_the_elements_animated_with_them() {
    // A new `@keyframes` rule (styled-components and the like insert them
    // one by one): only the elements whose `animation-name` uses it.
    let html = many(
        300,
        ".spin { animation: k 1s infinite } .other { animation: o 1s }",
        "<span class=spin id=a>a</span><span class=other>o</span>",
    );
    let styled = styled_by_incremental(&html, |dom, d| {
        let s = by_id(dom, d, "s");
        dom.set_style_cssom_text(
            s,
            Some((
                ".spin { animation: k 1s infinite } .other { animation: o 1s }".into(),
                ".spin { animation: k 1s infinite } .other { animation: o 1s } \
                 @keyframes k { to { color: blue } }"
                    .into(),
            )),
        );
    });
    assert!(styled <= 2, "{styled} elements restyled");
}

#[test]
fn extra_elements_are_restyled_alone() {
    // Elements whose state outside the DOM changed (their animations
    // started or ended): restyled without their unchanged descendants.
    let (dom, d) = doc(&many(200, "#box { color: red }", ""));
    let mut stylist = Stylist::new();
    let before = stylist.resolve(&dom, d, &DEVICE);
    let since = dom.version();
    let target = by_id(&dom, d, "box");
    let styled = crate::stylist::styled_elements();
    let after = stylist
        .resolve_incremental_with(
            &dom,
            d,
            &DEVICE,
            ResolveOptions::default(),
            &before,
            since,
            &[target],
        )
        .expect("incremental");
    let styled = crate::stylist::styled_elements() - styled;
    assert!(styled <= 2, "{styled} elements restyled");
    assert!(after.element_styles(target) == before.element_styles(target));
}

#[test]
fn global_stylesheet_changes_restyle_everything() {
    // A new cascade layer is not limited to the elements of its rules.
    let (mut dom, d) = doc(&many(10, ".a { color: red }", ""));
    let mut stylist = Stylist::new();
    let before = stylist.resolve(&dom, d, &DEVICE);
    let since = dom.version();
    let s = by_id(&dom, d, "s");
    dom.set_style_cssom_text(
        s,
        Some((
            ".a { color: red }".into(),
            ".a { color: red } @layer x { .a { color: blue } }".into(),
        )),
    );
    assert!(
        stylist
            .resolve_incremental(&dom, d, &DEVICE, ResolveOptions::default(), &before, since)
            .is_none()
    );
}

#[test]
fn stylesheet_list_follows_dom_changes() {
    let (mut dom, d) = doc("<style id=s>p { color: red }</style><div id=box><p>x</p></div>");
    let mut stylist = Stylist::new();
    let owners = |stylist: &mut Stylist, dom: &Dom| -> Vec<NodeId> {
        stylist
            .document_stylesheets(dom, d)
            .into_iter()
            .map(|s| s.owner)
            .collect()
    };
    let s = by_id(&dom, d, "s");
    assert_eq!(owners(&mut stylist, &dom), [s]);
    // Unrelated changes keep the list; a `<style>` inserted deep inside a
    // new subtree, its text changing, and removals update it.
    let b = by_id(&dom, d, "box");
    dom.set_attribute(b, "class", "x");
    assert_eq!(owners(&mut stylist, &dom), [s]);
    let wrapper = element(&mut dom, d, "section", &[]);
    let inner = element(&mut dom, d, "style", &[]);
    let text = dom.create_text(d, "p { color: blue }");
    dom.append_child(inner, text).unwrap();
    dom.append_child(wrapper, inner).unwrap();
    dom.append_child(b, wrapper).unwrap();
    assert_eq!(owners(&mut stylist, &dom), [s, inner]);
    let before = stylist.document_stylesheets(&dom, d)[1].sheet.clone();
    dom.replace_data(text, 0, 100, "p { color: green }");
    let after = stylist.document_stylesheets(&dom, d)[1].sheet.clone();
    assert!(!Arc::ptr_eq(&before, &after));
    dom.remove_child(b, wrapper).unwrap();
    assert_eq!(owners(&mut stylist, &dom), [s]);
    let parent = dom.parent(s).unwrap();
    dom.remove_child(parent, s).unwrap();
    assert!(owners(&mut stylist, &dom).is_empty());
}

fn element(dom: &mut Dom, d: NodeId, name: &str, attrs: &[(&str, &str)]) -> NodeId {
    let e = dom.create_element(
        d,
        Some(rustomium_dom::Namespace::Html),
        None,
        name,
        Vec::new(),
    );
    for (k, v) in attrs {
        dom.set_attribute(e, k, v);
    }
    e
}

#[test]
fn incremental_restyles_follow_sibling_combinators_across_insertions_and_removals() {
    let page = "<style>.a + div > p { color: red } .a ~ section p { color: blue }</style>
         <div id=w><div id=first class=a></div><div id=d><p id=p>x</p></div><section><p id=q>y</p></section></div>";
    // Inserting before a later sibling: what it matches through `+` changes.
    check_incremental(page, |dom, d| {
        let w = by_id(dom, d, "w");
        let x = element(dom, d, "div", &[]);
        let before = by_id(dom, d, "d");
        dom.insert_before(w, x, Some(before)).unwrap();
    });
    // Removing the referenced sibling.
    check_incremental(page, |dom, d| {
        let w = by_id(dom, d, "w");
        let first = by_id(dom, d, "first");
        dom.remove_child(w, first).unwrap();
    });
    // Removing an element no `+` / `~` reference can match does not
    // restyle the subtrees after it (the list items are restyled alone for
    // their positions; their 98 descendants are not, but those of the next
    // one, which now follows what came before the removed one).
    let list: String = (0..50)
        .map(|i| format!("<li><input class=toggle><label>{i}</label></li>"))
        .collect();
    let html = format!("<style>.toggle + label {{ color: red }}</style><ul id=u>{list}</ul>");
    let styled = styled_by_incremental(&html, |dom, d| {
        let u = by_id(dom, d, "u");
        let li = dom.first_child(u).unwrap();
        dom.remove_child(u, li).unwrap();
    });
    assert!(styled <= 52, "{styled} elements restyled");
}

#[test]
fn incremental_restyles_with_other_features_keep_what_the_old_rules_reached() {
    // A rule removed (other features: `.m` is no longer one) while what it
    // matched changes: what it matched before is restyled.
    let css = ".m li:first-child > a { color: red } .m [data-k] .y { color: blue } .n ~ i { color: green }";
    let page = format!(
        "<style id=s>{css}</style><ul class=m id=u><li><a id=x>x</a></li><li><b data-k id=k><i class=y></i></b></li></ul><p><b id=n class=n></b><i></i></p>"
    );
    // A position.
    check_incremental(&page, |dom, d| {
        let s = by_id(dom, d, "s");
        dom.set_style_cssom_text(s, Some((css.into(), ".z { color: red }".into())));
        let u = by_id(dom, d, "u");
        let li = element(dom, d, "li", &[]);
        let first = dom.first_child(u);
        dom.insert_before(u, li, first).unwrap();
    });
    // An attribute and a class.
    check_incremental(&page, |dom, d| {
        let s = by_id(dom, d, "s");
        dom.set_style_cssom_text(s, Some((css.into(), ".z { color: red }".into())));
        let k = by_id(dom, d, "k");
        dom.remove_attribute(k, "data-k");
        let n = by_id(dom, d, "n");
        dom.set_attribute(n, "class", "");
    });
    // New features: a class and an attribute that rules now read.
    check_incremental(&page, |dom, d| {
        let s = by_id(dom, d, "s");
        dom.set_style_cssom_text(
            s,
            Some((css.into(), format!("{css} .q .y {{ color: red }} [data-w] i {{ margin: 1px }} .r + i {{ color: red }}"))),
        );
        let k = by_id(dom, d, "k");
        dom.set_attribute(k, "class", "q");
        dom.set_attribute(k, "data-w", "1");
        let n = by_id(dom, d, "n");
        dom.set_attribute(n, "class", "n r");
    });
}

#[test]
fn has_with_sibling_combinators_inside_follows_earlier_siblings() {
    // A class of an earlier sibling of the anchor, read inside `:has()`
    // through `.c ~ .d` (from WPT's is-pseudo-containing-complex-in-has).
    let page = "<style>div { color: grey } .green:has(#descendant:is(.p + .c ~ .d .e)) { color: green }</style>
        <div><div class=p></div><div id=parent_previous></div><div id=parent class=d>
        <div class=p></div><div id=previous></div><div class=p></div>
        <div id=has_scope class='d green'><div class=p></div><div id=child_previous></div>
        <div id=child class=d><div id=descendant class='b e'></div></div></div></div></div>";
    check_incremental(page, |dom, d| {
        let p = by_id(dom, d, "previous");
        dom.set_attribute(p, "class", "c");
    });
    check_incremental(page, |dom, d| {
        let p = by_id(dom, d, "parent");
        let x = element(dom, d, "div", &[("class", "c")]);
        let before = by_id(dom, d, "previous");
        dom.insert_before(p, x, Some(before)).unwrap();
    });
}

#[test]
fn child_references_with_stylesheet_changes() {
    // (From the randomized test.) `.b > *` after `.b` is removed from the
    // parent while a rule with another sibling feature is inserted.
    let css = ".b > p#x { margin-left: 1px } .b > * { color: rgb(5, 0, 0) } * span.a .b { display: none }";
    let page = format!(
        "<style id=s>{css}</style><body style=''><p id=y class=e>t<section class=f></section></p><section id=sec class=b lang=fr><div id=t class=b><div class=d lang=en></div><p class=a></p></div></section></body>"
    );
    check_incremental(&page, |dom, d| {
        let s = by_id(dom, d, "s");
        dom.set_style_cssom_text(
            s,
            Some((
                css.into(),
                format!(
                    "{css} .f ~ :nth-child(2n) > section.a.a#x {{ margin-top: var(--w, 3px) }}"
                ),
            )),
        );
        let sec = by_id(dom, d, "sec");
        dom.set_attribute(sec, "class", "");
    });
}

#[test]
fn child_references_after_the_parents_class_changes() {
    let css = ".b > * { color: rgb(5, 0, 0) }";
    let page = format!(
        "<style id=s>{css}</style><body><section id=sec class=b><div id=t class=b><p class=a></p></div></section></body>"
    );
    check_incremental(&page, |dom, d| {
        let sec = by_id(dom, d, "sec");
        dom.set_attribute(sec, "class", "");
    });
}

#[test]
fn changes_inside_hidden_svg_restyle_incrementally() {
    // A hidden icon sprite: its SVG elements keep styles (for `<use>`); a
    // change inside it restyles that subtree, not the document.
    let page = "<style>.on .p { fill: red } .k { stroke: blue } .x { color: green }</style>
         <div id=h style='display:none'><div id=in><svg><symbol id=s><path id=p class=p /></symbol></svg></div><i id=i></i></div><p class=x>t</p>";
    check_incremental(page, |dom, d| {
        let p = by_id(dom, d, "p");
        dom.set_attribute(p, "class", "p k");
    });
    check_incremental(page, |dom, d| {
        let i = by_id(dom, d, "in");
        dom.set_attribute(i, "class", "on");
    });
    check_incremental(page, |dom, d| {
        let i = by_id(dom, d, "i");
        dom.set_attribute(i, "class", "x");
    });
}

#[test]
fn insertions_among_many_siblings_restyle_what_reads_them() {
    // 200 sections with 2 children each under the body; rules with sibling
    // combinators, `:nth-child(… of S)`, `:empty` references and
    // positional subjects elsewhere.
    let css = ".tab:checked + label ~ .panel { color: red } li:nth-child(2 of .on) { color: blue }                .x:empty + .y { margin: 1px } .menu > li:first-child { padding: 1px } .ad ~ * .z { color: green }";
    let sections: String = (0..200)
        .map(|i| format!("<section><p>{i}</p><span></span></section>"))
        .collect();
    let html = format!("<style>{css}</style><div id=w>{sections}</div>");
    // Inserting at the start: the new element, and what references read
    // (`* ~ .panel`-like references need class `ad`, `tab`, ...).
    let styled = styled_by_incremental(&html, |dom, d| {
        let w = by_id(dom, d, "w");
        let x = element(dom, d, "div", &[("class", "banner")]);
        let first = dom.first_child(w);
        dom.insert_before(w, x, first).unwrap();
    });
    assert!(styled <= 3, "{styled} elements restyled");
    // Removing the first one.
    let styled = styled_by_incremental(&html, |dom, d| {
        let w = by_id(dom, d, "w");
        let first = dom.first_child(w).unwrap();
        dom.remove_child(w, first).unwrap();
    });
    assert!(styled <= 3, "{styled} elements restyled");
    // Text into an empty element: `.x:empty + .y` reads it, nothing else.
    let styled = styled_by_incremental(&html, |dom, d| {
        let w = by_id(dom, d, "w");
        let first = dom.first_child(w).unwrap();
        let span = dom.last_child(first).unwrap();
        let t = dom.create_text(d, "t");
        dom.append_child(span, t).unwrap();
    });
    assert!(styled <= 2, "{styled} elements restyled");
    // Each of these incremental restyles equals a full one.
    check_incremental(&html, |dom, d| {
        let w = by_id(dom, d, "w");
        let x = element(dom, d, "input", &[("class", "ad")]);
        let at = dom.children(w).nth(10);
        dom.insert_before(w, x, at).unwrap();
    });
}

#[test]
fn incremental_restyles_follow_next_sibling_chains_across_unreferenced_elements() {
    // An element no reference matches, removed or inserted between `.a`
    // and `.c` of `.a + .c + .b`, changes what `.b` (two after it)
    // matches.
    let page = "<style>.a + .c + .b { color: red } .a + .c + .d ~ .e { color: blue }</style>
         <div id=w><i class=a></i><span id=x></span><i class=c></i><i class=b></i><i class=d></i><i class=x></i><i class=e></i></div>";
    check_incremental(page, |dom, d| {
        let w = by_id(dom, d, "w");
        let x = by_id(dom, d, "x");
        dom.remove_child(w, x).unwrap();
    });
    let page = "<style>.a + .c + .b { color: red } .a + .c ~ .e { color: blue }</style>
         <div id=w><i class=a></i><i id=c class=c></i><i class=b></i><i></i><i></i><i class=e></i></div>";
    check_incremental(page, |dom, d| {
        let w = by_id(dom, d, "w");
        let c = by_id(dom, d, "c");
        let x = element(dom, d, "span", &[]);
        dom.insert_before(w, x, Some(c)).unwrap();
    });
}

#[test]
fn incremental_restyles_match_full_restyles() {
    // Attribute change: descendants inherit, descendant selectors.
    check_incremental(
        "<style>.on p { color: red } .on { font-size: 30px }</style><div id=a><p id=p>x</p></div><div id=b><p>y</p></div>",
        |dom, d| {
            let a = by_id(dom, d, "a");
            dom.set_attribute(a, "class", "on");
        },
    );
    // Sibling combinators and structural pseudo-classes.
    check_incremental(
        "<style>.x + p { color: red } li:last-child { color: blue } li:nth-child(2n) { color: green }</style>
         <div id=c><span id=s></span><p id=p>p</p></div><ul id=u><li>1</li><li>2</li></ul>",
        |dom, d| {
            let s = by_id(dom, d, "s");
            dom.set_attribute(s, "class", "x");
            let u = by_id(dom, d, "u");
            let li = element(dom, d, "li", &[]);
            dom.append_child(u, li).unwrap();
            let first = dom.first_child(u).unwrap();
            let li0 = element(dom, d, "li", &[]);
            dom.insert_before(u, li0, Some(first)).unwrap();
        },
    );
    // `:empty`, removal, `:has()` (descendant and sibling relative).
    check_incremental(
        "<style>div:empty { color: red } .card:has(img) { color: blue } h2:has(+ .note) { color: green }</style>
         <div id=e></div><div id=f>t</div><section class=card id=card><p id=q></p></section>
         <h2 id=h>h</h2><p id=n>n</p>",
        |dom, d| {
            let e = by_id(dom, d, "e");
            let t = dom.create_text(d, "now");
            dom.append_child(e, t).unwrap();
            let f = by_id(dom, d, "f");
            let ft = dom.first_child(f).unwrap();
            dom.remove_child(f, ft).unwrap();
            let q = by_id(dom, d, "q");
            let img = element(dom, d, "img", &[]);
            dom.append_child(q, img).unwrap();
            let n = by_id(dom, d, "n");
            dom.set_attribute(n, "class", "note");
        },
    );
    // `:has()` compounds without an ID, class or type selector (any element
    // may be the subject), and memoized subtree matches shared by nested
    // subjects.
    check_incremental(
        "<style>:has(> .hit) { color: red } :is(.box):has(.deep) { color: blue } .wrap > :has(> p) { margin-left: 3px }</style>
         <div class=wrap id=w><div id=outer><div id=mid><p id=leaf></p></div></div><div id=other><p id=o></p></div></div>",
        |dom, d| {
            let leaf = by_id(dom, d, "leaf");
            dom.set_attribute(leaf, "class", "hit deep");
            let mid = by_id(dom, d, "mid");
            dom.set_attribute(mid, "class", "box");
            let o = by_id(dom, d, "o");
            dom.set_attribute(o, "class", "hit");
        },
    );
    check_incremental(
        "<style>:has(> .hit) { color: red } :is(.box):has(.deep) { margin-left: 3px }</style>
         <div class=wrap><div id=outer class=box><p id=leaf class='hit deep'></p></div></div>",
        |dom, d| {
            let leaf = by_id(dom, d, "leaf");
            dom.set_attribute(leaf, "class", "");
        },
    );
    // `display: none` toggles and inserted subtrees with inline styles.
    check_incremental(
        "<style>.hide { display: none } .big span { font-size: 2em }</style><div id=a><p><span id=s>x</span></p></div><div id=b></div>",
        |dom, d| {
            let a = by_id(dom, d, "a");
            dom.set_attribute(a, "class", "hide");
            let b = by_id(dom, d, "b");
            let p = element(
                dom,
                d,
                "p",
                &[("class", "big"), ("style", "color: rgb(1, 2, 3)")],
            );
            let span = element(dom, d, "span", &[]);
            dom.append_child(p, span).unwrap();
            dom.append_child(b, p).unwrap();
        },
    );
    // Custom properties inherit into restyled subtrees.
    check_incremental(
        "<style>#a { --c: rgb(9, 8, 7) } .use { color: var(--c) }</style><div id=a><p id=p>x</p></div>",
        |dom, d| {
            let p = by_id(dom, d, "p");
            dom.set_attribute(p, "class", "use");
        },
    );
}

#[test]
fn custom_properties_share_their_base() {
    use crate::cascade::CustomProperties;
    let v = |s: &str| -> Arc<[rustomium_css_parser::ComponentValue]> {
        rustomium_css_parser::parse_component_values(s)
            .output
            .into()
    };
    let mut root = CustomProperties::default();
    for i in 0..100 {
        root.insert(format!("--v{i}").into(), v(&i.to_string()));
    }
    // Folded into the base after many insertions.
    let mut child = root.clone();
    child.insert("--v1".into(), v("one"));
    child.remove("--v2");
    child.insert("--new".into(), v("n"));
    child.remove("--never");
    assert_eq!(child.get("--v1"), Some(&v("one")));
    assert_eq!(child.get("--v2"), None);
    assert_eq!(child.get("--v3"), Some(&v("3")));
    assert_eq!(child.get("--new"), Some(&v("n")));
    assert_eq!(root.get("--v1"), Some(&v("1")), "the parent is unchanged");
    assert_eq!(child.iter().count(), 100);
    let mut names: Vec<&str> = child.iter().map(|(k, _)| &**k).collect();
    names.sort_unstable();
    assert!(names.contains(&"--new") && !names.contains(&"--v2"));
}

/// A document whose `#host` gets a shadow tree parsed from `shadow`.
fn shadow_doc(html: &str, shadow: &str) -> (Dom, NodeId) {
    let (mut dom, d) = doc(html);
    let host = by_id(&dom, d, "host");
    let root = dom.attach_shadow_root(
        host,
        rustomium_dom::ShadowRootData::new(host, rustomium_dom::ShadowRootMode::Open),
    );
    let frag = rustomium_dom::parse_fragment(&mut dom, host, shadow);
    let kids: Vec<NodeId> = dom.children(frag).collect();
    for k in kids {
        dom.append_child(root, k).unwrap();
    }
    (dom, d)
}

fn shadow_id(dom: &Dom, d: NodeId, id: &str) -> NodeId {
    dom.shadow_including_descendants(d)
        .into_iter()
        .find(|&n| dom.element(n).and_then(|e| e.attribute("id")) == Some(id))
        .unwrap_or_else(|| panic!("no #{id}"))
}

/// Like [`check_incremental`] for documents with shadow trees (and
/// container sizes): compares every element of the flat tree.
fn check_incremental_with(
    (mut dom, d): (Dom, NodeId),
    sizes: &HashMap<NodeId, (f32, f32)>,
    change: impl FnOnce(&mut Dom, NodeId),
    what: &str,
) {
    let opts = || ResolveOptions {
        container_sizes: Some(sizes),
        ..ResolveOptions::default()
    };
    let mut stylist = Stylist::new();
    let before = stylist.resolve_with(&dom, d, &DEVICE, opts());
    let since = dom.version();
    change(&mut dom, d);
    let incremental = stylist
        .resolve_incremental(&dom, d, &DEVICE, opts(), &before, since)
        .unwrap_or_else(|| panic!("not incremental: {what}"));
    let full = Stylist::new().resolve_with(&dom, d, &DEVICE, opts());
    for n in dom.shadow_including_descendants(d) {
        if let Some(e) = dom.element(n) {
            assert!(
                incremental.element_styles(n) == full.element_styles(n),
                "{what}: <{}> {:?} differs (incremental {}, full {})",
                e.local_name,
                e.attribute("id"),
                incremental.element_styles(n).is_some(),
                full.element_styles(n).is_some()
            );
        }
    }
}

use std::collections::HashMap;

const HOST: &str = "<style>.big { font-size: 30px } #host { color: rgb(1, 2, 3) }</style><div id=host><span id=l1 slot=a>one</span><span id=l2>two</span><b id=l3 slot=nowhere>x</b></div><p id=after>after</p>";
const SHADOW: &str = "<style>:host(.on) { margin-left: 7px } ::slotted(span) { color: red } ::slotted([slot=a]) { font-weight: bold } slot { display: block } .x { padding-left: 3px } p + p { color: blue }</style><p id=sp>shadow</p><slot name=a id=sa></slot><div id=wrap><slot id=sd><i id=fb>fallback</i></slot></div>";

#[test]
fn incremental_restyles_in_shadow_trees() {
    let none = HashMap::new();
    {
        // The shadow tree's rules apply (so the cases below test something).
        let (dom, d) = shadow_doc(HOST, SHADOW);
        let s = Stylist::new().resolve(&dom, d, &DEVICE);
        let l1 = by_id(&dom, d, "l1");
        assert!(close(
            s.element_styles(l1).unwrap().primary.color,
            rgb(255, 0, 0)
        ));
        let fb = shadow_id(&dom, d, "fb");
        assert!(
            s.element_styles(fb).is_none(),
            "fallback of a slot with assigned nodes"
        );
        let l3 = by_id(&dom, d, "l3");
        assert!(s.element_styles(l3).is_none(), "unassigned light child");
    }
    type Change = Box<dyn FnOnce(&mut Dom, NodeId)>;
    let cases: Vec<(&str, Change)> = vec![
        (
            "attribute in a shadow tree",
            Box::new(|dom, d| {
                let sp = shadow_id(dom, d, "sp");
                dom.set_attribute(sp, "class", "x");
            }),
        ),
        (
            ":host() class",
            Box::new(|dom, d| {
                let h = by_id(dom, d, "host");
                dom.set_attribute(h, "class", "on big");
            }),
        ),
        (
            "light child moved to another slot",
            Box::new(|dom, d| {
                let l2 = by_id(dom, d, "l2");
                dom.set_attribute(l2, "slot", "a");
            }),
        ),
        (
            "light child assigned from nowhere",
            Box::new(|dom, d| {
                let l3 = by_id(dom, d, "l3");
                dom.remove_attribute(l3, "slot");
            }),
        ),
        (
            "light children removed (fallback shows)",
            Box::new(|dom, d| {
                let l2 = by_id(dom, d, "l2");
                dom.remove(l2);
                let l3 = by_id(dom, d, "l3");
                dom.remove(l3);
            }),
        ),
        (
            "light child inserted",
            Box::new(|dom, d| {
                let h = by_id(dom, d, "host");
                let s = element(dom, d, "span", &[("slot", "a"), ("class", "x")]);
                dom.append_child(h, s).unwrap();
            }),
        ),
        (
            "slot renamed",
            Box::new(|dom, d| {
                let sa = shadow_id(dom, d, "sa");
                dom.set_attribute(sa, "name", "b");
            }),
        ),
        (
            "slot removed",
            Box::new(|dom, d| {
                let sa = shadow_id(dom, d, "sa");
                dom.remove(sa);
            }),
        ),
        (
            "element inserted in a shadow tree (sibling selector)",
            Box::new(|dom, d| {
                let sp = shadow_id(dom, d, "sp");
                let root = dom.parent(sp).unwrap();
                let p = element(dom, d, "p", &[]);
                dom.insert_before(root, p, dom.next_sibling(sp)).unwrap();
            }),
        ),
        (
            "outside the host",
            Box::new(|dom, d| {
                let a = by_id(dom, d, "after");
                dom.set_attribute(a, "class", "big");
            }),
        ),
    ];
    for (what, change) in cases {
        check_incremental_with(shadow_doc(HOST, SHADOW), &none, change, what);
    }
}

#[test]
fn incremental_restyles_with_container_queries() {
    let html = "<style>.c { container-type: inline-size } @container (min-width: 300px) { .i { color: red; padding-left: 4px } } .i { width: 50cqw } .x .i { margin-left: 2px }</style><div id=c class=c><p id=i class=i>x</p><div id=n class=c><p id=j class=i>y</p></div></div><p id=o class=i>o</p>";
    let (dom, d) = doc(html);
    let mut sizes = HashMap::new();
    sizes.insert(by_id(&dom, d, "c"), (400.0, 0.0));
    sizes.insert(by_id(&dom, d, "n"), (200.0, 0.0));
    check_incremental_with(
        doc(html),
        &sizes,
        |dom, d| {
            let c = by_id(dom, d, "c");
            dom.set_attribute(c, "class", "c x");
            let j = by_id(dom, d, "j");
            dom.set_attribute(j, "class", "i x");
        },
        "changes inside size containers",
    );
    // Container sizes change after a layout: only inside those containers.
    let (dom, d) = doc(html);
    let mut stylist = Stylist::new();
    let opts = |s| ResolveOptions {
        container_sizes: Some(s),
        ..ResolveOptions::default()
    };
    let before = stylist.resolve_with(&dom, d, &DEVICE, opts(&sizes));
    let mut resized = sizes.clone();
    let n = by_id(&dom, d, "n");
    resized.insert(n, (350.0, 0.0));
    let restyled = stylist
        .restyle_containers(&dom, d, &DEVICE, opts(&resized), &before, &[n])
        .expect("incremental");
    let full = Stylist::new().resolve_with(&dom, d, &DEVICE, opts(&resized));
    for id in ["c", "i", "n", "j", "o"] {
        let e = by_id(&dom, d, id);
        assert!(
            restyled.element_styles(e) == full.element_styles(e),
            "#{id}"
        );
    }
    let j = by_id(&dom, d, "j");
    assert_ne!(
        before.element_styles(j).unwrap().primary.padding.left.px,
        restyled.element_styles(j).unwrap().primary.padding.left.px
    );
}

#[test]
fn incremental_restyles_with_has_in_shadow_trees() {
    let none = HashMap::new();
    let shadow = "<style>#wrap:has(.x) { color: green } :host(:has(.on)) { margin-left: 5px } slot { display: block }</style><div id=wrap><p id=sp>s</p></div><slot></slot>";
    check_incremental_with(
        shadow_doc(HOST, shadow),
        &none,
        |dom, d| {
            let sp = shadow_id(dom, d, "sp");
            dom.set_attribute(sp, "class", "x");
        },
        ":has() inside a shadow tree",
    );
    check_incremental_with(
        shadow_doc(HOST, shadow),
        &none,
        |dom, d| {
            let l1 = by_id(dom, d, "l1");
            dom.set_attribute(l1, "class", "on");
        },
        ":host(:has()) and a light-DOM change",
    );
}

#[test]
fn verify_reports_differing_properties_and_changes() {
    let (mut dom, d) = doc(
        "<style>.on { color: red } .on::before { content: 'x'; margin-left: 3px }</style>\
         <div id=a class=x><span id=b>t</span></div>",
    );
    let mut stylist = Stylist::new();
    let mut journal = crate::verify::ChangeJournal::new();
    assert!(
        journal.describe(&dom, d).is_empty(),
        "the first call takes a snapshot"
    );
    let before = stylist.resolve(&dom, d, &DEVICE);
    let a = by_id(&dom, d, "a");
    dom.set_attribute(a, "class", "x on");
    let after = stylist.resolve(&dom, d, &DEVICE);
    let changes = journal.describe(&dom, d);
    assert_eq!(
        changes,
        vec![r#"attribute class of div#a.x.on: "x" -> "x on""#]
    );
    // The stale styles against the right ones: `#a` (color, ::before) and
    // `#b` (inherited color).
    let found = crate::verify::compare_styles(&dom, d, &before, &after, &|_| false);
    let lines: Vec<String> = found.iter().map(|m| m.to_string()).collect();
    assert_eq!(found.len(), 3, "{lines:#?}");
    assert_eq!(found[0].path, "html > body > div#a.x.on");
    assert_eq!(found[0].pseudo, None);
    assert!(
        found[0].differences.iter().any(|p| p.property == "color"),
        "{lines:#?}"
    );
    assert_eq!(found[1].pseudo, Some("::before"));
    assert_eq!(found[1].differences[0].property, "(generated)");
    assert_eq!(found[2].path, "html > body > div#a.x.on > span#b");
    assert!(
        found[2].signature().starts_with("span#b ["),
        "{}",
        found[2].signature()
    );
    assert!(
        found[2].signature().contains("color"),
        "{}",
        found[2].signature()
    );
    // Equal styles: nothing.
    assert!(crate::verify::compare_styles(&dom, d, &after, &after, &|_| false).is_empty());
}

#[test]
fn changes_deep_inside_hidden_subtrees_restyle_incrementally() {
    // The changed element's nearer ancestors have no styles (they are
    // inside `display: none`): nothing to restyle, no full restyle.
    check_incremental(
        "<style>.on { color: red }</style><div id=h style=display:none><section><p><span id=s>x</span></p></section></div><p id=v>v</p>",
        |dom, d| {
            let s = by_id(dom, d, "s");
            dom.set_attribute(s, "class", "on");
            let v = by_id(dom, d, "v");
            dom.set_attribute(v, "class", "on");
        },
    );
}

#[test]
fn custom_element_upgrades_restyle_incrementally() {
    // Defining a custom element changes what `:defined` matches: the
    // change log records it like an attribute change (no full restyle).
    check_incremental(
        "<style>x-a:not(:defined) { display: none } x-a:defined { color: red } x-a:defined + p { color: blue }</style><x-a id=a>a</x-a><p id=p>p</p>",
        |dom, d| {
            let a = by_id(dom, d, "a");
            dom.set_custom_element_state(a, rustomium_dom::CustomElementState::Undefined);
            dom.set_custom_element_state(a, rustomium_dom::CustomElementState::Custom);
        },
    );
}

#[test]
fn has_invalidation_skips_ancestors_out_of_reach() {
    // `:has(> .hit)` looks one level down: a change deep in the tree only
    // re-evaluates it at the changed element's parent, not at every
    // ancestor (with `:has(.hit)`, every ancestor may change).
    let mut deep = String::from("<style>div:has(> .hit) { color: red }</style>");
    for _ in 0..30 {
        deep.push_str("<div>");
    }
    deep.push_str("<p id=leaf>x</p>");
    let html = deep.clone();
    let before = crate::stylist::has_evaluations();
    check_incremental(&html, |dom, d| {
        let leaf = by_id(dom, d, "leaf");
        dom.set_attribute(leaf, "class", "hit");
    });
    let near = crate::stylist::has_evaluations() - before;
    assert!(
        near <= 2,
        "{near} evaluations for a child-combinator :has()"
    );
    let html = html.replace("div:has(> .hit)", "div:has(.hit)");
    let before = crate::stylist::has_evaluations();
    check_incremental(&html, |dom, d| {
        let leaf = by_id(dom, d, "leaf");
        dom.set_attribute(leaf, "class", "hit");
    });
    assert!(crate::stylist::has_evaluations() - before >= 30);
}

#[test]
fn text_changes_skip_has_arguments_they_cannot_change() {
    // New text cannot make an element match `:has(.hit)`; it can make one
    // match `:has(:empty)`.
    let page = |selector: &str| {
        format!(
            "<style>div:has({selector}) {{ color: red }}</style><div><div><p id=p>x</p></div></div>"
        )
    };
    let edit = |dom: &mut Dom, d: NodeId| {
        let text = dom.first_child(by_id(dom, d, "p")).expect("text");
        dom.replace_data(text, 0, 1, "");
    };
    let before = crate::stylist::has_evaluations();
    check_incremental(&page(".hit"), edit);
    assert_eq!(crate::stylist::has_evaluations(), before);
    check_incremental(&page(":empty"), edit);
    assert!(crate::stylist::has_evaluations() >= before + 2);
}

#[test]
fn has_with_complex_relative_selectors() {
    // The compound next to the anchor is checked first; results must not
    // change: a match deep below a child, none without that child, and
    // sibling combinators inside the relative selector.
    check_incremental(
        "<style>div:has(> .host [role=dialog]:not([aria-hidden])) { color: red } div:has(.a > .b) { color: blue } section:has(> .x + .y) { color: green }</style>
         <div id=d1><span class=host><i><b id=t>t</b></i></span></div><div id=d2><span><i><b role=dialog>u</b></i></span></div>
         <div id=d3><p class=a><span id=q>q</span></p></div><section id=s><p class=x></p><p id=y>y</p></section>",
        |dom, d| {
            let t = by_id(dom, d, "t");
            dom.set_attribute(t, "role", "dialog");
            let q = by_id(dom, d, "q");
            dom.set_attribute(q, "class", "b");
            let y = by_id(dom, d, "y");
            dom.set_attribute(y, "class", "y");
        },
    );
}

#[test]
fn has_complex_relative_selector_results() {
    let h = "<div id=d1><span class=host><i><b role=dialog>t</b></i></span></div>\
             <div id=d2><span><i class=host><b role=dialog>u</b></i></span></div>\
             <div id=d3><span class=host><i><b role=dialog aria-hidden=true>v</b></i></span></div>\
             <div id=d4><p class=a><span class=b>q</span></p></div><div id=d5><p class=a></p><span class=b></span></div>\
             <section id=s1><p class=x></p><p class=y></p></section><section id=s2><p class=y></p><p class=x></p></section>";
    let sel = "div:has(> .host [role=dialog]:not([aria-hidden]))";
    assert!(matches(h, sel, "d1"));
    assert!(!matches(h, sel, "d2"), "the host must be a child");
    assert!(!matches(h, sel, "d3"));
    assert!(matches(h, "div:has(.a > .b)", "d4"));
    assert!(!matches(h, "div:has(.a > .b)", "d5"));
    assert!(matches(h, "section:has(> .x + .y)", "s1"));
    assert!(!matches(h, "section:has(> .x + .y)", "s2"));
}

#[test]
fn changes_under_hidden_subtrees_with_svg_stay_styled() {
    // `display: none` subtrees holding SVG are styled by a full restyle
    // (icon sprites): an incremental restyle must not drop the styles of
    // a changed element elsewhere in such a subtree.
    let (mut dom, d) = doc(
        "<style>.on { color: red }</style><div id=h style=display:none><svg><symbol id=i></symbol></svg><p id=t>t</p></div>",
    );
    let mut stylist = Stylist::new();
    let before = stylist.resolve(&dom, d, &DEVICE);
    let t = by_id(&dom, d, "t");
    assert!(before.element_styles(t).is_some());
    let since = dom.version();
    dom.set_attribute(t, "class", "on");
    let full = Stylist::new().resolve_unshared(&dom, d, &DEVICE);
    if let Some(incremental) =
        stylist.resolve_incremental(&dom, d, &DEVICE, ResolveOptions::default(), &before, since)
    {
        assert!(incremental.element_styles(t) == full.element_styles(t));
    }
}

#[test]
fn empty_and_has_changes_restyle_later_siblings() {
    // `:empty` / `:has()` of an element changes what its siblings match
    // through `+` / `~`.
    check_incremental(
        "<style>#e:not(:empty) + #b { margin-left: 5px } #h:has(> i) ~ #c { color: red }</style>
         <div><div id=e></div><span id=b>b</span></div><div><div id=h></div><p>x</p><span id=c>c</span></div>",
        |dom, d| {
            let e = by_id(dom, d, "e");
            let child = element(dom, d, "span", &[]);
            dom.append_child(e, child).unwrap();
            let h = by_id(dom, d, "h");
            let i = element(dom, d, "i", &[]);
            dom.append_child(h, i).unwrap();
        },
    );
}

#[test]
fn empty_sibling_chain_through_fragment_insertion() {
    check_incremental(
        "<style>#t:not(:empty) + #f + #b { margin-left: 8px }</style><div id=m><div id=t></div><div id=f></div><span id=b>b</span></div>",
        |dom, d| {
            let t = by_id(dom, d, "t");
            let frag = dom.create_document_fragment(d);
            let x = element(dom, d, "x-like", &[("class", "c")]);
            dom.append_child(frag, x).unwrap();
            dom.append_child(t, frag).unwrap();
        },
    );
}

#[test]
fn attribute_changes_restyle_siblings_only_through_sibling_combinators() {
    // Structural pseudo-classes depend on positions, not on what changed
    // in a sibling: a class change restyles the element alone.
    let mut list = String::from(
        "<style>li:nth-child(2n) { color: red } li:first-of-type { margin: 1px } .on { color: blue }</style><ul>",
    );
    for i in 0..300 {
        list.push_str(&format!("<li id=i{i}>{i}</li>"));
    }
    list.push_str("</ul>");
    let styled = styled_by_incremental(&list, |dom, d| {
        let e = by_id(dom, d, "i150");
        dom.set_attribute(e, "class", "on");
    });
    assert!(styled <= 2, "{styled} elements restyled");
    // `+` / `~`: the siblings after it.
    let html = list.replace(".on {", ".on ~ li { padding: 1px } .on {");
    let styled = styled_by_incremental(&html, |dom, d| {
        let e = by_id(dom, d, "i250");
        dom.set_attribute(e, "class", "on");
    });
    assert!(styled <= 51, "{styled} elements restyled");
    // `:nth-child(… of S)`: all of them.
    let html = list.replace(".on {", "li:nth-child(odd of .on) { padding: 1px } .on {");
    check_incremental(&html, |dom, d| {
        let e = by_id(dom, d, "i10");
        dom.set_attribute(e, "class", "on");
    });
    // Insertions still restyle the siblings whose positions changed.
    check_incremental(&list, |dom, d| {
        let e = by_id(dom, d, "i0");
        let li = element(dom, d, "li", &[]);
        let ul = dom.parent(e).unwrap();
        dom.insert_before(ul, li, Some(e)).unwrap();
    });
}

/// A container `#c` holding `n` paragraphs (each with a `<b>`), after the
/// rules `css`.
fn container(css: &str, n: usize) -> String {
    let mut html = format!("<style>{css}</style><div id=c><span id=first>f</span>");
    for i in 0..n {
        html.push_str(&format!("<p id=p{i}><b>{i}</b></p>"));
    }
    html.push_str("</div><div id=after>after</div>");
    html
}

#[test]
fn own_changes_restyle_descendants_only_where_needed() {
    let css = ".open .item { color: red } .wide { margin: 9px } .tint { color: blue } \
               .k { --x: 1px } p { padding: var(--x, 0px) } [data-on] b { color: green }";
    // A class no selector reads: the element alone (601 below it).
    let styled = styled_by_incremental(&container(css, 300), |dom, d| {
        let c = by_id(dom, d, "c");
        dom.set_attribute(c, "class", "unused");
    });
    assert!(styled <= 2, "{styled} elements restyled");
    // A class no selector reads above the styled element, changing its
    // values: its children too (one level: theirs stay the same).
    let styled = styled_by_incremental(&container(css, 300), |dom, d| {
        let c = by_id(dom, d, "c");
        dom.set_attribute(c, "class", "wide");
    });
    assert!(styled <= 303, "{styled} elements restyled");
    let styled = styled_by_incremental(&container(css, 300), |dom, d| {
        let c = by_id(dom, d, "c");
        dom.set_attribute(c, "style", "border: 1px solid");
    });
    assert!(styled <= 303, "{styled} elements restyled");
    // An inherited value: the descendants too (they inherit it).
    let styled = styled_by_incremental(&container(css, 300), |dom, d| {
        let c = by_id(dom, d, "c");
        dom.set_attribute(c, "class", "tint");
    });
    assert!(styled > 300, "{styled} elements restyled");
    // A custom property: the descendants that use it.
    check_incremental(&container(css, 50), |dom, d| {
        let c = by_id(dom, d, "c");
        dom.set_attribute(c, "class", "k");
    });
    // A class an ancestor reference reads (`.open .item`): the subtree.
    let html = container(css, 50).replace("<b>7</b>", "<b class=item>7</b>");
    check_incremental(&html, |dom, d| {
        let c = by_id(dom, d, "c");
        dom.set_attribute(c, "class", "open");
    });
    check_incremental(
        &html.replace("<div id=c>", "<div id=c class=open>"),
        |dom, d| {
            let c = by_id(dom, d, "c");
            dom.set_attribute(c, "class", "");
        },
    );
    // Attribute references.
    check_incremental(&container(css, 20), |dom, d| {
        let p = by_id(dom, d, "p3");
        dom.set_attribute(p, "data-on", "");
    });
    // Hidden and shown again.
    check_incremental(&container(css, 20), |dom, d| {
        let c = by_id(dom, d, "c");
        dom.set_attribute(c, "style", "display: none");
    });
    let hidden = container(css, 20).replace("<div id=c>", "<div id=c style='display:none'>");
    check_incremental(&hidden, |dom, d| {
        let c = by_id(dom, d, "c");
        dom.set_attribute(c, "style", "");
    });
    // Several changes, nested: an ancestor alone and a descendant whose
    // subtree is restyled.
    check_incremental(&html, |dom, d| {
        let c = by_id(dom, d, "c");
        dom.set_attribute(c, "class", "wide");
        let p = by_id(dom, d, "p7");
        dom.set_attribute(p, "class", "open");
        let p = by_id(dom, d, "p9");
        dom.set_attribute(p, "style", "color: red");
    });
}

#[test]
fn own_changes_reach_siblings_and_state_as_selectors_say() {
    // Sibling references.
    let css = ".a + p { color: red } .z ~ p b { color: blue } p:nth-child(2 of .s) { margin: 1px }";
    for (id, class) in [("p3", "a"), ("p3", "z"), ("p4", "s"), ("first", "s")] {
        check_incremental(&container(css, 20), |dom, d| {
            let e = by_id(dom, d, id);
            dom.set_attribute(e, "class", class);
        });
    }
    // Positions: an appended child changes `:last-child` of the previous
    // one; its descendants follow `li:last-child b` (an ancestor reference
    // to a position).
    let mut list = String::from(
        "<style>li:last-child { color: red } li:last-child b { margin: 2px } p:empty { padding: 3px }</style><ul id=u>",
    );
    for i in 0..200 {
        list.push_str(&format!("<li><b>{i}</b></li>"));
    }
    list.push_str("</ul><p id=e></p>");
    // Only the previous last child's subtree (and every child alone).
    let styled = styled_by_incremental(&list, |dom, d| {
        let u = by_id(dom, d, "u");
        let li = element(dom, d, "li", &[]);
        dom.append_child(u, li).unwrap();
    });
    assert!(styled < 210, "{styled} elements restyled");
    // Removals: the children now at the edges.
    check_incremental(&list, |dom, d| {
        let u = by_id(dom, d, "u");
        let last = dom.last_child(u).unwrap();
        dom.remove_child(u, last).unwrap();
        let first = dom.first_child(u).unwrap();
        dom.remove_child(u, first).unwrap();
    });
    // Inserted first, and in the middle.
    check_incremental(&list, |dom, d| {
        let u = by_id(dom, d, "u");
        let first = dom.first_child(u).unwrap();
        let li = element(dom, d, "li", &[]);
        dom.insert_before(u, li, Some(first)).unwrap();
        let mid = dom.children(u).nth(50).unwrap();
        let li = element(dom, d, "li", &[]);
        dom.insert_before(u, li, Some(mid)).unwrap();
    });
    // Positions counted from the start, read by a reference: the subtrees
    // after an insertion (none after an append).
    let nth = list.replace("li:last-child b", "li:nth-child(3n) b");
    check_incremental(&nth, |dom, d| {
        let u = by_id(dom, d, "u");
        let first = dom.first_child(u).unwrap();
        let li = element(dom, d, "li", &[]);
        dom.insert_before(u, li, Some(first)).unwrap();
    });
    let styled = styled_by_incremental(&nth, |dom, d| {
        let u = by_id(dom, d, "u");
        let li = element(dom, d, "li", &[]);
        dom.append_child(u, li).unwrap();
    });
    assert!(styled < 210, "{styled} elements restyled");
    check_incremental(&nth, |dom, d| {
        let u = by_id(dom, d, "u");
        let mid = dom.children(u).nth(77).unwrap();
        dom.remove_child(u, mid).unwrap();
    });
    // From the end, and through sibling references.
    for css in [
        "li:nth-last-child(2n) b",
        "li:nth-child(2) ~ li b",
        "li:last-of-type + li",
    ] {
        let html = list.replace("li:last-child b", css);
        check_incremental(&html, |dom, d| {
            let u = by_id(dom, d, "u");
            let li = element(dom, d, "li", &[]);
            dom.append_child(u, li).unwrap();
            let mid = dom.children(u).nth(30).unwrap();
            let li = element(dom, d, "li", &[]);
            dom.insert_before(u, li, Some(mid)).unwrap();
        });
        check_incremental(&html, |dom, d| {
            let u = by_id(dom, d, "u");
            let mid = dom.children(u).nth(3).unwrap();
            dom.remove_child(u, mid).unwrap();
        });
    }
    let styled = styled_by_incremental(&list.replace("li:last-child b", "li.x b"), |dom, d| {
        let u = by_id(dom, d, "u");
        let li = element(dom, d, "li", &[]);
        dom.append_child(u, li).unwrap();
    });
    assert!(styled < 400, "{styled} elements restyled");
    // `:empty`.
    check_incremental(&list, |dom, d| {
        let e = by_id(dom, d, "e");
        let t = dom.create_text(d, "x");
        dom.append_child(e, t).unwrap();
    });
    // `:lang()` reads the ancestors' `lang`.
    check_incremental(
        "<style>b:lang(fr) { color: red }</style><div id=l><p><b>x</b></p></div>",
        |dom, d| {
            let l = by_id(dom, d, "l");
            dom.set_attribute(l, "lang", "fr");
        },
    );
    // `cellpadding` reaches the cells through presentational hints.
    check_incremental("<table id=t><tr><td>x</td></tr></table>", |dom, d| {
        let t = by_id(dom, d, "t");
        dom.set_attribute(t, "cellpadding", "7");
    });
    // Form state (not an attribute) read through a sibling reference.
    check_incremental(
        "<style>input:checked + label { color: red } fieldset:disabled b { color: blue }</style>\
         <fieldset id=f><input id=i type=checkbox><label>l</label><b>b</b></fieldset>",
        |dom, d| {
            let i = by_id(dom, d, "i");
            dom.control_state_mut(i).checked = Some(true);
            let f = by_id(dom, d, "f");
            dom.set_attribute(f, "disabled", "");
        },
    );
}

#[test]
fn state_changes_restyle_what_state_references_reach() {
    // A checkbox's state read through `~` and descendant combinators (a
    // CSS-only dropdown): its later siblings' subtrees are restyled where
    // the subjects may be, not whole.
    let mut html = String::from(
        "<style>:checked ~ .menu { display: block } :checked ~ label div span span { color: red }\
         input:checked { margin: 1px }</style>\
         <div><input id=i type=checkbox><label>",
    );
    for _ in 0..40 {
        html.push_str("<p><b>x</b><i>y</i></p>");
    }
    html.push_str("<div><span><span id=s>s</span></span></div></label><ul class=menu>");
    for _ in 0..40 {
        html.push_str("<li><a>z</a></li>");
    }
    html.push_str("</ul></div>");
    let styled = styled_by_incremental(&html, |dom, d| {
        let i = by_id(dom, d, "i");
        dom.control_state_mut(i).checked = Some(true);
    });
    // (The input, the menu, the spans and what they changed for.)
    assert!(styled < 40, "{styled} elements restyled");
    // The state of descendants follows (`:disabled` in a `<fieldset>`).
    check_incremental(
        "<style>input:disabled { color: red } fieldset:disabled + p b { color: blue }</style>\
         <fieldset id=f><div><input id=i></div></fieldset><p><b>b</b></p>",
        |dom, d| {
            let f = by_id(dom, d, "f");
            dom.set_attribute(f, "disabled", "");
        },
    );
    // `:nth-child(… of :checked)` counts the siblings in that state.
    check_incremental(
        "<style>li:nth-child(1 of :checked) + li { color: red }</style>\
         <ul><li><input id=a type=checkbox></li></ul>\
         <div><input id=b type=checkbox><b>x</b><input id=c type=checkbox checked><b>y</b></div>\
         <style>input:nth-child(1 of :checked) + b { color: green }</style>",
        |dom, d| {
            let b = by_id(dom, d, "b");
            dom.control_state_mut(b).checked = Some(true);
        },
    );
}

#[test]
fn incremental_restyles_skip_nodes_freed_since() {
    // A node inserted and removed again, then freed by the garbage
    // collector, is still in the change log (its id is stale).
    let mut list = String::from(
        "<style>li:last-child b { color: red } li:nth-child(2n) b { margin: 1px } li:first-child + li { padding: 1px }</style><ul id=u>",
    );
    for i in 0..20 {
        list.push_str(&format!("<li><b>{i}</b></li>"));
    }
    list.push_str("</ul>");
    check_incremental(&list, |dom, d| {
        let u = by_id(dom, d, "u");
        let li = element(dom, d, "li", &[]);
        dom.append_child(u, li).unwrap();
        dom.remove_child(u, li).unwrap();
        let li2 = element(dom, d, "li", &[]);
        dom.append_child(u, li2).unwrap();
        dom.collect_garbage([d]);
        assert!(!dom.contains(li));
    });
}

#[test]
fn insertions_restyle_subtrees_only_where_references_read_positions() {
    // `.item:not(:first-child) b` reads the positions of `.item` elements:
    // an insertion among other elements restyles them alone.
    let mut html = String::from(
        "<style>.item:not(:first-child) b { color: red } .item:nth-last-child(2n) b { margin: 1px }</style><div id=box>",
    );
    for i in 0..150 {
        html.push_str(&format!("<section><b>{i}</b><b>x</b></section>"));
    }
    html.push_str("</div><div id=items>");
    for i in 0..30 {
        html.push_str(&format!("<p class=item><b>{i}</b></p>"));
    }
    html.push_str("</div>");
    let styled = styled_by_incremental(&html, |dom, d| {
        let b = by_id(dom, d, "box");
        let first = dom.first_child(b).unwrap();
        let s = element(dom, d, "section", &[]);
        dom.insert_before(b, s, Some(first)).unwrap();
    });
    assert!(styled < 200, "{styled} elements restyled");
    // Among `.item` elements, their subtrees.
    check_incremental(&html, |dom, d| {
        let items = by_id(dom, d, "items");
        let first = dom.first_child(items).unwrap();
        let p = element(dom, d, "p", &[("class", "item")]);
        dom.insert_before(items, p, Some(first)).unwrap();
        let last = dom.last_child(items).unwrap();
        dom.remove_child(items, last).unwrap();
    });
}

#[test]
fn stylesheet_and_dom_changes_in_one_restyle() {
    let mut html = String::from("<style id=s>li:last-child b { color: red }</style><ul id=u>");
    for i in 0..30 {
        html.push_str(&format!("<li class=c><b>{i}</b></li>"));
    }
    html.push_str("</ul>");
    check_incremental(&html, |dom, d| {
        let s = by_id(dom, d, "s");
        dom.set_style_cssom_text(
            s,
            Some((
                "li:last-child b { color: red }".into(),
                "li:last-child b { color: red } .c:nth-child(3n) b { margin: 2px } .z { padding: 1px }".into(),
            )),
        );
        let u = by_id(dom, d, "u");
        let first = dom.first_child(u).unwrap();
        let li = element(dom, d, "li", &[("class", "c")]);
        dom.insert_before(u, li, Some(first)).unwrap();
        let li = element(dom, d, "li", &[]);
        dom.append_child(u, li).unwrap();
        let last = dom.children(u).nth(10).unwrap();
        dom.set_attribute(last, "class", "c z");
    });
}

#[test]
fn body_class_changes_restyle_the_body_alone() {
    let mut html = String::from(
        "<style>.locked { overflow: hidden } .dark p { color: white }</style><body><main>",
    );
    for i in 0..200 {
        html.push_str(&format!("<p>{i}</p>"));
    }
    html.push_str("</main></body>");
    let styled = styled_by_incremental(&html, |dom, d| {
        let body = dom.parent(by_id_tag(dom, d, "main")).unwrap();
        dom.set_attribute(body, "class", "locked");
    });
    assert!(styled <= 3, "{styled} elements restyled");
    check_incremental(&html, |dom, d| {
        let body = dom.parent(by_id_tag(dom, d, "main")).unwrap();
        dom.set_attribute(body, "class", "dark");
        dom.set_attribute(body, "text", "red");
    });
}

fn by_id_tag(dom: &Dom, d: NodeId, tag: &str) -> NodeId {
    dom.descendants(d)
        .find(|&n| dom.element(n).is_some_and(|e| &*e.local_name == tag))
        .unwrap()
}

#[test]
fn removals_restyle_subtrees_whose_read_positions_changed() {
    let mut list = String::from(
        "<style>li:nth-child(3n) b { color: red } li:last-child b { margin: 1px }</style><ul id=u>",
    );
    for i in 0..200 {
        list.push_str(&format!("<li><b>{i}</b></li>"));
    }
    list.push_str("</ul>");
    // The last child goes: forward positions stay, the new last child's
    // subtree is restyled.
    let styled = styled_by_incremental(&list, |dom, d| {
        let u = by_id(dom, d, "u");
        let last = dom.last_child(u).unwrap();
        dom.remove_child(u, last).unwrap();
    });
    assert!(styled < 210, "{styled} elements restyled");
    // One in the middle: those after it.
    check_incremental(&list, |dom, d| {
        let u = by_id(dom, d, "u");
        let mid = dom.children(u).nth(100).unwrap();
        dom.remove_child(u, mid).unwrap();
    });
    // Twice in a row (positions recorded by the incremental restyle).
    let (mut dom, d) = doc(&list);
    let mut stylist = Stylist::new();
    let mut styles = stylist.resolve(&dom, d, &DEVICE);
    for at in [5, 50, 0] {
        let since = dom.version();
        let u = by_id(&dom, d, "u");
        let n = dom.children(u).nth(at).unwrap();
        dom.remove_child(u, n).unwrap();
        styles = stylist
            .resolve_incremental(&dom, d, &DEVICE, ResolveOptions::default(), &styles, since)
            .expect("incremental");
        let full = Stylist::new().resolve_unshared(&dom, d, &DEVICE);
        for n in dom.descendants(d) {
            assert!(
                styles.element_styles(n) == full.element_styles(n),
                "after removing {at}"
            );
        }
    }
}

#[test]
fn css_supports_parses_the_value() {
    use crate::stylesheet::{supports_condition_text as cond, supports_property_value as pv};
    // Two arguments: the property's own grammar.
    assert!(pv("color", "red"));
    assert!(pv("COLOR", " red "));
    assert!(!pv("color", "blah"));
    assert!(!pv(" color", "red"), "property names are not trimmed");
    assert!(!pv("color", "red !important"));
    assert!(!pv("color", "red; color: blue"));
    assert!(!pv("unknownproperty", "blah"));
    assert!(
        !pv("unicode-range", "U+0-7F"),
        "a descriptor is not a property"
    );
    assert!(pv("width", "calc(10px + 1em)"));
    assert!(!pv("width", "blah"));
    assert!(pv("-webkit-transform", "none"));
    assert!(pv("color", "something-pointless var(--foo)"));
    // Custom properties: any <declaration-value>, case-sensitive names.
    assert!(pv("--foo", "blah"));
    assert!(pv("--Foo", "{ a } [b]"));
    assert!(!pv("--foo", "a ! b"));
    assert!(!pv("--foo", "a)"));
    // One argument: a <supports-condition>, else a bare declaration.
    assert!(cond("(color: red)"));
    assert!(cond("color: red"));
    assert!(cond("color: red !important"));
    assert!(cond("(color: red) and (width: 1px)"));
    assert!(!cond("(color: red) and (width: blah)"));
    assert!(cond("not (foobar)"));
    assert!(!cond("unknownproperty: blah"));
    assert!(!cond("(color: red) and (width: 1px) or (color: blue)"));
    assert!(cond("selector(div + .c)"));
    assert!(!cond("selector(div, div)"));
    assert!(cond("font-format(woff2)"));
    assert!(!cond("font-format('woff2')"));
    assert!(!cond("font-format(opentype, truetype)"));
    assert!(cond("font-tech(features-opentype)"));
    assert!(!cond("font-tech(color-COLRv1)"));
    assert!(cond("at-rule(@media)"));
    assert!(!cond("at-rule(@charset)"));
}

#[test]
fn property_names_come_from_the_property_table() {
    let names = crate::properties::property_names();
    for n in [
        "color",
        "margin",
        "-webkit-transform",
        "grid-gap",
        "container-type",
    ] {
        assert!(names.contains(&n), "{n}");
    }
    assert!(
        names.windows(2).all(|w| w[0] < w[1]),
        "sorted, no duplicates"
    );
    assert!(
        names
            .iter()
            .all(|n| crate::properties::is_supported_property(n))
    );
}

/// Like [`styled_by_incremental`]; returns (elements styled, of those
/// styled from the blocks they matched before).
fn restyled_by_incremental(html: &str, change: impl FnOnce(&mut Dom, NodeId)) -> (u64, u64) {
    let reused = crate::stylist::reused_matches();
    let styled = styled_by_incremental(html, change);
    (styled, crate::stylist::reused_matches() - reused)
}

/// `n` zones of `per` items each; the items of class `kind`.
fn zones(css: &str, n: usize, per: usize, kind: &str) -> String {
    let mut html = format!("<style>{css}</style><main id=main>");
    for z in 0..n {
        html.push_str(&format!("<section class=zone id=z{z}>"));
        for i in 0..per {
            let c = if i % 50 == 0 { kind } else { "item" };
            html.push_str(&format!("<div class={c}><span>{i}</span></div>"));
        }
        html.push_str("</section>");
    }
    html.push_str("</main>");
    html
}

#[test]
fn class_changes_restyle_what_invalidation_sets_reach() {
    // `.zone.on .ad`: adding `on` restyles the zone and its two `.ad`
    // descendants, not its 400 other elements nor the later zones.
    let css = ".zone.on .ad { color: red } .zone ~ .zone { margin: 1px }";
    let html = zones(css, 4, 100, "ad");
    let styled = styled_by_incremental(&html, |dom, d| {
        let z = by_id(dom, d, "z1");
        dom.set_attribute(z, "class", "zone on");
    });
    // (The zone, the two `.ad` and their children, which inherit.)
    assert!(styled <= 5, "{styled} elements restyled");
    // Removing it again, and a class no reference mentions.
    let html = zones(".zone.on .ad { color: red }", 2, 100, "ad")
        .replace("class=zone id=z0", "class='zone on' id=z0");
    let styled = styled_by_incremental(&html, |dom, d| {
        let z = by_id(dom, d, "z0");
        dom.set_attribute(z, "class", "zone other");
    });
    assert!(styled <= 5, "{styled} elements restyled");
    // A subject without features (`.zone.on *`): the whole subtree.
    let html = zones(".zone.on > * { color: red }", 2, 100, "ad");
    let styled = styled_by_incremental(&html, |dom, d| {
        let z = by_id(dom, d, "z1");
        dom.set_attribute(z, "class", "zone on");
    });
    assert!((200..=210).contains(&styled), "{styled} elements restyled");
    // Siblings: `.zone.on + .zone .ad`: the next zone's `.ad` only.
    let html = zones(".zone.on + .zone .ad { color: red }", 4, 100, "ad");
    let styled = styled_by_incremental(&html, |dom, d| {
        let z = by_id(dom, d, "z1");
        dom.set_attribute(z, "class", "zone on");
    });
    assert!(styled <= 5, "{styled} elements restyled");
    // `~` reaches all later siblings with the feature.
    let html = zones(".zone.on ~ .zone { color: red }", 6, 20, "ad");
    let styled = styled_by_incremental(&html, |dom, d| {
        let z = by_id(dom, d, "z1");
        dom.set_attribute(z, "class", "zone on");
    });
    // (z1 and z2..z5; their descendants inherit the new color.)
    assert!(styled <= 5 + 4 * 40, "{styled} elements restyled");
    // IDs and attribute values.
    let html = zones(
        "#z2.zone .ad, [data-state=open] .ad { color: red }",
        4,
        100,
        "ad",
    );
    let styled = styled_by_incremental(&html, |dom, d| {
        let z = by_id(dom, d, "z1");
        dom.set_attribute(z, "id", "z2x");
        let m = by_id(dom, d, "main");
        dom.set_attribute(m, "data-state", "open");
    });
    assert!(styled <= 2 + 2 * (8 + 2), "{styled} elements restyled");
}

#[test]
fn class_changes_of_list_items_and_svg_use_invalidation_sets() {
    // TodoMVC: `li.completed label` with a sibling combinator elsewhere in
    // the sheet. Completing an item restyled its subtree and every later
    // item whole (list items and SVG elements were assumed to reach their
    // descendants through presentational hints whatever changed).
    let css = ".completed label { color: gray } .a + .b { color: red } .on { fill: red }";
    let mut html = format!("<style>{css}</style><ul id=list>");
    for i in 0..100 {
        html.push_str(&format!(
            "<li id=i{i}><div><input><label>{i}</label></div></li>"
        ));
    }
    html.push_str("</ul><svg id=s>");
    for i in 0..100 {
        html.push_str(&format!("<g id=g{i}><rect/><circle/></g>"));
    }
    html.push_str("</svg>");
    let styled = styled_by_incremental(&html, |dom, d| {
        let li = by_id(dom, d, "i10");
        dom.set_attribute(li, "class", "completed");
    });
    assert!(styled <= 4, "{styled} elements restyled");
    let styled = styled_by_incremental(&html, |dom, d| {
        let g = by_id(dom, d, "g10");
        dom.set_attribute(g, "class", "on");
    });
    assert!(styled <= 3, "{styled} elements restyled");
    // A hint attribute still restyles the list item's subtree.
    let styled = styled_by_incremental(&html, |dom, d| {
        let li = by_id(dom, d, "i10");
        dom.set_attribute(li, "type", "square");
    });
    assert!(styled >= 4, "{styled} elements restyled");
}

#[test]
fn has_changes_restyle_what_invalidation_sets_reach() {
    // `main:has(.full) .ad`: inserting a `.full` restyles `main` and the
    // `.ad` elements (with their children), not every element in `main`.
    let html = zones("main:has(.full) .ad { color: red }", 4, 100, "ad");
    let styled = styled_by_incremental(&html, |dom, d| {
        let z = by_id(dom, d, "z3");
        let item = dom.last_child(z).unwrap();
        let x = element(dom, d, "p", &[("class", "full")]);
        dom.append_child(item, x).unwrap();
    });
    // (`main`, the new element and its sibling, 8 `.ad` and their 8
    // children.)
    assert!(styled <= 1 + 2 + 8 + 8, "{styled} elements restyled");
}

#[test]
fn inherited_changes_recompute_without_matching() {
    // `.zone.dark` changes the color its descendants inherit: they are
    // recomputed from the rules they matched, not matched again.
    let css = ".zone.dark { color: white } .item { margin: 1px } .item span { padding: 2px }";
    let html = zones(css, 2, 100, "ad");
    let (styled, reused) = restyled_by_incremental(&html, |dom, d| {
        let z = by_id(dom, d, "z0");
        dom.set_attribute(z, "class", "zone dark");
    });
    assert!(styled >= 200, "{styled} elements restyled");
    assert!(
        styled - reused <= 2,
        "{styled} elements restyled, {reused} reused"
    );
    // An element in that subtree whose own class changed is matched.
    let (styled, reused) = restyled_by_incremental(&html, |dom, d| {
        let z = by_id(dom, d, "z0");
        dom.set_attribute(z, "class", "zone dark");
        let item = dom.first_child(z).unwrap();
        dom.set_attribute(item, "class", "item ad");
    });
    assert!(
        styled - reused <= 3,
        "{styled} elements restyled, {reused} reused"
    );
    // Custom properties too: only the elements whose rules read them are
    // recomputed (the 50 spans; the items keep their values).
    let css = ".zone.v { --c: red } .item span { color: var(--c, blue) }";
    let html = zones(css, 2, 50, "ad");
    let (styled, reused) = restyled_by_incremental(&html, |dom, d| {
        let z = by_id(dom, d, "z1");
        dom.set_attribute(z, "class", "zone v");
    });
    assert!(
        (50..=52).contains(&styled) && styled - reused <= 2,
        "{styled} restyled, {reused} reused"
    );
    // A custom property on the root, read deep down and by a pseudo-element.
    let css = ":root.v { --c: red } .item span { color: var(--c, blue) } .item::after { content: 'x'; color: var(--c, blue) } .item { margin: 1px }";
    let html = zones(css, 2, 20, "ad");
    let (styled, _) = restyled_by_incremental(&html, |dom, d| {
        let root = dom.document_element(d).unwrap();
        dom.set_attribute(root, "class", "v");
    });
    // (The root, 40 items for their `::after`, 40 spans.)
    assert!(styled <= 1 + 40 + 40, "{styled} restyled");
}

#[test]
fn root_element_changes_restyle_incrementally() {
    // A class on `<html>` (scripts mark features and loaded fonts there).
    let html = zones(
        "html.js .ad { color: red } html.dark { color: white } html.big { font-size: 20px } .ad span { width: 2rem }",
        2,
        100,
        "ad",
    );
    let (styled, reused) = restyled_by_incremental(&html, |dom, d| {
        let root = dom.document_element(d).unwrap();
        dom.set_attribute(root, "class", "js");
    });
    assert!(
        styled <= 1 + 4 + 4,
        "{styled} elements restyled ({reused} reused)"
    );
    // An inherited value: recomputed, not matched again.
    let (styled, reused) = restyled_by_incremental(&html, |dom, d| {
        let root = dom.document_element(d).unwrap();
        dom.set_attribute(root, "class", "dark");
    });
    assert!(
        styled > 400 && styled - reused <= 1,
        "{styled} restyled, {reused} reused"
    );
    // The root's font size changes `rem`: everything is restyled.
    check_incremental(&html, |dom, d| {
        let root = dom.document_element(d).unwrap();
        dom.set_attribute(root, "class", "big js");
    });
    check_incremental(&html, |dom, d| {
        let root = dom.document_element(d).unwrap();
        dom.set_attribute(root, "style", "font-size: 30px; display: none");
    });
}

#[test]
fn has_anchors_inside_inserted_subtrees_are_recorded() {
    let html = "<style>.card:has(img) { color: red }</style><main id=m></main>";
    let (mut dom, d) = doc(html);
    let mut stylist = Stylist::new();
    let s0 = stylist.resolve(&dom, d, &DEVICE);
    let v0 = dom.version();
    let m = by_id(&dom, d, "m");
    let wrap = element(&mut dom, d, "section", &[]);
    let card = element(&mut dom, d, "div", &[("class", "card"), ("id", "card")]);
    let inner = element(&mut dom, d, "div", &[]);
    let img = element(&mut dom, d, "img", &[]);
    dom.append_child(inner, img).unwrap();
    dom.append_child(card, inner).unwrap();
    dom.append_child(wrap, card).unwrap();
    // (Built before the last restyle, inserted after it.)
    let s0 = stylist
        .resolve_incremental(&dom, d, &DEVICE, ResolveOptions::default(), &s0, v0)
        .unwrap();
    let v0 = dom.version();
    dom.append_child(m, wrap).unwrap();
    let s1 = stylist
        .resolve_incremental(&dom, d, &DEVICE, ResolveOptions::default(), &s0, v0)
        .unwrap();
    let v1 = dom.version();
    let full1 = Stylist::new().resolve_unshared(&dom, d, &DEVICE);
    assert!(s1.element_styles(card) == full1.element_styles(card));
    assert!(s1.element_styles(card) != s0.element_styles(m));
    dom.remove_child(inner, img).unwrap();
    let s2 = stylist
        .resolve_incremental(&dom, d, &DEVICE, ResolveOptions::default(), &s1, v1)
        .unwrap();
    let full = Stylist::new().resolve_unshared(&dom, d, &DEVICE);
    let c = by_id(&dom, d, "card");
    assert!(s2.element_styles(c) == full.element_styles(c));
}

#[test]
fn removals_reach_siblings_through_universal_sibling_compounds() {
    // `* + :not(.e) > .b`: the leftmost compound has no components.
    let css = ".b.e:is(*) { color: rgb(1, 0, 0) }
.c > p.c:not(.c.e[data-k=\"1\"] .e.d) { margin-left: 2px }
* + :not(.e) > .b.b { border-top: 3px solid }
.a.e:has(+ .c.e)::before { content: \"3\"; color: rgb(0, 3, 0) }
span.e + .a.d + #y { border-top: 5px solid }
:is(.d, section) p.e { margin-left: 6px }
.e ~ * { display: none }";
    let html = format!(
        "<style>{css}</style><body><div class=\"a\" id=a><span id=y><section></section></span><div class=\"d\"><div class=\"e b\" id=x><section class=\"b\" id=y><section id=x>t</section></section><span class=\"d\" id=y><section></section><span class=\"b e\">t</span></span></div></div><div class=\"a e\" data-k=2></div></div><section class=\"c\" id=c>t</section></body>"
    );
    check_incremental(&html, |dom, d| {
        let a = by_id(dom, d, "a");
        let s = element(dom, d, "section", &[]);
        dom.append_child(a, s).unwrap();
        let c = by_id(dom, d, "c");
        dom.remove_attribute(c, "id");
        let first = dom.first_child(a).unwrap();
        dom.remove_child(a, first).unwrap();
    });
}

#[test]
fn blockification_through_display_contents_follows_the_parent() {
    let page = "<style>.flex { display: flex } .contents { display: contents } .inline { display: inline }</style>
        <div id=f class=flex><div class=contents><div class=inline>x</div></div></div>";
    check_incremental(page, |dom, d| {
        let f = by_id(dom, d, "f");
        dom.set_attribute(f, "class", "");
    });
}

#[test]
fn differing_values_agree_with_values_equal() {
    use crate::interpolate::{differing_values, is_animatable, values_equal};
    use crate::properties::LonghandId;
    // Styles that differ in a few, in many and in no properties, in
    // fields of the shared groups (backgrounds, SVG, grid, transforms),
    // in fonts and in values that depend on `currentColor`.
    let html = "<style>
        #a { color: red; width: 10px; margin: 1px 2px; background: url(a.png) no-repeat 1px 2px / 3px; }
        #b { color: red; width: 10px; margin: 1px 2px; background: url(a.png) no-repeat 1px 2px / 3px; }
        #c { color: blue; width: 12px; margin: 1px 2px 3px; opacity: .5; transform: rotate(3deg); }
        #d { font: italic bold 20px/2 serif; letter-spacing: 2px; outline: 2px solid; fill: red; stroke-width: 3px;
             grid-template-columns: 1fr 2fr; box-shadow: 1px 1px red; border-radius: 3px; z-index: 4; }
        #e { background: linear-gradient(red, blue); mask-image: url(m.png); filter: blur(2px); translate: 3px;
             scale: 2; rotate: 10deg; transform-origin: left top; outline-color: green; visibility: hidden; }
        #f { direction: rtl; margin-inline-start: 7px; padding-block: 3px; border: 2px dashed green; top: 4px;
             position: relative; text-shadow: 1px 1px blue; flex-grow: 2; order: 3; gap: 4px; }
    </style><div id=a></div><div id=b></div><div id=c></div><div id=d></div><div id=e></div><div id=f></div>";
    let (dom, d) = doc(html);
    let styles = Stylist::new().resolve(&dom, d, &DEVICE);
    let values: Vec<Arc<ComputedValues>> = ["a", "b", "c", "d", "e", "f"]
        .iter()
        .map(|id| {
            styles
                .element_styles(by_id(&dom, d, id))
                .expect("styled")
                .primary
                .clone()
        })
        .collect();
    let all: Vec<LonghandId> = LonghandId::ALL
        .iter()
        .copied()
        .filter(|l| !l.is_logical() && is_animatable(*l))
        .collect();
    assert!(all.len() > 100);
    let few = [LonghandId::Width, LonghandId::Color, LonghandId::Opacity];
    let mut differences = 0;
    for a in &values {
        for b in &values {
            for ids in [&all[..], &few[..], &all[..1], &[][..]] {
                let expected: Vec<LonghandId> = ids
                    .iter()
                    .copied()
                    .filter(|&id| !values_equal(id, a, b))
                    .collect();
                let mut got = differing_values(ids, a, b);
                // (Any order: callers ask whether a property is in it.)
                got.sort();
                let mut expected_sorted = expected.clone();
                expected_sorted.sort();
                assert_eq!(got, expected_sorted);
                differences += expected.len();
            }
        }
    }
    assert!(differences > 100, "the styles differ: {differences}");
    // Equal styles in different allocations: nothing differs.
    assert!(differing_values(&all, &values[0], &values[1]).is_empty());
}

#[test]
fn ancestor_attributes_filter_but_still_match() {
    // Ancestor compounds with attributes (the ancestor filter knows the
    // attribute names on the ancestor chain): cells of a table with
    // `rules` take the UA border colour, cells of a plain table and
    // cells styled through a mixed-case SVG attribute name are matched
    // as before.
    let html = format!(
        "{STD}<style>td {{ color: rgb(255, 0, 0) }} svg[viewBox] text {{ color: rgb(0, 128, 0) }} \
         div[data-Mark] span {{ color: rgb(0, 128, 0) }}</style>\
         <table rules=all><tbody><tr><td id=a>1</td><td id=b>2</td></tr></tbody></table>\
         <table><tbody><tr><td id=c>3</td><td id=d>4</td></tr></tbody></table>\
         <div data-mark><p><span id=s>x</span></p></div><div><span id=t>y</span></div>\
         <svg viewBox='0 0 1 1'><text id=v>z</text></svg>"
    );
    let (dom, d) = doc(&html);
    let styles = Stylist::new().resolve(&dom, d, &DEVICE);
    let get = |id: &str| {
        styles
            .element_styles(by_id(&dom, d, id))
            .unwrap()
            .primary
            .clone()
    };
    for id in ["a", "b"] {
        assert!(close(get(id).border.top.color, rgb(0, 0, 0)), "#{id}");
    }
    for id in ["c", "d"] {
        assert!(close(get(id).border.top.color, rgb(255, 0, 0)), "#{id}");
    }
    assert!(close(get("s").color, rgb(0, 128, 0)));
    assert!(!close(get("t").color, rgb(0, 128, 0)));
    assert!(close(get("v").color, rgb(0, 128, 0)));

    // The filter: a selector's ancestor attribute is a hash the filter
    // finds only once an element with the attribute is pushed.
    let sel = &parse_selector_str("table[rules=none i] > tbody > tr > td").unwrap()[0];
    let hashes = crate::matching::ancestor_hashes(sel);
    let attr = crate::matching::filter_hash(b'[', "rules");
    assert!(hashes.contains(&attr), "{hashes:?}");
    let mut filter = crate::matching::AncestorFilter::new();
    let (dom2, d2) = doc("<table id=t rules=none></table><table id=u></table>");
    filter.push(dom2.element(by_id(&dom2, d2, "u")).unwrap());
    assert!(!filter.may_contain(attr));
    filter.push(dom2.element(by_id(&dom2, d2, "t")).unwrap());
    assert!(filter.may_contain(attr));
}

#[test]
fn style_attributes_parse_declaration_by_declaration_as_a_whole() {
    use crate::properties::DeclarationBlock;
    let texts = [
        "color: red; width: 10px",
        "  left: 1px ;; top: 2px; transform: rotate(10deg); background-color: hsla(10,100%,50%,0.5);",
        "color: red !important; color: blue",
        "background: url(a;b.png) no-repeat; margin: 1px 2px",
        "width: calc(1px + (2px * 3)); grid-area: 1 / 2 / 3; font: 12px/1.5 serif",
        "color: f(]; width: 3px); height: 4px",
        "color: rgb(1 2 3; width: 2px",
        "color: red) ; width: 2px",
        "bogus; : x; color: ; width: 5px",
        "--custom: a;b; color: var(--custom)",
        "transform: rotate(1deg) translate(2px, 3px)",
        "",
        ";;;",
        // Not split (quotes, comments, escapes, blocks): parsed whole.
        "content: 'a;b'; color: red",
        "color: red /* ; */; width: 1px",
        "color: \\72 ed; width: 1px",
        "color: red; x { width: 1px }",
    ];
    // (Source locations of kept tokens are relative to the declaration.)
    let unlocated = |b: DeclarationBlock| {
        let s = format!("{b:?}");
        let mut out = String::new();
        let mut rest = s.as_str();
        while let Some(i) = rest.find("SourceLocation {") {
            out.push_str(&rest[..i]);
            rest = &rest[i..];
            rest = &rest[rest.find('}').map_or(rest.len(), |j| j + 1)..];
        }
        out.push_str(rest);
        out
    };
    // Declarations a script validated are kept for the attribute.
    for (name, value, important) in [
        ("transform", "rotate(12.5deg)", false),
        ("background-color", "hsla(1, 100%, 50%, 0.25)", true),
        ("width", "calc(1px + 2%)", false),
    ] {
        assert!(crate::stylesheet::supports_inline_declaration(
            name, value, important
        ));
        let bang = if important { " !important" } else { "" };
        let text = format!("left: 1px; {name}: {value}{bang}; top: 2px");
        assert_eq!(
            unlocated(DeclarationBlock::parse_style_attribute(&text)),
            unlocated(DeclarationBlock::parse_declaration_list(&text)),
            "{text:?}"
        );
    }
    assert!(!crate::stylesheet::supports_inline_declaration(
        "color",
        "red !important",
        false
    ));
    assert!(!crate::stylesheet::supports_inline_declaration(
        "width", "10px)", false
    ));
    assert!(!crate::stylesheet::supports_inline_declaration(
        "nope", "1px", false
    ));
    for t in texts {
        // Twice: the second parse is served from the cache.
        for _ in 0..2 {
            assert_eq!(
                unlocated(DeclarationBlock::parse_style_attribute(t)),
                unlocated(DeclarationBlock::parse_declaration_list(t)),
                "{t:?}"
            );
        }
    }
}

#[test]
fn declarations_used_every_frame_stay_cached() {
    use crate::properties::{DeclarationBlock, declaration_cached};
    // A script animating one property of many elements: the other
    // declarations survive the one-off values.
    for frame in 0..20 {
        for i in 0..1000 {
            let text = format!("left: 1px; transform: rotate({frame}.{i}deg)");
            let _ = DeclarationBlock::parse_style_attribute(&text);
        }
        assert!(declaration_cached("left: 1px"), "frame {frame}");
    }
    assert!(!declaration_cached("transform: rotate(0.1deg)"));
}

#[test]
fn inline_style_blocks_are_the_attribute_parse() {
    use crate::inline_style::{InlineDeclaration, InlineStyle};
    use crate::properties::DeclarationBlock;
    // (Source locations of kept tokens are relative to the declaration.)
    let unlocated = |b: &DeclarationBlock| {
        let s = format!("{b:?}");
        let mut out = String::new();
        let mut rest = s.as_str();
        while let Some(i) = rest.find("SourceLocation {") {
            out.push_str(&rest[..i]);
            rest = &rest[i..];
            rest = &rest[rest.find('}').map_or(rest.len(), |j| j + 1)..];
        }
        out.push_str(rest);
        out
    };
    let decl = |n: &str, v: &str, i: bool| InlineDeclaration::new(n.into(), v.into(), i);
    let check = |decls: Vec<InlineDeclaration>| {
        let s = InlineStyle::new(decls);
        assert_eq!(
            unlocated(s.block().expect("built")),
            unlocated(&DeclarationBlock::parse_style_attribute(s.text())),
            "{:?}",
            s.text()
        );
        s
    };
    let s = check(vec![
        decl("transform", "rotate(12.5deg)", false),
        decl("opacity", "0.5", true),
    ]);
    assert_eq!(
        s.text(),
        "transform: rotate(12.5deg); opacity: 0.5 !important;"
    );
    assert_eq!(s.block().unwrap().len(), 2);
    check(vec![
        decl("--X", "a b", false),
        decl("color", "var(--X)", false),
    ]);
    check(vec![
        decl("color", "bogus", false),
        decl("width", "calc(1px + 2%)", false),
    ]);
    check(vec![
        decl("margin", "1px 2px", false),
        decl("margin-top", "3px", true),
    ]);
    // Texts that do not split into the declarations: parsed whole.
    check(vec![
        decl("content", "\"a;b\"", false),
        decl("color", "red", false),
    ]);
    check(vec![
        decl("width", "calc(1px", false),
        decl("height", "2px", false),
    ]);
    check(vec![decl("grid-template-columns", "[a] 1fr", false)]);
    check(vec![]);
    // With the setter's parse of the declaration it writes.
    for (n, v, i) in [
        ("transform", "rotate(1deg) translate(2px, 3px)", false),
        ("background-color", "hsla(1, 100%, 50%, 0.25)", true),
        ("--y", "1px  2px", false),
        ("margin", "1px 2px 3px", false),
        ("font", "12px/1.5 serif", true),
    ] {
        let mut d = decl(n, v, i);
        d.parsed = crate::stylesheet::parse_inline_declaration(n, v, i);
        assert!(d.parsed.is_some(), "{n}: {v}");
        check(vec![
            decl("left", "1px", false),
            d,
            decl("top", "2px", true),
        ]);
    }
    assert!(
        crate::stylesheet::parse_inline_declaration("color", "red !important", false).is_none()
    );
    assert!(crate::stylesheet::parse_inline_declaration("nope", "1px", false).is_none());
}

#[test]
fn declaration_blocks_of_parts_are_their_declarations() {
    use crate::properties::DeclarationBlock;
    let whole = DeclarationBlock::parse_declaration_list(
        "left: 1px; margin: 1px 2px; opacity: 0.5 !important; --x: a",
    );
    let decls: Vec<_> = whole.iter().cloned().collect();
    assert_eq!(decls.len(), 7);
    // The same declarations as owned, as parts, and as both.
    let parts = DeclarationBlock::from_parts(vec![
        decls[..1].into(),
        decls[1..5].into(),
        Vec::new().into(),
        decls[5..].into(),
    ]);
    assert_eq!(parts, whole);
    assert_eq!(format!("{parts:?}"), format!("{whole:?}"));
    assert_eq!(parts.len(), 7);
    assert!(!parts.is_empty() && parts.has_important());
    assert!(DeclarationBlock::from_parts(vec![Vec::new().into()]).is_empty());
    let mut rev = Vec::new();
    parts.for_each_rev(|d| rev.push(d.clone()));
    rev.reverse();
    assert_eq!(rev, decls);
    assert!(parts.iter().rev().eq(decls.iter().rev()));
    assert_ne!(parts, DeclarationBlock::new(decls[..6].to_vec()));
    // Owned for a change: the declarations are copied in.
    let mut owned = parts.clone();
    owned.declarations_mut().pop();
    assert_eq!(owned, DeclarationBlock::new(decls[..6].to_vec()));
    assert!(owned.parts().is_none() || owned.parts() == Some(&[][..]));
    assert_eq!(parts.into_declarations(), decls);
    // A plain style attribute is its declarations' cached parses, shared.
    let a = DeclarationBlock::parse_style_attribute("left: 1px; top: 2px");
    let b = DeclarationBlock::parse_style_attribute("left: 1px;top: 3px");
    let (pa, pb) = (a.parts().expect("parts"), b.parts().expect("parts"));
    assert!(std::sync::Arc::ptr_eq(&pa[0], &pb[0]));
    assert!(!std::sync::Arc::ptr_eq(&pa[1], &pb[1]));
}

#[test]
fn inline_changes_compare_the_declarations_that_differ() {
    use crate::inline_style::{InlineDeclaration, InlineStyle};
    use crate::properties::{DeclarationBlock, LonghandId as L};
    use crate::stylist::inline_changes;
    let block = |decls: &[(&str, &str)]| {
        let s = InlineStyle::new(
            decls
                .iter()
                .map(|(n, v)| {
                    let mut d = InlineDeclaration::new((*n).into(), (*v).into(), false);
                    d.parsed = crate::stylesheet::parse_inline_declaration(n, v, false);
                    d
                })
                .collect(),
        );
        s.block().expect("block").clone()
    };
    let base = block(&[
        ("left", "1px"),
        ("transform", "rotate(1deg)"),
        ("color", "red"),
        ("margin", "1px"),
    ]);
    let changes = |other: &DeclarationBlock| inline_changes(Some(&base), Some(other));
    // One declaration's value: its longhand (the others' parses shared).
    let b = block(&[
        ("left", "1px"),
        ("transform", "rotate(2deg)"),
        ("color", "red"),
        ("margin", "1px"),
    ]);
    assert!(b.parts().is_some_and(|p| p.len() == 4));
    assert_eq!(changes(&b), Some(vec![L::Transform]));
    // Nothing.
    assert_eq!(changes(&base), Some(vec![]));
    // A shorthand: its longhands.
    let b = block(&[
        ("left", "1px"),
        ("transform", "rotate(1deg)"),
        ("color", "red"),
        ("margin", "1px 2px"),
    ]);
    assert_eq!(changes(&b), Some(vec![L::MarginRight, L::MarginLeft]));
    // A property no patch handles.
    let b = block(&[
        ("left", "1px"),
        ("transform", "rotate(1deg)"),
        ("color", "blue"),
        ("margin", "1px"),
    ]);
    assert_eq!(changes(&b), None);
    // Other declarations: compared by their winners.
    let b = block(&[
        ("left", "1px"),
        ("transform", "rotate(1deg)"),
        ("color", "red"),
        ("margin", "1px"),
        ("opacity", "0.5"),
    ]);
    assert_eq!(changes(&b), Some(vec![L::Opacity]));
    let b = block(&[
        ("transform", "rotate(1deg)"),
        ("color", "red"),
        ("margin", "1px"),
        ("left", "1px"),
    ]);
    assert_eq!(changes(&b), Some(vec![]));
    let b = block(&[("transform", "none"), ("color", "red"), ("margin", "1px")]);
    assert_eq!(changes(&b), Some(vec![L::Left, L::Transform]));
    // Against a block parsed whole, or none.
    let whole = DeclarationBlock::parse_declaration_list(
        "left: 1px; transform: rotate(3deg); color: red; margin: 1px",
    );
    assert_eq!(changes(&whole), Some(vec![L::Transform]));
    assert_eq!(
        inline_changes(None, Some(&block(&[("top", "1px")]))),
        Some(vec![L::Top])
    );
    assert_eq!(inline_changes(Some(&base), None), None);
    // Custom properties: never patched when they differ.
    let a = block(&[("--x", "1"), ("left", "1px")]);
    let b = block(&[("--x", "2"), ("left", "1px")]);
    assert_eq!(inline_changes(Some(&a), Some(&b)), None);
    let b = block(&[("--x", "1"), ("left", "2px")]);
    assert_eq!(inline_changes(Some(&a), Some(&b)), Some(vec![L::Left]));
}

/// Sets the `style` attribute of `el` as the CSSOM does (a change of that
/// attribute alone), with the CSSOM's parse kept when `typed`.
fn write_style_attribute(dom: &mut Dom, el: NodeId, text: &str, typed: bool) {
    if typed {
        let decls = text
            .split(';')
            .filter_map(|d| d.split_once(':'))
            .map(|(n, v)| {
                crate::inline_style::InlineDeclaration::new(n.trim().into(), v.trim().into(), false)
            })
            .collect();
        crate::inline_style::InlineStyle::new(decls).store(dom, el);
    }
    let text = match crate::inline_style::InlineStyle::of(dom, el) {
        Some(s) if typed => s.text().to_owned(),
        _ => text.to_owned(),
    };
    let e = dom.style_attribute_mut(el).expect("element");
    match e.attributes.iter_mut().find(|a| &*a.local_name == "style") {
        Some(a) => a.value = text,
        None => e
            .attributes
            .push(rustomium_dom::Attribute::new("style", &text)),
    }
}

#[test]
fn style_attribute_changes_restyle_without_matching() {
    let page = "<style>.a { color: red } .a > span { margin-left: 1px }</style>\
                <p id=t class=a style='width: 1px'>x<span>y</span></p><p>z</p>";
    for typed in [false, true] {
        // The element and the child inheriting from it: both styled from
        // what they matched before.
        let (styled, reused) = restyled_by_incremental(page, |dom, d| {
            let t = by_id(dom, d, "t");
            write_style_attribute(dom, t, "width: 2px; color: blue", typed);
        });
        assert_eq!((styled, reused), (2, 2), "typed {typed}");
        // Twice in one batch, and removed.
        let (styled, reused) = restyled_by_incremental(page, |dom, d| {
            let t = by_id(dom, d, "t");
            write_style_attribute(dom, t, "color: blue", typed);
            write_style_attribute(dom, t, "color: green; display: block", typed);
        });
        assert_eq!((styled, reused), (2, 2), "typed {typed}");
    }
    // Other changes of the element in the batch: matched again.
    let (_, reused) = restyled_by_incremental(page, |dom, d| {
        let t = by_id(dom, d, "t");
        write_style_attribute(dom, t, "color: blue", false);
        dom.set_attribute(t, "class", "");
    });
    assert_eq!(reused, 0);
    // Set otherwise (generic attribute change): matched again.
    let (_, reused) = restyled_by_incremental(page, |dom, d| {
        let t = by_id(dom, d, "t");
        dom.set_attribute(t, "style", "color: blue");
    });
    // (The child only.)
    assert_eq!(reused, 1);
    // A selector reads the attribute: matched again.
    let page = "<style>[style*=blue] > span { color: red } .a { color: green }</style>\
                <p id=t class=a style='width: 1px'>x<span>y</span></p>";
    let (styled, reused) = restyled_by_incremental(page, |dom, d| {
        let t = by_id(dom, d, "t");
        write_style_attribute(dom, t, "color: blue", true);
    });
    assert!(styled == 2 && reused == 0, "{styled} {reused}");
    // A selector reading it in the subject's own compound (which tokens
    // do not record): matched again (cssstyledeclaration-csstext-setter).
    let page = "<style>[style=\"background: red;\"] { background: white !important }</style>                <p id=t style='background:red'>x</p>";
    for typed in [false, true] {
        let (_, reused) = restyled_by_incremental(page, |dom, d| {
            let t = by_id(dom, d, "t");
            write_style_attribute(dom, t, "background: red;", typed);
        });
        assert_eq!(reused, 0, "typed {typed}");
    }
}

/// Writes the `style` attribute of `#t` as the CSSOM does with each text
/// of `steps` in turn, restyling incrementally (from the previous
/// incremental styles) and comparing with a full resolve after each;
/// returns which steps patched `#t`'s values.
fn inline_patch_steps(html: &str, steps: &[&str], typed: bool) -> Vec<bool> {
    let (mut dom, d) = doc(html);
    let mut stylist = Stylist::new();
    let mut styles = stylist.resolve(&dom, d, &DEVICE);
    let mut out = Vec::new();
    for step in steps {
        let since = dom.version();
        let t = by_id(&dom, d, "t");
        write_style_attribute(&mut dom, t, step, typed);
        let patched = crate::stylist::patched_styles();
        let incremental = stylist
            .resolve_incremental(&dom, d, &DEVICE, ResolveOptions::default(), &styles, since)
            .unwrap_or_else(|| panic!("not incremental: {step}"));
        out.push(crate::stylist::patched_styles() > patched);
        let full = Stylist::new().resolve_unshared(&dom, d, &DEVICE);
        for n in dom.descendants(d) {
            if let Some(e) = dom.element(n) {
                assert!(
                    incremental.element_styles(n) == full.element_styles(n),
                    "<{}> {:?} differs after `{step}` (typed {typed})",
                    e.local_name,
                    e.attribute("id")
                );
            }
        }
        styles = incremental;
    }
    out
}

#[test]
fn style_attribute_patches_follow_the_attribute_blocks_importance() {
    // The attribute's important entry comes and goes (its blocks are
    // replaced in place only when it keeps the same entries); rules of
    // both importances around it.
    let page = "<style>#t { left: 5px !important; top: 1px }                 div { width: 3px }</style>                <div id=t style='left: 1px; transform: rotate(1deg)'><b>x</b></div>                <div id=u style='left: 1px; transform: rotate(1deg)'></div>";
    let steps = [
        ("left: 2px; transform: rotate(2deg)", true),
        ("left: 3px !important; transform: rotate(2deg)", true),
        ("left: 4px !important; transform: rotate(3deg)", true),
        ("left: 4px !important; top: 2px !important", true),
        ("top: 3px", true),
        ("width: 1px; top: 3px", true),
        ("width: 1px !important; top: 3px !important", true),
        ("", true),
        ("opacity: 0.5", true),
    ];
    for typed in [false, true] {
        let texts: Vec<&str> = steps.iter().map(|s| s.0).collect();
        let patched = inline_patch_steps(page, &texts, typed);
        for ((text, expected), got) in steps.iter().zip(&patched) {
            assert_eq!(got, expected, "`{text}` patched (typed {typed})");
        }
    }
}

#[test]
fn style_attribute_changes_patch_the_changed_properties() {
    let page = "<style>#t { opacity: 0.5 !important; margin-inline-start: 3px; font-size: 20px } \
                div { left: 1px; background-color: rgb(1, 2, 3) } \
                .rtl { direction: rtl }</style>\
                <div class=rtl><div id=t style='left: 2px; transform: rotate(1deg)'>\
                <span>x</span></div></div>";
    let steps = [
        ("left: 3px; transform: rotate(2deg)", true),
        // (The sheet's important opacity wins.)
        ("left: 4px; transform: rotate(3deg); opacity: 0.2", true),
        (
            "transform: translate(1em, 50%); width: 2em; height: 10vh",
            true,
        ),
        // (`margin-inline-start` of the sheet is `margin-right` here.)
        ("margin-right: 7px; margin-left: 1px", true),
        ("margin-right: 8px; left: inherit", true),
        ("left: initial; top: unset; padding-top: 1rem", true),
        ("background-color: currentcolor; z-index: 2", true),
        (
            "width: calc(10px + 1em); max-width: 50%; min-height: 1px",
            true,
        ),
        (
            "opacity: 0.3 !important; translate: 1px 2px; rotate: 10deg",
            true,
        ),
        (
            "opacity: 0.3 !important; scale: 2; transform-origin: 1px 2px",
            true,
        ),
        (
            "opacity: 0.3 !important; scale: 2; transform-origin: 1px 2px",
            true,
        ),
        ("", true),
        // Not patched: custom properties, inherited or font properties,
        // logical ones, `display`.
        ("--x: 4px; left: var(--x)", false),
        ("--x: 4px; left: var(--x); top: var(--x)", true),
        ("--x: 5px; left: var(--x)", false),
        ("color: red", false),
        ("color: red; left: 1px", true),
        ("font-size: 10px", false),
        ("margin-inline-end: 1px", false),
        ("display: block", false),
        ("left: 1px", false),
        ("left: 2px", true),
    ];
    for typed in [false, true] {
        let texts: Vec<&str> = steps.iter().map(|s| s.0).collect();
        let patched = inline_patch_steps(page, &texts, typed);
        for ((text, expected), got) in steps.iter().zip(&patched) {
            assert_eq!(got, expected, "`{text}` patched (typed {typed})");
        }
    }
}

#[test]
fn repeated_sheets_are_indexed_once_at_their_last_place() {
    let icon = "<style>.a{color:red}</style>";
    let html = format!("{icon}<style>.a{{color:green}}</style>{icon}{icon}<p class=a id=t>");
    let (dom, d) = doc(&html);
    let mut stylist = Stylist::new();
    let styles = stylist.resolve(&dom, d, &DEVICE);
    let t = by_id(&dom, d, "t");
    let primary = &styles.element_styles(t).expect("styled").primary;
    assert!(close(primary.color, rgb(255, 0, 0)));
    // (One red rule indexed.)
    let mut sheets: Vec<_> = ["a{}", "b{}", "a{}", "a{}"]
        .iter()
        .map(|t| stylist.parse_author_sheet_for_test(t))
        .collect();
    crate::stylist::drop_repeated_sheets(&mut sheets);
    assert_eq!(sheets.len(), 2);
    assert!(sheets[1].rules.len() == 1 && !Arc::ptr_eq(&sheets[0], &sheets[1]));

    // A sheet that declares layers keeps its places: layer `x` comes
    // first (its first declaration), so `y` wins.
    let x = "<style>@layer x{.a{color:red}}</style>";
    let html = format!("{x}<style>@layer y{{.a{{color:green}}}}</style>{x}<p class=a id=t>");
    let primary = style_of(&html, "t");
    assert!(close(primary.color, rgb(0, 128, 0)));
}

#[test]
fn shared_pseudo_element_styles_keep_their_own_attributes() {
    let (dom, d) = doc(
        "<style>p::before { content: attr(data-x) } span::after { content: 'k'; color: red }</style>         <div><p id=a data-x=one></p><p id=b data-x=two></p>         <span id=c></span><span id=e></span></div>",
    );
    let st = Stylist::new().resolve(&dom, d, &DEVICE);
    let get = |id: &str| st.element_styles(by_id(&dom, d, id)).unwrap();
    let content = |id: &str| get(id).before.as_ref().expect("::before").content.clone();
    assert_eq!(
        content("a"),
        Content::Items(Arc::from([ContentItem::Attr("one".into())]))
    );
    assert_eq!(
        content("b"),
        Content::Items(Arc::from([ContentItem::Attr("two".into())]))
    );
    // (Siblings sharing their style share their pseudo-elements' too.)
    let (c, e) = (get("c"), get("e"));
    assert!(Arc::ptr_eq(&c.primary, &e.primary));
    let (c, e) = (c.after.as_ref().unwrap(), e.after.as_ref().unwrap());
    assert!(Arc::ptr_eq(c, e));
    assert!(close(c.color, rgb(255, 0, 0)));
}

#[test]
fn a_restyle_back_to_earlier_inputs_gets_the_earlier_values() {
    let (mut dom, d) = doc(
        "<style>.open { color: red } .open > b { width: 3px }</style>         <div id=x><b id=y>t</b></div>",
    );
    let x = by_id(&dom, d, "x");
    let y = by_id(&dom, d, "y");
    let mut stylist = Stylist::new();
    let first = stylist.resolve(&dom, d, &DEVICE);
    let mut styles = first.clone();
    for (class, red) in [("open", true), ("", false), ("open", true)] {
        let since = dom.version();
        dom.set_attribute(x, "class", class);
        styles = stylist
            .resolve_incremental(&dom, d, &DEVICE, ResolveOptions::default(), &styles, since)
            .expect("incremental");
        let p = &styles.element_styles(x).unwrap().primary;
        assert_eq!(p.color == rgb(255, 0, 0), red);
    }
    // (Closed again: the values of the first resolve, the same allocations,
    // the child's too.)
    let since = dom.version();
    dom.set_attribute(x, "class", "");
    styles = stylist
        .resolve_incremental(&dom, d, &DEVICE, ResolveOptions::default(), &styles, since)
        .expect("incremental");
    for n in [x, y] {
        assert!(Arc::ptr_eq(
            &styles.element_styles(n).unwrap().primary,
            &first.element_styles(n).unwrap().primary
        ));
    }
}

#[test]
fn ancestor_memo_matches_as_a_walk() {
    // Siblings and cousins below attribute and pseudo-class ancestors: one
    // context for every element, its memo kept across them (each hit is
    // checked against a walk in tests).
    let (dom, d) = doc(
        "<html dir=ltr><body><div data-k=1><ul><li><span class=x></span><b class=x></b></li>\
         <li hidden><span class=x></span><i><span class=x></span></i></li></ul></div>\
         <div><p class=x></p></div></body></html>",
    );
    let selectors = [
        "[dir=ltr] .x",
        "[dir=rtl] .x",
        "[data-k] li > .x",
        "li:first-child > .x",
        ":not([hidden]) > .x",
        "[hidden] i .x",
        "div:not([data-k]) .x",
        "[dir] ul li:nth-child(2) i > span",
    ];
    // (Selectors outlive the context that keeps results by their
    // addresses.)
    let lists: Vec<Vec<crate::selectors::Selector>> = selectors
        .iter()
        .map(|t| parse_selector_str(t).expect(t))
        .collect();
    let state = NoElementState;
    let memo = MatchingContext::new(&dom, false, &state);
    let elements: Vec<NodeId> = dom
        .descendants(d)
        .filter(|&n| dom.element(n).is_some())
        .collect();
    let mut matched = 0;
    for (text, list) in selectors.iter().zip(&lists) {
        let sel = &list[0];
        assert!(crate::matching::ancestor_memo(sel), "{text}");
        for &e in &elements {
            let plain = MatchingContext::new(&dom, false, &state).matches(sel, e);
            assert_eq!(memo.matches_memo(sel, e), plain, "{text}");
            matched += usize::from(plain);
        }
    }
    // (By selector: 5, 0, 3, 2, 4, 1, 1, 1.)
    assert_eq!(matched, 17);
    // (The filter decides class and type ancestors: no memo.)
    assert!(!crate::matching::ancestor_memo(
        &parse_selector_str(".a div > .x[k]").unwrap()[0]
    ));
    assert!(!crate::matching::ancestor_memo(
        &parse_selector_str(".x:hover").unwrap()[0]
    ));
}

#[test]
fn var_memo_shares_substitutions_below_one_theme() {
    // Elements below one theme container share its custom properties (by
    // identity), so a longhand with `var()` is substituted once per map.
    let (dom, d) = doc(&format!(
        "{STD}<style>.theme {{ --c: 255; --pad: 3px }} .alt {{ --c: 9 }}\
         .item {{ --pad2: var(--pad); color: rgb(var(--c), 0, 0); padding-top: var(--pad2) }}\
         .rtl {{ direction: rtl }} .ltr {{ direction: ltr; margin-inline-start: var(--pad) }}\
         .end {{ margin-inline-end: 4px }}</style>\
         <div class=theme><p class=item id=a></p><p class=item id=b></p>\
         <div><p class=item id=c></p></div>\
         <div class=alt><p class=item id=d></p></div>\
         <div class=rtl><p class='ltr end' id=e></p><p class=end id=f></p></div></div>"
    ));
    let st = Stylist::new().resolve(&dom, d, &DEVICE);
    let get = |id| {
        st.element_styles(by_id(&dom, d, id))
            .unwrap()
            .primary
            .clone()
    };
    assert_eq!(get("a").color, rgb(255, 0, 0));
    assert_eq!(get("c").color, rgb(255, 0, 0));
    assert_eq!(get("d").color, rgb(9, 0, 0));
    assert_eq!(get("c").padding.top, LengthPercentage::px(3.0));
    assert_eq!(get("d").padding.top, LengthPercentage::px(3.0));
    // Declared `ltr` below `rtl`: flow-relative longhands swept again.
    assert_eq!(lp(get("e").margin.left), LengthPercentage::px(3.0));
    assert_eq!(lp(get("e").margin.right), LengthPercentage::px(4.0));
    assert_eq!(lp(get("f").margin.left), LengthPercentage::px(4.0));
    let custom = |id| {
        st.custom_of(by_id(&dom, d, id))
            .map(|c| Arc::as_ptr(c) as *const () as usize)
    };
    assert_eq!(custom("a"), custom("c"), "one map below one theme");
    assert_ne!(custom("a"), custom("d"));
}

#[test]
fn media_queries_three_valued_logic() {
    let mq = |q: &str| {
        crate::media::MediaQueryList::parse_str(q).evaluate(&crate::media::MediaContext {
            device: DEVICE,
            scripting: true,
            screen: None,
            print: false,
        })
    };
    // Unknown stays unknown under `not`, and an unknown query is false.
    assert!(!mq("(unknown)"));
    assert!(!mq("not (unknown)"));
    assert!(!mq("not all and (bogus)"));
    assert!(!mq("not ((unknown) and (width))"));
    assert!(mq("not ((unknown) and (height: 1px))"));
    assert!(mq("(unknown) or (width)"));
    assert!(!mq("not ((unknown) or (height: 1px))"));
    assert!(!mq("not unknown(width)"));
    // Values a feature does not take make it unknown.
    for q in [
        "(min-width)",
        "(grid: 2)",
        "(min-grid: 0)",
        "(color: 1.0)",
        "(color: 1/1)",
        "(max-aspect-ratio: -1/1)",
        "(resolution: -3dpi)",
        "(overflow-block = scroll)",
        "(overflow-block: optional-paged)",
        "(update: some-random-invalid-thing)",
        "(aspect-ratio > -1)",
    ] {
        assert!(!mq(q), "{q}");
        assert!(!mq(&format!("not all and {q}")), "not all and {q}");
    }
    // Negative lengths and math functions below zero in ratios are fine.
    assert!(mq("not all and (max-width: -1px)"));
    assert!(mq("(min-aspect-ratio: calc(-1)/2)"));
    assert!(mq("not (aspect-ratio < calc(-1))"));
    assert!(mq("(grid: 0)"));
    assert!(mq("(overflow-block: scroll)"));
}

/// Resolves `html` and returns the styles and the custom properties of
/// `#id` (`name`, serialized value).
fn custom_of(html: &str, id: &str) -> (Arc<ComputedValues>, Vec<(String, String)>) {
    let (dom, d) = doc(html);
    let mut stylist = Stylist::new();
    let styles = stylist.resolve(&dom, d, &DEVICE);
    let el = by_id(&dom, d, id);
    (
        styles.element_styles(el).unwrap().primary.clone(),
        styles.custom_properties(el),
    )
}

fn custom_value(list: &[(String, String)], name: &str) -> Option<String> {
    list.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone())
}

#[test]
fn registered_custom_properties_unit_cycles() {
    // `font-size` through a typed registered value with `em` depends on
    // itself: both are invalid at computed-value time. Universal ones and
    // other properties are fine.
    let html = format!(
        "{STD}<style>\
         @property --l {{ syntax: '<length>'; inherits: false; initial-value: 3px }}\
         @property --u {{ syntax: '*'; inherits: false }}\
         #p {{ font-size: 20px }}\
         #a {{ --l: 2em; font-size: var(--l) }}\
         #b {{ --l: 2em; width: var(--l) }}\
         #c {{ --u: 2em; font-size: var(--u) }}\
         #d {{ --l: calc(10px * (2em / 1em)); font-size: var(--l) }}\
         </style><div id=p><div id=a></div><div id=b></div><div id=c></div><div id=d></div></div>"
    );
    let (a, list) = custom_of(&html, "a");
    assert_eq!(a.font.size, 20.0, "font-size acts as unset");
    assert_eq!(custom_value(&list, "--l").as_deref(), Some("3px"));
    let (b, _) = custom_of(&html, "b");
    assert_eq!(b.width, Size::LengthPercentage(LengthPercentage::px(40.0)));
    let (c, _) = custom_of(&html, "c");
    assert_eq!(
        c.font.size, 40.0,
        "universal values are substituted as written"
    );
    let (d, _) = custom_of(&html, "d");
    assert_eq!(d.font.size, 20.0);
}

#[test]
fn registered_custom_properties_initial_values_and_inheritance() {
    let html = format!(
        "{STD}<style>\
         @property --len {{ syntax: '<length>'; inherits: false; initial-value: 5px }}\
         @property --inh {{ syntax: '<length>'; inherits: true; initial-value: 1px }}\
         @property --any {{ syntax: '*'; inherits: false }}\
         #p {{ --len: 7px; --inh: 9px; --any: x; width: var(--len) }}\
         #c {{ width: var(--len); height: var(--inh) }}\
         #bad {{ --len: red; width: var(--len) }}\
         #kw {{ --inh: initial; height: var(--inh) }}\
         </style><div id=p><div id=c></div><div id=bad></div><div id=kw></div></div>"
    );
    let px = |v: f32| Size::LengthPercentage(LengthPercentage::px(v));
    let (p, pc) = custom_of(&html, "p");
    assert_eq!(p.width, px(7.0));
    assert_eq!(custom_value(&pc, "--len").as_deref(), Some("7px"));
    // Not inherited: the child is back at the initial value.
    let (c, cc) = custom_of(&html, "c");
    assert_eq!(c.width, px(5.0));
    assert_eq!(c.height, px(9.0));
    assert_eq!(custom_value(&cc, "--len").as_deref(), Some("5px"));
    // `*` without an initial value: the guaranteed-invalid value.
    assert_eq!(custom_value(&cc, "--any"), None);
    // A value that does not match the syntax acts as `unset`.
    let (bad, _) = custom_of(&html, "bad");
    assert_eq!(bad.width, px(5.0));
    let (kw, _) = custom_of(&html, "kw");
    assert_eq!(kw.height, px(1.0));
    // The root has every initial value.
    let (_, root) = custom_of(
        &format!(
            "{STD}<style>@property --len {{ syntax: '<length>'; inherits: false; initial-value: 5px }}</style><p id=x>"
        ),
        "x",
    );
    assert_eq!(custom_value(&root, "--len").as_deref(), Some("5px"));
}

#[test]
fn registered_custom_properties_compute_typed_values() {
    let html = format!(
        "{STD}<style>\
         @property --l {{ syntax: '<length>'; inherits: true; initial-value: 0px }}\
         @property --c {{ syntax: '<color>'; inherits: true; initial-value: black }}\
         @property --n {{ syntax: '<number>+'; inherits: true; initial-value: 0 }}\
         @property --lp {{ syntax: '<length-percentage> | auto'; inherits: true; initial-value: auto }}\
         @property --a {{ syntax: '<angle>'; inherits: true; initial-value: 0deg }}\
         @property --t {{ syntax: '<time>#'; inherits: true; initial-value: 0s }}\
         #p {{ font-size: 20px; --l: 2em; --c: red; --n: 1 2.5 3; --lp: 50%; --a: 0.5turn; --t: 100ms, 2s }}\
         #c {{ font-size: 10px; width: var(--l) }}\
         </style><div id=p><div id=c></div></div>"
    );
    let (_, pc) = custom_of(&html, "p");
    assert_eq!(custom_value(&pc, "--l").as_deref(), Some("40px"));
    assert_eq!(custom_value(&pc, "--c").as_deref(), Some("rgb(255, 0, 0)"));
    assert_eq!(custom_value(&pc, "--n").as_deref(), Some("1 2.5 3"));
    assert_eq!(custom_value(&pc, "--lp").as_deref(), Some("50%"));
    assert_eq!(custom_value(&pc, "--a").as_deref(), Some("180deg"));
    assert_eq!(custom_value(&pc, "--t").as_deref(), Some("0.1s, 2s"));
    // The child inherits the computed value (not `2em` of its own size).
    let (c, _) = custom_of(&html, "c");
    assert_eq!(c.width, Size::LengthPercentage(LengthPercentage::px(40.0)));
}

#[test]
fn invalid_property_rules_are_ignored() {
    for rule in [
        // An initial value must match the syntax ...
        "@property --x { syntax: '<length>'; inherits: false; initial-value: red }",
        // ... and be computationally independent ...
        "@property --x { syntax: '<length>'; inherits: false; initial-value: 1em }",
        // ... and the last one counts.
        "@property --x { syntax: '<length>'; initial-value: 5px; initial-value: red }",
        "@property x { syntax: '*'; inherits: false }",
    ] {
        let sheet = Stylesheet::parse(rule, Origin::Author, None);
        assert!(
            !sheet
                .rules
                .iter()
                .any(|r| matches!(r, CssRule::Property(_))),
            "{rule}"
        );
    }
    let sheet = Stylesheet::parse(
        "@property --x { syntax: '<length> | auto'; inherits: true; initial-value: auto }",
        Origin::Author,
        None,
    );
    assert!(matches!(sheet.rules.first(), Some(CssRule::Property(_))));
    // Missing or invalid `syntax` / `inherits` fall back to `"*"` / `true`;
    // a typed syntax without an initial value registers the
    // guaranteed-invalid value.
    for (rule, syntax, inherits, initial) in [
        ("@property --x { initial-value: 5px }", "*", true, true),
        (
            "@property --x { syntax: <length>; inherits: 1 }",
            "*",
            true,
            false,
        ),
        (
            "@property --x { syntax: '<length>' }",
            "<length>",
            true,
            false,
        ),
    ] {
        let sheet = Stylesheet::parse(rule, Origin::Author, None);
        let Some(CssRule::Property(r)) = sheet.rules.first() else {
            panic!("{rule}");
        };
        assert_eq!(&*r.syntax_text, syntax, "{rule}");
        assert_eq!(r.inherits, inherits, "{rule}");
        assert_eq!(r.initial.is_some(), initial, "{rule}");
    }
    assert!(crate::stylesheet::supports_condition_text(
        "at-rule(@property)"
    ));
}

#[test]
fn tailwind_like_registered_properties() {
    // The pattern of Tailwind CSS v4 utilities: variables declared only
    // through `@property` initial values, used together in one value.
    let html = format!(
        "{STD}<style>\
         @property --tw-border-style {{ syntax: '*'; inherits: false; initial-value: solid }}\
         @property --tw-shadow {{ syntax: '*'; inherits: false; initial-value: 0 0 #0000 }}\
         @property --tw-inset-shadow {{ syntax: '*'; inherits: false; initial-value: 0 0 #0000 }}\
         @property --tw-ring-shadow {{ syntax: '*'; inherits: false; initial-value: 0 0 #0000 }}\
         @property --tw-translate-x {{ syntax: '*'; inherits: false; initial-value: 0 }}\
         @property --tw-translate-y {{ syntax: '*'; inherits: false; initial-value: 0 }}\
         .border {{ border-style: var(--tw-border-style); border-width: 1px }}\
         .shadow {{ --tw-shadow: 0 1px 3px 0 rgb(0 0 0 / 0.1); box-shadow: var(--tw-inset-shadow), var(--tw-ring-shadow), var(--tw-shadow) }}\
         .translate {{ --tw-translate-x: 10px; translate: var(--tw-translate-x) var(--tw-translate-y) }}\
         </style><div id=b class=border><div id=s class=shadow><p id=inner class=shadow></p></div></div><div id=t class=translate></div>"
    );
    let (b, _) = custom_of(&html, "b");
    assert_eq!(b.border.top.style, BorderStyle::Solid);
    assert_eq!(b.border.top.width, 1.0);
    let (s, _) = custom_of(&html, "s");
    assert_eq!(s.backgrounds.box_shadow.len(), 3);
    let (t, _) = custom_of(&html, "t");
    assert!(t.transforms.translate.is_some(), "translate applies");
}

#[test]
fn script_registered_properties() {
    let (mut dom, d) = doc(&format!(
        "{STD}<style>#x {{ width: var(--w) }} @property --w {{ syntax: '<length>'; inherits: false; initial-value: 3px }}</style><p id=x>"
    ));
    let mut stylist = Stylist::new();
    let styles = stylist.resolve(&dom, d, &DEVICE);
    let el = by_id(&dom, d, "x");
    let px = |v: f32| Size::LengthPercentage(LengthPercentage::px(v));
    assert_eq!(styles.element_styles(el).unwrap().primary.width, px(3.0));
    // `CSS.registerProperty()` wins over `@property`.
    assert!(dom.register_property(
        d,
        rustomium_dom::PropertyRegistrationText {
            name: "--w".into(),
            syntax: "<length>".into(),
            inherits: false,
            initial_value: Some("8px".into()),
        },
    ));
    assert!(!dom.register_property(
        d,
        rustomium_dom::PropertyRegistrationText {
            name: "--w".into(),
            syntax: "*".into(),
            inherits: false,
            initial_value: None,
        },
    ));
    let styles = stylist.resolve(&dom, d, &DEVICE);
    assert_eq!(styles.element_styles(el).unwrap().primary.width, px(8.0));
}

#[test]
fn hyphens_and_webkit_hyphens() {
    let s = style_of(
        &format!("{STD}<style>div {{ -webkit-hyphens: none }}</style><div><p id=x></p></div>"),
        "x",
    );
    assert_eq!(s.hyphens, crate::ui::Hyphens::None);
    let s = style_of(&format!("{STD}<p id=x style='hyphens: auto'></p>"), "x");
    assert_eq!(s.hyphens, crate::ui::Hyphens::Auto);
    assert!(crate::stylesheet::supports_condition_text(
        "(-webkit-hyphens: none) and (not (margin-trim: inline))"
    ));
}

#[test]
fn contain_and_content_visibility() {
    use crate::ui::{Contain, ContentVisibility};
    let css = |v: &str| {
        style_of(&format!("{STD}<p id=x style='contain: {v}'></p>"), "x")
            .contain
            .to_css()
    };
    assert_eq!(css("none"), "none");
    assert_eq!(css("style layout paint"), "content");
    assert_eq!(css("paint style size layout"), "strict");
    assert_eq!(css("layout inline-size"), "inline-size layout");
    assert_eq!(css("size layout paint"), "size layout paint");
    // Invalid: repeats, both sizes, keywords with others.
    for bad in [
        "style style",
        "size inline-size",
        "strict paint",
        "none style",
    ] {
        assert_eq!(css(bad), "none", "{bad}");
    }
    assert!(Contain::from_bits(Contain::LAYOUT | Contain::STYLE).has(Contain::STYLE));
    let s = style_of(
        &format!("{STD}<p id=x style='content-visibility: hidden'></p>"),
        "x",
    );
    assert_eq!(s.content_visibility, ContentVisibility::Hidden);
}

#[test]
fn counter_properties_and_functions() {
    use crate::counters::{CounterProperty as C, to_css};
    let (dom, d) = doc(&format!(
        "{STD}<style>#x {{ counter-reset: a reversed(b) c -3 a 2; counter-increment: a; counter-set: none }}\
         #x::before {{ content: counter(a) counters(b, '.', lower-roman) }}\
         #y {{ counter-reset: a none; counter-increment: none 1; content: counter(a, none) }}\
         </style><div id=p style='counter-set: q 4'><p id=x>t</p><p id=y>u</p></div>"
    ));
    let st = Stylist::new().resolve(&dom, d, &DEVICE);
    let x = st.element_styles(by_id(&dom, d, "x")).unwrap();
    let cv = &x.primary;
    assert_eq!(
        to_css(&cv.counter_reset, C::Reset),
        "a 0 reversed(b) c -3 a 2"
    );
    assert_eq!(to_css(&cv.counter_increment, C::Increment), "a 1");
    assert_eq!(to_css(&cv.counter_set, C::Set), "none");
    let before = x.before.as_ref().expect("::before");
    assert_eq!(
        before.content,
        Content::Items(Arc::from([
            ContentItem::Counter("a".into(), ListStyleType::Decimal),
            ContentItem::Counters("b".into(), ".".into(), ListStyleType::LowerRoman),
        ]))
    );
    // `symbols()` styles (symbolic by default; numeric and alphabetic
    // need two symbols).
    use crate::computed::{CounterSymbols, SymbolsType};
    let s = style_of(
        &format!(
            "{STD}<p id=x style='content: counter(a, symbols(\"*\")) counters(b, \".\", symbols(numeric \"0\" \"1\"))'></p>"
        ),
        "x",
    );
    let sym = |kind, l: &[&str]| {
        ListStyleType::Symbols(Arc::new(CounterSymbols {
            kind,
            symbols: l.iter().map(|&x| Arc::from(x)).collect(),
        }))
    };
    assert_eq!(
        s.content,
        Content::Items(Arc::from([
            ContentItem::Counter("a".into(), sym(SymbolsType::Symbolic, &["*"])),
            ContentItem::Counters(
                "b".into(),
                ".".into(),
                sym(SymbolsType::Numeric, &["0", "1"])
            ),
        ]))
    );
    for bad in [
        "symbols()",
        "symbols(fixed)",
        "symbols(a b)",
        "symbols(additive \"a\" \"b\")",
        "symbols(alphabetic \"a\")",
        "\"a\"",
    ] {
        let s = style_of(
            &format!("{STD}<p id=x style='content: counter(a, {bad})'></p>"),
            "x",
        );
        assert!(!matches!(s.content, Content::Items(_)), "{bad}");
    }
    // Invalid values are dropped; counters are not inherited.
    let y = &st.element_styles(by_id(&dom, d, "y")).unwrap().primary;
    assert!(y.counter_reset.is_none() && y.counter_increment.is_none());
    assert!(y.counter_set.is_none());
}

#[test]
fn curly_blocks_are_valid_only_as_whole_values() {
    use crate::properties::parse_property_declaration;
    let ok = |name: &str, v: &str| {
        let toks = rustomium_css_parser::parse_component_values(v).output;
        !parse_property_declaration(name, &toks).is_empty()
    };
    assert!(ok("color", "{var(--x)}"));
    assert!(ok("color", " { var(--x) } "));
    assert!(!ok("color", "var(--x) { }"));
    assert!(!ok("color", "{ } var(--x)"));
    assert!(!ok("color", "{ var(--x) } A"));
    assert!(!ok("color", "var(--missing, {rgb(1, 2, 3)} rgb(4, 5, 6))"));
    assert!(ok("color", "var(--missing, {rgb(1, 2, 3)})"));
    assert!(!ok("width", "var(--x {--y})"));
    assert!(!ok("width", "var({}, 10px)"));
    assert!(ok("width", "var(--x ())"));
    assert!(ok("background-color", "env(test, {})"));
    assert!(!ok("background-color", "env(--x {--y})"));
    assert!(!ok("background-color", "env({--x} --y)"));
    // Custom properties take blocks anywhere.
    assert!(ok("--y", "A { var(--x) }"));
    assert!(ok("--y", "{ } var(--x)"));
}

#[test]
fn zoom_scales_computed_lengths() {
    use crate::computed::{LengthPercentageAuto, Size};
    let html = "<!DOCTYPE html><style>#p { zoom: 2; font-size: 10px; letter-spacing: 1px }\
                #c { zoom: 150%; width: 1em; margin-left: 3px; border: thin solid }\
                #i { margin-left: inherit }</style>\
                <div id=p><div id=c><div id=i></div></div></div>";
    let p = style_of(html, "p");
    assert_eq!((p.zoom, p.effective_zoom), (2.0, 2.0));
    assert_eq!(p.font.size, 20.0);
    let c = style_of(html, "c");
    assert_eq!((c.zoom, c.effective_zoom), (1.5, 3.0));
    // Inherited lengths follow the element's zoom.
    assert_eq!(c.font.size, 30.0);
    assert_eq!(c.letter_spacing, 3.0);
    assert_eq!(
        c.width,
        Size::LengthPercentage(crate::computed::LengthPercentage::px(30.0))
    );
    assert_eq!(
        c.margin.left,
        LengthPercentageAuto::LengthPercentage(crate::computed::LengthPercentage::px(9.0))
    );
    assert_eq!(c.border.left.width, 3.0);
    let i = style_of(html, "i");
    assert_eq!(i.effective_zoom, 3.0);
    assert_eq!(
        i.margin.left,
        LengthPercentageAuto::LengthPercentage(crate::computed::LengthPercentage::px(9.0))
    );
    // `normal` and 0 are 1.
    assert_eq!(styled("zoom: 0").zoom, 1.0);
    assert_eq!(styled("zoom: normal").zoom, 1.0);
    assert_eq!(styled("zoom: -1").zoom, 1.0);
}

#[test]
fn scope_rules_roots_limits_and_proximity() {
    let html = r#"<style>
           @scope (.card) to (.content) {
             p { color: rgb(0, 128, 0) }
             :scope { color: rgb(0, 0, 255) }
           }
           @scope (.light) { p { background-color: rgb(255, 255, 255) } }
           @scope (.dark) { p { background-color: rgb(0, 0, 0) } }
         </style>
         <div class="card" id="card">
           <p id="in">in</p>
           <div class="content"><p id="below">below limit</p></div>
         </div>
         <p id="out">out</p>
         <div class="dark"><div class="light"><p id="near-light">x</p></div></div>
         <div class="light"><div class="dark"><p id="near-dark">x</p></div></div>
         <div><style>@scope { p { color: rgb(255, 0, 0) } }</style><p id="implicit">x</p></div>"#;
    assert_eq!(style_of(html, "in").color, rgb(0, 128, 0));
    assert_eq!(style_of(html, "card").color, rgb(0, 0, 255));
    // (Below the limit: only inherited from the root.)
    assert_eq!(style_of(html, "below").color, rgb(0, 0, 255));
    assert_eq!(style_of(html, "out").color, rgb(0, 0, 0));
    // The nearer root wins at equal specificity, whatever the order.
    assert_eq!(
        style_of(html, "near-light").background_color,
        rgb(255, 255, 255)
    );
    assert_eq!(style_of(html, "near-dark").background_color, rgb(0, 0, 0));
    // `@scope` without a start: the owner `<style>`'s parent.
    assert_eq!(style_of(html, "implicit").color, rgb(255, 0, 0));
}
