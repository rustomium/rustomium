//! CSSOM text natives: validating and serializing selector lists and media
//! query lists for the script CSSOM (`compat.js`), with the style engine's
//! parsers.
//!
//! The parsed selector model is built for matching (`:first-child` becomes
//! an `:nth-child()`, unsupported pseudo-classes collapse), so the
//! serialization is written from the selector's tokens once the parser has
//! accepted them: whitespace collapsed, combinators spaced, attribute values
//! as strings, `An+B` in canonical form, pseudo-class names lowercased
//! (<https://drafts.csswg.org/cssom/#serializing-selectors>). Media queries
//! are serialized the same way (<https://drafts.csswg.org/cssom/#serializing-media-queries>).

use std::cell::RefCell;
use std::collections::HashMap;

use oxide_js::vm::CallCtx;
use rustomium_css_parser::{
    BlockKind, ComponentValue, Token, parse_an_plus_b, parse_component_values,
    serialize_component_values, serialize_identifier, serialize_string,
};
use rustomium_dom::Namespace;
use rustomium_style::input::split_commas;
use rustomium_style::media::MediaQueryList;
use rustomium_style::selectors::{SelectorContext, parse_selector_list};

use crate::rt::{JsResult, Value, Vm};

/// Most selector texts [`serialize_selector_list`] remembers.
const MAX_CACHED: usize = 1024;

/// Flag of `N.cssSelector`: the selector list is that of a nested style
/// rule (relative selectors, `&`).
const NESTED: u32 = 1;

/// Cache key: flags, namespace rules, selector text.
type SelectorKey = (u32, Box<str>, Box<str>);

thread_local! {
    /// Serialized selector lists by (flags, namespace rules, text): CSS-in-JS
    /// libraries insert the same selectors again and again.
    static SELECTORS: RefCell<HashMap<SelectorKey, Option<Box<str>>>> =
        RefCell::default();
}

/// The namespace prefixes and whether a default namespace is declared, from
/// the text of a sheet's `@namespace` rules.
fn namespaces(rules: &str) -> (HashMap<Box<str>, Namespace>, bool) {
    let mut prefixes = HashMap::new();
    let mut default = false;
    let values = parse_component_values(rules).output;
    let mut i = 0;
    while i < values.len() {
        let is_ns = matches!(values[i].token(), Some(Token::AtKeyword(k)) if k.eq_ignore_ascii_case("namespace"));
        i += 1;
        if !is_ns {
            continue;
        }
        while values.get(i).is_some_and(ComponentValue::is_whitespace) {
            i += 1;
        }
        match values.get(i).and_then(ComponentValue::ident) {
            Some(p) => {
                prefixes.insert(Box::from(p), Namespace::Html);
            }
            None => default = true,
        }
    }
    (prefixes, default)
}

/// Validates `text` as a `<selector-list>` (`<relative-selector-list>` in a
/// nested rule) and serializes it; `None` when invalid.
pub(crate) fn serialize_selector_list(text: &str, flags: u32, ns_rules: &str) -> Option<String> {
    let key = (flags, Box::from(ns_rules), Box::from(text));
    if let Some(hit) = SELECTORS.with(|c| c.borrow().get(&key).cloned()) {
        return hit.map(String::from);
    }
    let values = parse_component_values(text).output;
    let (prefixes, default_ns) = if ns_rules.is_empty() {
        (HashMap::new(), false)
    } else {
        namespaces(ns_rules)
    };
    let ctx = SelectorContext {
        namespaces: prefixes,
        default_namespace: default_ns.then_some(Namespace::Html),
        parent: (flags & NESTED != 0).then(|| Box::from([])),
        scoped: false,
    };
    let out = parse_selector_list(&values, &ctx)
        .filter(|l| !l.is_empty())
        .map(|_| {
            let mut out = String::new();
            let w = Writer { default_ns };
            w.list(&values, &mut out);
            out
        });
    SELECTORS.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= MAX_CACHED {
            c.clear();
        }
        c.insert(key, out.as_deref().map(Box::from));
    });
    out
}

fn trim(values: &[ComponentValue]) -> &[ComponentValue] {
    let start = values
        .iter()
        .position(|v| !v.is_whitespace())
        .unwrap_or(values.len());
    let end = values
        .iter()
        .rposition(|v| !v.is_whitespace())
        .map_or(start, |e| e + 1);
    &values[start..end]
}

/// Collapses whitespace runs of `values` to single spaces (trimmed) and
/// serializes them.
fn collapsed(values: &[ComponentValue]) -> String {
    let mut kept: Vec<ComponentValue> = Vec::new();
    for v in trim(values) {
        if v.is_whitespace() && kept.last().is_some_and(ComponentValue::is_whitespace) {
            continue;
        }
        kept.push(v.clone());
    }
    serialize_component_values(&kept)
}

fn ident_out(s: &str, out: &mut String) {
    serialize_identifier(s, out);
}

struct Writer {
    /// A default namespace is declared (`*|E` keeps its prefix).
    default_ns: bool,
}

impl Writer {
    /// A selector list: complex selectors joined by `, `.
    fn list(&self, values: &[ComponentValue], out: &mut String) {
        for (i, part) in split_commas(values).into_iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            self.complex(trim(part), out);
        }
    }

    /// A forgiving list (`:is()`, `:where()`, `:has()`): valid items are
    /// serialized, invalid ones kept as written (trimmed).
    fn forgiving(&self, values: &[ComponentValue], relative: bool, out: &mut String) {
        for (i, part) in split_commas(values).into_iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let part = trim(part);
            let ctx = SelectorContext {
                parent: relative.then(|| Box::from([])),
                ..SelectorContext::default()
            };
            let ok = !part.is_empty()
                && parse_selector_list(part, &ctx)
                    .is_some_and(|l| l.len() == 1 && l[0].pseudo_element.is_none());
            if ok {
                self.complex(part, out);
            } else {
                out.push_str(&serialize_component_values(part));
            }
        }
    }

    /// A complex (or relative) selector, trimmed.
    fn complex(&self, values: &[ComponentValue], out: &mut String) {
        let mut i = 0;
        let mut ws = false;
        let mut started = false;
        while i < values.len() {
            let v = &values[i];
            if v.is_whitespace() {
                ws = true;
                i += 1;
                continue;
            }
            if let Some(c) = ['>', '+', '~'].into_iter().find(|c| v.is_delim(*c)) {
                if started {
                    out.push(' ');
                }
                out.push(c);
                out.push(' ');
                ws = false;
                started = false;
                i += 1;
                continue;
            }
            if ws && started {
                out.push(' ');
            }
            ws = false;
            i = self.compound(values, i, out);
            started = true;
        }
    }

    /// A compound selector starting at `values[i]`; returns the index after it.
    fn compound(&self, values: &[ComponentValue], mut i: usize, out: &mut String) -> usize {
        let start = out.len();
        // Type selector or universal, with its namespace prefix.
        let at = |k: usize| values.get(k);
        let name_like =
            |v: Option<&ComponentValue>| v.is_some_and(|v| v.ident().is_some() || v.is_delim('*'));
        let mut universal = false;
        if name_like(at(i)) || at(i).is_some_and(|v| v.is_delim('|')) {
            let (prefix, name) = if at(i).is_some_and(|v| v.is_delim('|')) && name_like(at(i + 1)) {
                i += 2;
                (Some(None), &values[i - 1])
            } else if at(i + 1).is_some_and(|v| v.is_delim('|')) && name_like(at(i + 2)) {
                i += 3;
                (Some(Some(&values[i - 3])), &values[i - 1])
            } else {
                i += 1;
                (None, &values[i - 1])
            };
            match prefix {
                Some(None) => out.push('|'),
                Some(Some(p)) if p.is_delim('*') => {
                    if self.default_ns {
                        out.push_str("*|");
                    }
                }
                Some(Some(p)) => {
                    ident_out(p.ident().unwrap_or(""), out);
                    out.push('|');
                }
                None => {}
            }
            match name.ident() {
                Some(n) => ident_out(n, out),
                None => {
                    out.push('*');
                    universal = out.len() == start + 1;
                }
            }
        }
        while let Some(v) = at(i) {
            if v.is_whitespace() || ['>', '+', '~'].iter().any(|c| v.is_delim(*c)) {
                break;
            }
            if universal {
                // `*.a` serializes as `.a`.
                out.truncate(start);
                universal = false;
            }
            match v {
                ComponentValue::Token(Token::Hash { value, .. }, _) => {
                    out.push('#');
                    ident_out(value, out);
                    i += 1;
                }
                ComponentValue::Token(Token::Delim('.'), _) => {
                    out.push('.');
                    if let Some(n) = at(i + 1).and_then(ComponentValue::ident) {
                        ident_out(n, out);
                    }
                    i += 2;
                }
                ComponentValue::Token(Token::Delim('&'), _) => {
                    out.push('&');
                    i += 1;
                }
                ComponentValue::Block(b) if b.kind == BlockKind::Square => {
                    self.attribute(&b.contents, out);
                    i += 1;
                }
                ComponentValue::Token(Token::Colon, _) => {
                    let element =
                        at(i + 1).is_some_and(|v| matches!(v.token(), Some(Token::Colon)));
                    i += if element { 2 } else { 1 };
                    if let Some(p) = at(i) {
                        self.pseudo(p, element, out);
                    }
                    i += 1;
                }
                other => {
                    // (Not reached for a valid selector.)
                    out.push_str(&serialize_component_values(std::slice::from_ref(other)));
                    i += 1;
                }
            }
        }
        i
    }

    fn attribute(&self, contents: &[ComponentValue], out: &mut String) {
        let t = trim(contents);
        let mut i = 0;
        let skip_ws = |i: &mut usize| {
            while t.get(*i).is_some_and(ComponentValue::is_whitespace) {
                *i += 1;
            }
        };
        out.push('[');
        // Namespace prefix: `ns|`, `*|`, `|` (not `|=`).
        let bar_at = |k: usize| {
            t.get(k).is_some_and(|v| v.is_delim('|'))
                && !t.get(k + 1).is_some_and(|v| v.is_delim('='))
        };
        if bar_at(0) {
            // `[|att]`: no namespace, serialized without the bar.
            i = 1;
        } else if (t
            .first()
            .is_some_and(|v| v.ident().is_some() || v.is_delim('*')))
            && bar_at(1)
        {
            match t[0].ident() {
                Some(p) => ident_out(p, out),
                None => out.push('*'),
            }
            out.push('|');
            i = 2;
        }
        if let Some(n) = t.get(i).and_then(ComponentValue::ident) {
            ident_out(n, out);
        }
        i += 1;
        skip_ws(&mut i);
        if let Some(op) = t.get(i) {
            if op.is_delim('=') {
                out.push('=');
                i += 1;
            } else if let Some(Token::Delim(c)) = op.token() {
                out.push(*c);
                out.push('=');
                i += 2;
            }
            skip_ws(&mut i);
            if let Some(Token::Ident(v) | Token::String(v)) =
                t.get(i).and_then(ComponentValue::token)
            {
                serialize_string(v, out);
            }
            i += 1;
            skip_ws(&mut i);
            if let Some(flag) = t.get(i).and_then(ComponentValue::ident) {
                out.push(' ');
                out.push_str(&flag.to_ascii_lowercase());
            }
        }
        out.push(']');
    }

    fn pseudo(&self, v: &ComponentValue, element: bool, out: &mut String) {
        match v {
            ComponentValue::Token(Token::Ident(n), _) => {
                let n = n.to_ascii_lowercase();
                let legacy = matches!(
                    n.as_str(),
                    "before" | "after" | "first-line" | "first-letter"
                );
                out.push_str(if element || legacy { "::" } else { ":" });
                ident_out(&n, out);
            }
            ComponentValue::Function(f) => {
                let n = f.name.to_ascii_lowercase();
                out.push_str(if element { "::" } else { ":" });
                ident_out(&n, out);
                out.push('(');
                let args = &f.arguments;
                match n.as_str() {
                    "is" | "where" | "matches" | "-webkit-any" => self.forgiving(args, false, out),
                    "has" => self.forgiving(args, true, out),
                    "not" | "host" | "host-context" | "slotted" => self.list(args, out),
                    "nth-child" | "nth-last-child" | "nth-of-type" | "nth-last-of-type" => {
                        let of = args.iter().position(|v| v.is_ident("of"));
                        let anb = &args[..of.unwrap_or(args.len())];
                        if let Some((a, b)) = parse_an_plus_b(anb) {
                            an_plus_b(a, b, out);
                        }
                        if let Some(p) = of {
                            out.push_str(" of ");
                            self.list(&args[p + 1..], out);
                        }
                    }
                    _ => {
                        for (i, part) in split_commas(args).into_iter().enumerate() {
                            if i > 0 {
                                out.push_str(", ");
                            }
                            out.push_str(&collapsed(part));
                        }
                    }
                }
                out.push(')');
            }
            other => out.push_str(&serialize_component_values(std::slice::from_ref(other))),
        }
    }
}

/// <https://drafts.csswg.org/css-syntax/#serializing-anb>
fn an_plus_b(a: i32, b: i32, out: &mut String) {
    use std::fmt::Write as _;
    if a == 0 {
        let _ = write!(out, "{b}");
        return;
    }
    match a {
        1 => out.push('n'),
        -1 => out.push_str("-n"),
        _ => {
            let _ = write!(out, "{a}n");
        }
    }
    if b > 0 {
        let _ = write!(out, "+{b}");
    } else if b < 0 {
        let _ = write!(out, "{b}");
    }
}

/// The serialized queries of a media query list (`not all` for an invalid
/// one; none for empty text).
pub(crate) fn serialize_media_list(text: &str) -> Vec<String> {
    let values = parse_component_values(text).output;
    if values.iter().all(ComponentValue::is_whitespace) {
        return Vec::new();
    }
    split_commas(&values)
        .into_iter()
        .map(|q| {
            let parsed = MediaQueryList::parse(q);
            if parsed.queries.first().is_none_or(|q| q.invalid) {
                return "not all".to_owned();
            }
            let mut out = String::new();
            media_query(trim(q), &mut out);
            out
        })
        .collect()
}

/// A valid media query (or condition), whitespace normalized: keywords
/// and media types lowercased, features as `(name: value)`.
fn media_query(values: &[ComponentValue], out: &mut String) {
    let mut first = true;
    for v in values {
        if v.is_whitespace() {
            continue;
        }
        if !first {
            out.push(' ');
        }
        first = false;
        match v {
            ComponentValue::Token(Token::Ident(n), _) => ident_out(&n.to_ascii_lowercase(), out),
            ComponentValue::Block(b) if b.kind == BlockKind::Paren => {
                out.push('(');
                media_in_parens(trim(&b.contents), out);
                out.push(')');
            }
            other => out.push_str(&serialize_component_values(std::slice::from_ref(other))),
        }
    }
}

/// A media feature name: lowercased, except a custom property's.
fn feature_name(name: &str, out: &mut String) {
    if name.starts_with("--") {
        ident_out(name, out);
    } else {
        ident_out(&name.to_ascii_lowercase(), out);
    }
}

fn media_in_parens(values: &[ComponentValue], out: &mut String) {
    // `<media-feature>`: `name: value`, `name`, or a range.
    let colon = values
        .iter()
        .position(|v| matches!(v.token(), Some(Token::Colon)));
    let nested = values
        .iter()
        .any(|v| matches!(v, ComponentValue::Block(b) if b.kind == BlockKind::Paren));
    if let (Some(c), false) = (colon, nested)
        && let Some(name) = trim(&values[..c]).first().and_then(ComponentValue::ident)
        && trim(&values[..c]).len() == 1
    {
        feature_name(name, out);
        out.push_str(": ");
        if name.starts_with("--") {
            out.push_str(&collapsed(&values[c + 1..]));
        } else {
            media_value(trim(&values[c + 1..]), out);
        }
        return;
    }
    if nested || values.first().is_some_and(|v| v.is_ident("not")) {
        media_query(values, out);
        return;
    }
    // A boolean feature or a range (`width >= 100px`, `100px < width < 200px`).
    let mut first = true;
    let mut k = 0;
    while k < values.len() {
        let v = &values[k];
        k += 1;
        if v.is_whitespace() {
            continue;
        }
        if !first {
            out.push(' ');
        }
        first = false;
        match v {
            ComponentValue::Token(Token::Ident(n), _) => feature_name(n, out),
            ComponentValue::Token(Token::Delim(c @ ('<' | '>')), _) => {
                out.push(*c);
                if values.get(k).is_some_and(|v| v.is_delim('=')) {
                    out.push('=');
                    k += 1;
                }
            }
            _ => {
                let end = values[k..]
                    .iter()
                    .position(|v| {
                        v.is_delim('<') || v.is_delim('>') || v.is_delim('=') || v.ident().is_some()
                    })
                    .map_or(values.len(), |p| p + k);
                media_value(trim(&values[k - 1..end]), out);
                k = end;
            }
        }
    }
}

/// A feature value: whitespace collapsed, ratios as `a / b`.
fn media_value(values: &[ComponentValue], out: &mut String) {
    let number = |v: &[ComponentValue]| {
        matches!(
            trim(v),
            [ComponentValue::Token(Token::Number(_), _) | ComponentValue::Function(_)]
        )
    };
    if let Some(slash) = values.iter().position(|v| v.is_delim('/'))
        && number(&values[..slash])
        && number(&values[slash + 1..])
    {
        out.push_str(&collapsed(&values[..slash]));
        out.push_str(" / ");
        out.push_str(&collapsed(&values[slash + 1..]));
        return;
    }
    if let [ComponentValue::Token(Token::Ident(n), _)] = values {
        ident_out(&n.to_ascii_lowercase(), out);
        return;
    }
    if let [ComponentValue::Token(Token::Dimension(n, unit), _)] = values {
        out.push_str(&n.repr);
        ident_out(&unit.to_ascii_lowercase(), out);
        return;
    }
    out.push_str(&collapsed(values));
}

/// `N.cssSelector(text, flags, namespaceRules)`: the serialization of the
/// selector list `text`, or `null` when it is invalid (`flags`: 1 for a
/// nested style rule; `namespaceRules`: the text of the sheet's
/// `@namespace` rules, for prefixes).
pub(crate) fn n_css_selector(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let text = vm.to_string(&c.arg(0))?.to_rust_string();
    let flags = match c.arg(1) {
        Value::Number(n) => n as u32,
        _ => 0,
    };
    let ns = match c.arg(2) {
        Value::Undefined | Value::Null => String::new(),
        v => vm.to_string(&v)?.to_rust_string(),
    };
    Ok(match serialize_selector_list(&text, flags, &ns) {
        Some(s) => Value::str(&s),
        None => Value::Null,
    })
}

/// `N.cssMediaList(text)`: the serialized media queries of `text`.
pub(crate) fn n_css_media_list(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let text = vm.to_string(&c.arg(0))?.to_rust_string();
    let items = serialize_media_list(&text)
        .iter()
        .map(|s| Value::str(s))
        .collect();
    Ok(Value::Object(vm.new_array(items)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sel(s: &str) -> Option<String> {
        serialize_selector_list(s, 0, "")
    }

    #[test]
    fn selectors_normalize() {
        assert_eq!(
            sel(" div  >  p , .a+.b ").as_deref(),
            Some("div > p, .a + .b")
        );
        assert_eq!(sel("[att=val]").as_deref(), Some("[att=\"val\"]"));
        assert_eq!(sel("[|att]").as_deref(), Some("[att]"));
        assert_eq!(sel("[*|att]").as_deref(), Some("[*|att]"));
        assert_eq!(sel("a[x='y' I]").as_deref(), Some("a[x=\"y\" i]"));
        assert_eq!(
            sel(":nth-child( -1n     - 5 )").as_deref(),
            Some(":nth-child(-n-5)")
        );
        assert_eq!(sel(":nth-child(odd)").as_deref(), Some(":nth-child(2n+1)"));
        assert_eq!(sel(":not(  :hover   )").as_deref(), Some(":not(:hover)"));
        assert_eq!(sel(":lang( j\\ a )").as_deref(), Some(":lang(j\\ a)"));
        assert_eq!(sel("*.a").as_deref(), Some(".a"));
        assert_eq!(sel(" * ").as_deref(), Some("*"));
        assert_eq!(sel("p:BEFORE").as_deref(), Some("p::before"));
        assert_eq!(sel(":HOVER").as_deref(), Some(":hover"));
        assert_eq!(sel("*|a").as_deref(), Some("a"));
        assert_eq!(sel("[\\30zonk]").as_deref(), Some("[\\30 zonk]"));
        assert_eq!(sel(":is(div )").as_deref(), Some(":is(div)"));
        assert_eq!(sel(":is(,,,)").as_deref(), Some(":is(, , , )"));
        assert_eq!(
            sel(":is(::before:HOVER  )").as_deref(),
            Some(":is(::before:HOVER)")
        );
        assert_eq!(sel(":has(> img)").as_deref(), Some(":has(> img)"));
    }

    #[test]
    fn invalid_selectors() {
        assert_eq!(sel(":-moz-focusring"), None);
        assert_eq!(sel("a:hover-nope"), None);
        assert_eq!(sel("::-moz-selection"), None);
        assert_eq!(sel(""), None);
        assert_eq!(sel("a,"), None);
        assert_eq!(sel("ns|a"), None);
        assert_eq!(
            serialize_selector_list("ns|a", 0, "@namespace ns url(x);").as_deref(),
            Some("ns|a")
        );
        assert_eq!(
            serialize_selector_list("*|a", 0, "@namespace url(x);").as_deref(),
            Some("*|a")
        );
        assert_eq!(
            serialize_selector_list("> .a", NESTED, "").as_deref(),
            Some("> .a")
        );
        assert_eq!(
            serialize_selector_list("&:hover", NESTED, "").as_deref(),
            Some("&:hover")
        );
    }

    #[test]
    fn media_lists() {
        assert_eq!(
            serialize_media_list("  screen  ,  print  "),
            ["screen", "print"]
        );
        assert_eq!(serialize_media_list("NOT  PRINT"), ["not print"]);
        assert_eq!(
            serialize_media_list("screen, bad$, print"),
            ["screen", "not all", "print"]
        );
        assert!(serialize_media_list("").is_empty());
        assert_eq!(
            serialize_media_list("screen and (min-width:480px)"),
            ["screen and (min-width: 480px)"]
        );
        assert_eq!(
            serialize_media_list("(MIN-WIDTH : 10PX) AND (color)"),
            ["(min-width: 10px) and (color)"]
        );
        assert_eq!(serialize_media_list("(width>=100px)"), ["(width >= 100px)"]);
        assert_eq!(
            serialize_media_list("(aspect-ratio:1/3)"),
            ["(aspect-ratio: 1 / 3)"]
        );
    }
}
