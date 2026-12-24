//! `element.style`: the inline declaration block of an element, as the
//! script prelude's `CSSStyleDeclaration` sees it (name, value and
//! priority of each declaration, in order).
//!
//! The block is an [`InlineStyle`] kept with the element in the DOM, for
//! the `style` attribute text it came from: a write (`el.style.color =
//! 'red'`, `setProperty`) parses only the value written, changes the kept
//! declarations and serializes them into the attribute (with its mutation
//! records, logged as a change of the `style` attribute alone); style
//! resolution takes the kept declaration block instead of parsing the
//! attribute. The attribute is parsed again only when it changed by other
//! means (`setAttribute`).
//!
//! <https://drafts.csswg.org/cssom/#the-cssstyledeclaration-interface>

use oxide_js::vm::CallCtx;
use rustomium_dom::NodeId;
use rustomium_style::inline_style::{InlineDeclaration as Decl, InlineStyle};

use crate::dom::node::{with_dom, with_dom_mut};
use crate::rt::{JsResult, Value, Vm};

/// Shorthands whose longhands are read from them (`margin-top` of
/// `margin: 1px 2px`) and removed with them.
const SHORTHANDS: &[(&str, [&str; 4])] = &[
    (
        "margin",
        ["margin-top", "margin-right", "margin-bottom", "margin-left"],
    ),
    (
        "padding",
        [
            "padding-top",
            "padding-right",
            "padding-bottom",
            "padding-left",
        ],
    ),
    ("inset", ["top", "right", "bottom", "left"]),
];

/// A property name as declarations store it: custom properties as
/// written, others in lowercase.
fn norm_name(name: &str) -> String {
    if name.starts_with("--") {
        name.to_owned()
    } else {
        name.to_lowercase()
    }
}

/// JavaScript's `String.prototype.trim` white space.
fn js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(js_space)
}

/// Numbers serialize with a leading zero (`.55` → `0.55`, CSSOM "serialize
/// a CSS component value"); strings and `url()` are left alone. Libraries
/// feature-test with it (jQuery's `support.opacity` checks `/^0.55/`
/// against `style="opacity:.55"`).
fn canon_numbers(v: String) -> String {
    if !v.contains('.') {
        return v;
    }
    // (Bytes: what is looked at is ASCII; other characters are passed
    // over.) The places of the `.`s that get a `0` before them.
    let b = v.as_bytes();
    let mut zeros: Vec<usize> = Vec::new();
    let mut i = 0;
    // The byte before the current one in the same unquoted part (`None`
    // at the start of the value or of a part).
    let mut prev: Option<u8> = None;
    while i < b.len() {
        let c = b[i];
        // Quoted strings (with escapes) and `url(...)` are left as they are.
        if c == b'"' || c == b'\'' {
            let mut j = i + 1;
            let mut closed = false;
            while j < b.len() {
                if b[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if b[j] == c {
                    closed = true;
                    break;
                }
                j += 1;
            }
            if closed {
                i = j + 1;
                prev = None;
                continue;
            }
        }
        if (c == b'u' || c == b'U')
            && b.len() >= i + 4
            && b[i..i + 4].eq_ignore_ascii_case(b"url(")
            && let Some(close) = b[i + 4..].iter().position(|&x| x == b')')
        {
            i += 4 + close + 1;
            prev = None;
            continue;
        }
        // `(^|[^\w.#\-])(-?)\.(\d)` → `$1$20.$3`.
        let boundary = prev.is_none_or(|p| {
            !(p.is_ascii_alphanumeric() || matches!(p, b'_' | b'.' | b'#' | b'\\' | b'-'))
        });
        if boundary {
            let dot = if c == b'-' { i + 1 } else { i };
            if b.get(dot) == Some(&b'.') && b.get(dot + 1).is_some_and(u8::is_ascii_digit) {
                zeros.push(dot);
                prev = Some(b[dot + 1]);
                i = dot + 2;
                continue;
            }
        }
        prev = Some(c);
        i += 1;
    }
    if zeros.is_empty() {
        return v;
    }
    let mut out = String::with_capacity(v.len() + zeros.len());
    let mut from = 0;
    for at in zeros {
        out.push_str(&v[from..at]);
        out.push('0');
        from = at;
    }
    out.push_str(&v[from..]);
    out
}

/// Splits declarations on `;` outside quotes and parentheses (the last
/// declaration of a property wins, in its place at the end).
fn parse_declarations(text: &str) -> Vec<Decl> {
    let mut out: Vec<Decl> = Vec::new();
    let push = |decl: &str, out: &mut Vec<Decl>| {
        let Some(colon) = decl.find(':') else { return };
        if colon == 0 {
            return;
        }
        let name = norm_name(js_trim(&decl[..colon]));
        let mut value = js_trim(&decl[colon + 1..]).to_owned();
        let mut important = false;
        if let Some(cut) = important_suffix(&value) {
            important = true;
            value = js_trim(&value[..cut]).to_owned();
        }
        if name.is_empty() || value.is_empty() {
            return;
        }
        if !name.starts_with("--") {
            value = canon_numbers(value);
        }
        out.retain(|d| d.name != name);
        out.push(Decl::new(name, value, important));
    };
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut start = 0;
    let mut iter = text.char_indices();
    while let Some((i, c)) = iter.next() {
        if let Some(q) = quote {
            if c == '\\' {
                iter.next();
            } else if c == q {
                quote = None;
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
        } else if c == '(' {
            depth += 1;
        } else if c == ')' {
            depth = depth.saturating_sub(1);
        } else if c == ';' && depth == 0 {
            push(&text[start..i], &mut out);
            start = i + 1;
        }
    }
    push(&text[start..], &mut out);
    out
}

/// Where a trailing `!important` (`/!\s*important\s*$/i`) starts.
fn important_suffix(value: &str) -> Option<usize> {
    let t = value.trim_end_matches(js_space);
    let lower = t.to_ascii_lowercase();
    let rest = lower.strip_suffix("important")?;
    let rest = rest.trim_end_matches(js_space);
    let bang = rest.strip_suffix('!')?;
    Some(bang.len())
}

/// Side `index` (top, right, bottom, left) of a box shorthand's value.
fn box_side(value: &str, index: usize) -> String {
    let parts: Vec<&str> = value.split_whitespace().collect();
    match parts.len() {
        0 => String::new(),
        1 => parts[0].to_owned(),
        2 => parts[index % 2].to_owned(),
        3 => (if index == 3 { parts[1] } else { parts[index] }).to_owned(),
        _ => parts.get(index).copied().unwrap_or("").to_owned(),
    }
}

/// The kept inline style of `el` for its current `style` attribute,
/// parsing the attribute when the kept one is stale.
fn current(dom: &mut rustomium_dom::Dom, el: NodeId) -> InlineStyle {
    let kept = InlineStyle::take(dom, el);
    let text = dom
        .element(el)
        .and_then(|e| e.attribute_ns(None, "style"))
        .unwrap_or("");
    match kept {
        Some(s) if s.text() == text => s,
        // (What the policy refused is no declaration.)
        _ if dom.style_attribute_refused(el, text) => {
            InlineStyle::unparsed(text.to_owned(), Vec::new())
        }
        _ => InlineStyle::unparsed(text.to_owned(), parse_declarations(text)),
    }
}

/// Runs `f` on the declarations of `el` (for its current `style`
/// attribute).
fn with_decls<R>(vm: &Vm, el: NodeId, f: impl FnOnce(&[Decl]) -> R) -> R {
    with_dom_mut(vm, |dom| {
        if let Some(s) = InlineStyle::of(dom, el)
            && dom
                .element(el)
                .and_then(|e| e.attribute_ns(None, "style"))
                .unwrap_or("")
                == s.text()
        {
            return f(&s.decls);
        }
        let s = current(dom, el);
        let r = f(&s.decls);
        s.store(dom, el);
        r
    })
}

/// The declaration of `name` (normalized), or of the shorthand it is a
/// side of.
fn get(decls: &[Decl], name: &str) -> Option<(String, bool)> {
    // Grid longhands and shorthands, from every grid declaration.
    if let Some(v) = rustomium_style::grid::cssom_value(
        name,
        decls
            .iter()
            .map(|d| (d.name.as_str(), d.value.as_str(), d.important)),
    ) {
        return v.filter(|(v, _)| !v.is_empty());
    }
    if let Some(d) = decls.iter().find(|d| d.name == name) {
        // Colours serialize canonically (`#FFF` → `rgb(255, 255, 255)`);
        // the text is kept as written, as serializing can lose precision
        // (the origin of a relative colour).
        let value = rustomium_style::color::specified_color_value(name, &d.value)
            .or_else(|| rustomium_style::scroll_snap::specified_value(name, &d.value))
            .or_else(|| rustomium_style::font_features::specified_value(name, &d.value))
            .or_else(|| rustomium_style::multicol::specified_value(name, &d.value))
            .or_else(|| rustomium_style::anchor::specified_value(name, &d.value))
            .or_else(|| rustomium_style::scroll_timeline::specified_value(name, &d.value))
            .unwrap_or_else(|| d.value.clone());
        return Some((value, d.important));
    }
    // Legacy shorthands `page-break-*`: their longhand, mapped back.
    if let Some(lh) = rustomium_style::multicol::legacy_page_break_longhand(name) {
        let (v, important) = get(decls, lh.name())?;
        if rustomium_style::properties::CssWide::from_ident(v.trim()).is_some() {
            return Some((v, important));
        }
        let v = rustomium_style::multicol::legacy_page_break_from(&v)?;
        return Some((v.to_owned(), important));
    }
    if let Some(v) = rustomium_style::multicol::cssom_value(name, |n| {
        decls
            .iter()
            .find(|d| d.name == n)
            .map(|d| (d.value.clone(), d.important))
    }) {
        return Some(v);
    }
    if let Some(v) = rustomium_style::anchor::cssom_value(name, |n| {
        decls
            .iter()
            .find(|d| d.name == n)
            .map(|d| (d.value.clone(), d.important))
    }) {
        return Some(v);
    }
    if let Some(v) = rustomium_style::scroll_timeline::cssom_value(name, |n| {
        decls
            .iter()
            .find(|d| d.name == n)
            .map(|d| (d.value.clone(), d.important))
    }) {
        return Some(v);
    }
    if let Some(v) = rustomium_style::font_features::cssom_value(name, |n| {
        // (Declared ones only: no recursion.)
        decls
            .iter()
            .any(|d| d.name == n)
            .then(|| get(decls, n))
            .flatten()
    }) {
        return Some(v);
    }
    // Sides of `scroll-padding` / `scroll-margin` (and their logical
    // pairs), canonical.
    for prefix in ["scroll-padding", "scroll-margin"] {
        let Some(side) = name.strip_prefix(prefix).and_then(|s| s.strip_prefix('-')) else {
            continue;
        };
        let (sh, i) = match side {
            "top" => (prefix.to_owned(), 0),
            "right" => (prefix.to_owned(), 1),
            "bottom" => (prefix.to_owned(), 2),
            "left" => (prefix.to_owned(), 3),
            "block-start" => (format!("{prefix}-block"), 0),
            "block-end" => (format!("{prefix}-block"), 1),
            "inline-start" => (format!("{prefix}-inline"), 0),
            "inline-end" => (format!("{prefix}-inline"), 1),
            _ => continue,
        };
        if let Some(d) = decls.iter().find(|d| d.name == sh) {
            let v = rustomium_style::scroll_snap::specified_side(&sh, &d.value, i)
                .unwrap_or_else(|| box_side(&d.value, i));
            return Some((v, d.important));
        }
    }
    for (sh, longhands) in SHORTHANDS {
        if let Some(i) = longhands.iter().position(|l| *l == name)
            && let Some(d) = decls.iter().find(|d| d.name == *sh)
        {
            return Some((box_side(&d.value, i), d.important));
        }
    }
    None
}

/// Removing longhand `name` that a box shorthand declaration (`margin`,
/// `scroll-padding`, …) sets: the shorthand's declaration becomes the
/// declarations of its other longhands, in its place.
fn split_shorthand(decls: &mut Vec<Decl>, name: &str) -> bool {
    use rustomium_style::properties::{LonghandId, ShorthandId};
    let Some(at) = decls.iter().position(|d| {
        ShorthandId::from_name(&d.name)
            .is_some_and(|s| s.longhands().iter().any(|l| l.name() == name))
    }) else {
        return false;
    };
    let d = decls[at].clone();
    let Some(sh) = ShorthandId::from_name(&d.name) else {
        return false;
    };
    let longhands: Vec<LonghandId> = sh.longhands();
    let one = std::slice::from_ref(&d);
    let Some(rest) = longhands
        .iter()
        .map(|l| get(one, l.name()).map(|(v, _)| (l.name(), v)))
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    let rest: Vec<Decl> = rest
        .into_iter()
        .filter(|(n, _)| *n != name)
        .map(|(n, v)| {
            let mut x = Decl::new(n.to_owned(), v.clone(), d.important);
            x.parsed = rustomium_style::stylesheet::parse_inline_declaration(n, &v, d.important);
            x
        })
        .collect();
    decls.splice(at..=at, rest);
    true
}

fn element_arg(vm: &Vm, c: &CallCtx<'_>) -> Option<NodeId> {
    let el = crate::view::node_arg(vm, &c.arg(0))?;
    with_dom(vm, |dom| dom.element(el).is_some()).then_some(el)
}

fn string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

/// Keeps `style` with `el` and writes its text into the `style` attribute.
fn write(vm: &mut Vm, el: NodeId, style: InlineStyle) -> JsResult<()> {
    let text = style.text().to_owned();
    with_dom_mut(vm, |dom| style.store(dom, el));
    set_style_attribute(vm, el, text)
}

/// Sets the `style` attribute as `[CEReactions]` members of
/// `CSSStyleDeclaration` do: an `attributeChangedCallback` runs before the
/// member returns.
fn set_style_attribute(vm: &mut Vm, el: NodeId, text: String) -> JsResult<()> {
    crate::dom::custom_elements::ce_reactions(vm, |vm| {
        crate::dom::attrs::set_style_value(vm, el, text);
        Ok(())
    })
}

/// `N.styleGet(el, name, priority)`: the value (`priority`: the priority)
/// of property `name` in the inline block of `el`.
pub(crate) fn n_style_get(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = element_arg(vm, c) else {
        return Ok(Value::str(""));
    };
    let name = norm_name(&string(vm, &c.arg(1))?);
    let priority = matches!(c.arg(2), Value::Bool(true));
    let found = with_decls(vm, el, |d| get(d, &name));
    Ok(Value::str(&match found {
        Some((_, true)) if priority => "important".to_owned(),
        Some(_) if priority => String::new(),
        Some((v, _)) => v,
        None => String::new(),
    }))
}

/// `N.styleSet(el, name, value, priority)`: `setProperty` (or
/// `removeProperty` with an empty value) on the inline block of `el`:
/// unknown properties, values that do not parse and priorities other
/// than `important` are ignored. The `style` attribute changes only when a
/// declaration did ("updated" / "removed").
/// Whether every `{` in `value` outside strings has its `}`, in order.
fn balanced_braces(value: &str) -> bool {
    let mut depth = 0usize;
    let mut quote = None;
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(_), '\\') => {
                chars.next();
            }
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '\\') => {
                chars.next();
            }
            (None, '{') => depth += 1,
            (None, '}') => match depth.checked_sub(1) {
                Some(d) => depth = d,
                None => return false,
            },
            _ => {}
        }
    }
    depth == 0
}

pub(crate) fn n_style_set(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = element_arg(vm, c) else {
        return Ok(Value::Undefined);
    };
    let name = norm_name(&string(vm, &c.arg(1))?);
    let value = match c.arg(2) {
        Value::Null | Value::Undefined => String::new(),
        v => string(vm, &v)?,
    };
    let priority = match c.arg(3) {
        Value::Undefined => String::new(),
        v => string(vm, &v)?.to_lowercase(),
    };
    let important = match priority.as_str() {
        "" => false,
        "important" => true,
        _ => return Ok(Value::Undefined),
    };
    let mut value = js_trim(&value).to_owned();
    let mut name = name;
    // Legacy shorthands `page-break-*` set their longhand, under its name
    // (they never appear in `cssText`; CSS Fragmentation 3 §3.4).
    if let Some(lh) = rustomium_style::multicol::legacy_page_break_longhand(&name) {
        if value.is_empty() {
            name = lh.name().to_owned();
        } else if rustomium_style::properties::CssWide::from_ident(&value).is_some() {
            name = lh.name().to_owned();
            value = value.to_ascii_lowercase();
        } else if let Some(v) = rustomium_style::multicol::legacy_page_break_to(lh, &value) {
            name = lh.name().to_owned();
            value = v.to_owned();
        } else if !value.to_ascii_lowercase().contains("var(") {
            return Ok(Value::Undefined);
        }
    }
    // (`{}`-blocks are allowed in values, as in `--x: { a }` and
    // `color: {var(--x)}`, css-syntax-3: only unbalanced ones and a `;`
    // would end the declaration.)
    if value.contains(';') || !balanced_braces(&value) {
        return Ok(Value::Undefined);
    }
    if !name.starts_with("--") {
        value = canon_numbers(value);
    }
    if rustomium_style::grid::is_grid_property(&name) && set_grid(vm, el, &name, &value, important)?
    {
        return Ok(Value::Undefined);
    }
    // A shorthand sets its longhands: their declarations go.
    let longhands: Vec<&'static str> = rustomium_style::properties::ShorthandId::from_name(&name)
        .filter(|s| *s != rustomium_style::properties::ShorthandId::All)
        .map(|s| s.longhands().into_iter().map(|l| l.name()).collect())
        .unwrap_or_default();
    // (A write of the value the declaration has changes nothing.)
    let same = with_decls(vm, el, |d| {
        d.iter()
            .any(|d| d.name == name && d.value == value && d.important == important)
            && !d.iter().any(|d| longhands.contains(&d.name.as_str()))
    });
    if same {
        return Ok(Value::Undefined);
    }
    let parsed = if value.is_empty() {
        None
    } else {
        match rustomium_style::stylesheet::parse_inline_declaration(&name, &value, important) {
            Some(p) => Some(p),
            None => return Ok(Value::Undefined),
        }
    };
    let mut style = with_dom_mut(vm, |dom| current(dom, el));
    let l = &mut style.decls;
    // (`font` covers `font-variant`.)
    if !longhands.is_empty() && !value.is_empty() {
        l.retain(|d| {
            d.name == name
                || !rustomium_style::properties::ShorthandId::from_name(&d.name)
                    .is_some_and(|s| s.longhands().iter().all(|x| longhands.contains(&x.name())))
        });
    }
    let i = l.iter().position(|d| d.name == name);
    let before = l.len();
    let mut split = false;
    if value.is_empty() {
        if let Some(i) = i {
            l.remove(i);
        } else if split_shorthand(l, &name) {
            split = true;
        }
        if let Some((_, longhands)) = SHORTHANDS.iter().find(|(s, _)| *s == name) {
            l.retain(|d| !longhands.contains(&d.name.as_str()));
        }
        if l.len() == before && !split {
            with_dom_mut(vm, |dom| style.store(dom, el));
            return Ok(Value::Undefined);
        }
    } else if let Some(i) = i {
        l[i].value = value;
        l[i].important = important;
        l[i].parsed = parsed;
        l.retain(|d| !longhands.contains(&d.name.as_str()));
    } else {
        l.retain(|d| !longhands.contains(&d.name.as_str()));
        if rustomium_style::properties::LonghandId::from_name(&name)
            .is_some_and(rustomium_style::font_features::is_font_feature_longhand)
        {
            split_shorthand(l, &name);
        }
        let mut d = Decl::new(name, value, important);
        d.parsed = parsed;
        l.push(d);
    }
    write(vm, el, InlineStyle::new(style.decls))?;
    Ok(Value::Undefined)
}

/// Sets grid property `name` (`value` empty: removes it): the grid
/// declarations become longhand declarations, in the place of the first
/// one (CSSOM; `cssText` puts shorthands back where it can). `false` when
/// the generic path applies (`var()`).
fn set_grid(vm: &mut Vm, el: NodeId, name: &str, value: &str, important: bool) -> JsResult<bool> {
    use rustomium_style::grid::{GridSet, cssom_set, is_grid_property};
    let mut style = with_dom_mut(vm, |dom| current(dom, el));
    let l = &mut style.decls;
    let result = cssom_set(
        l.iter()
            .filter(|d| is_grid_property(&d.name))
            .map(|d| (d.name.as_str(), d.value.as_str(), d.important)),
        name,
        value,
        important,
    );
    let new = match result {
        GridSet::Generic => {
            with_dom_mut(vm, |dom| style.store(dom, el));
            return Ok(false);
        }
        GridSet::Ignore => {
            with_dom_mut(vm, |dom| style.store(dom, el));
            return Ok(true);
        }
        GridSet::Decls(d) => d,
    };
    let at = l
        .iter()
        .position(|d| is_grid_property(&d.name))
        .unwrap_or(l.len());
    let old: Vec<(String, String, bool)> = l
        .iter()
        .filter(|d| is_grid_property(&d.name))
        .map(|d| (d.name.clone(), d.value.clone(), d.important))
        .collect();
    if old == new {
        with_dom_mut(vm, |dom| style.store(dom, el));
        return Ok(true);
    }
    l.retain(|d| !is_grid_property(&d.name));
    let at = at.min(l.len());
    let decls: Vec<Decl> = new
        .into_iter()
        .map(|(n, v, important)| {
            let mut d = Decl::new(n, v, important);
            d.parsed =
                rustomium_style::stylesheet::parse_inline_declaration(&d.name, &d.value, important);
            d
        })
        .collect();
    l.splice(at..at, decls);
    write(vm, el, InlineStyle::new(style.decls))?;
    Ok(true)
}

/// `N.styleText(el)`: `cssText` of the inline block of `el`.
pub(crate) fn n_style_text(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = element_arg(vm, c) else {
        return Ok(Value::str(""));
    };
    let text = with_decls(vm, el, rustomium_style::inline_style::serialize);
    Ok(Value::str(&text))
}

/// `N.styleSetText(el, text)`: sets `cssText` of the inline block of `el`.
pub(crate) fn n_style_set_text(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = element_arg(vm, c) else {
        return Ok(Value::Undefined);
    };
    let text = string(vm, &c.arg(1))?;
    write(vm, el, InlineStyle::new(parse_declarations(&text)))?;
    Ok(Value::Undefined)
}

/// `N.styleNames(el)`: the property names of the inline block of `el`, in
/// order (`length`, `item()`, iteration).
pub(crate) fn n_style_names(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = element_arg(vm, c) else {
        return Ok(Value::Object(vm.new_array(Vec::new())));
    };
    let names: Vec<String> = with_decls(vm, el, |d| d.iter().map(|d| d.name.clone()).collect());
    let values = names.iter().map(|n| Value::str(n)).collect();
    Ok(Value::Object(vm.new_array(values)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_get_a_leading_zero() {
        assert_eq!(canon_numbers(".5".into()), "0.5");
        assert_eq!(canon_numbers("-.5em".into()), "-0.5em");
        assert_eq!(canon_numbers("1.5 .25".into()), "1.5 0.25");
        assert_eq!(canon_numbers("a.5".into()), "a.5");
        assert_eq!(canon_numbers("#.5".into()), "#.5");
        assert_eq!(canon_numbers("'.5' .5".into()), "'.5' 0.5");
        assert_eq!(canon_numbers("url(a.5) .5".into()), "url(a.5) 0.5");
        assert_eq!(
            canon_numbers("calc(.5px + -.5px)".into()),
            "calc(0.5px + -0.5px)"
        );
        assert_eq!(canon_numbers("x-.5".into()), "x-.5");
    }

    /// The values are those of the first version (which copied every
    /// value), and a value that needs no change is not copied.
    #[test]
    fn numbers_are_canonical_as_before() {
        fn reference(v: &str) -> String {
            if !v.contains('.') {
                return v.to_owned();
            }
            // (Bytes: what is inserted and looked at is ASCII; other characters
            // are copied as they are.)
            let b = v.as_bytes();
            let mut out: Vec<u8> = Vec::with_capacity(v.len() + 4);
            let mut i = 0;
            // The byte before the current one in the same unquoted part (`None`
            // at the start of the value or of a part).
            let mut prev: Option<u8> = None;
            while i < b.len() {
                let c = b[i];
                // Quoted strings (with escapes) and `url(...)` are copied as they are.
                if c == b'"' || c == b'\'' {
                    let mut j = i + 1;
                    let mut closed = false;
                    while j < b.len() {
                        if b[j] == b'\\' {
                            j += 2;
                            continue;
                        }
                        if b[j] == c {
                            closed = true;
                            break;
                        }
                        j += 1;
                    }
                    if closed {
                        out.extend_from_slice(&b[i..=j]);
                        i = j + 1;
                        prev = None;
                        continue;
                    }
                }
                if (c == b'u' || c == b'U')
                    && b.len() >= i + 4
                    && b[i..i + 4].eq_ignore_ascii_case(b"url(")
                    && let Some(close) = b[i + 4..].iter().position(|&x| x == b')')
                {
                    out.extend_from_slice(&b[i..i + 4 + close + 1]);
                    i += 4 + close + 1;
                    prev = None;
                    continue;
                }
                // `(^|[^\w.#\-])(-?)\.(\d)` → `$1$20.$3`.
                let boundary = prev.is_none_or(|p| {
                    !(p.is_ascii_alphanumeric() || matches!(p, b'_' | b'.' | b'#' | b'\\' | b'-'))
                });
                if boundary {
                    let (minus, dot) = if c == b'-' { (true, i + 1) } else { (false, i) };
                    if b.get(dot) == Some(&b'.') && b.get(dot + 1).is_some_and(u8::is_ascii_digit) {
                        if minus {
                            out.push(b'-');
                        }
                        out.extend_from_slice(b"0.");
                        out.push(b[dot + 1]);
                        prev = Some(b[dot + 1]);
                        i = dot + 2;
                        continue;
                    }
                }
                out.push(c);
                prev = Some(c);
                i += 1;
            }
            String::from_utf8(out).unwrap_or_else(|_| v.to_owned())
        }

        let parts = [
            ".5",
            "-.5",
            "a.5",
            "#.5",
            "'.5'",
            "'.5",
            "\".5\\\".5\"",
            "url(.5)",
            "URL(.5",
            "x-.5",
            "_.5",
            "..5",
            "1.5",
            " .5",
            "(.5",
            "\\.5",
            "é.5",
            "-",
            ".",
            ".x",
            "rotate(12.5deg)",
            "hsl(1, 2%, .3%)",
        ];
        for a in parts {
            for b in parts {
                for sep in ["", " ", ","] {
                    let v = format!("{a}{sep}{b}");
                    assert_eq!(canon_numbers(v.clone()), reference(&v), "{v:?}");
                }
            }
        }
        let v = String::from("rotate(12.5deg) translate(1.25px, -3.5px)");
        let at = v.as_ptr();
        let out = canon_numbers(v);
        assert_eq!(out.as_ptr(), at);
    }

    #[test]
    fn declarations_parse_and_serialize() {
        let d = parse_declarations("color: red; COLOR : blue !important ; width:.5px;;--X: a;b");
        assert_eq!(
            rustomium_style::inline_style::serialize(&d),
            "color: blue !important; width: 0.5px; --X: a;"
        );
        let d = parse_declarations("background: url('a;b') ; content: \"x;y\"");
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].value, "url('a;b')");
        assert_eq!(important_suffix("red ! IMPORTANT "), Some(4));
        assert_eq!(important_suffix("red"), None);
    }

    #[test]
    fn box_sides() {
        assert_eq!(box_side("1px 2px 3px", 3), "2px");
        assert_eq!(box_side("1px 2px", 2), "1px");
        assert_eq!(box_side("1px", 1), "1px");
    }
}
