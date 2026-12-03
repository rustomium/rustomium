//! `element.style`: the inline declaration block of an element, as the
//! script prelude's `CSSStyleDeclaration` sees it (name, value and
//! priority of each declaration, in order).
//!
//! The block is kept parsed per element with the `style` attribute text it
//! came from: a write (`el.style.color = 'red'`, `setProperty`) changes
//! the kept block and serializes it into the attribute (with its mutation
//! records), and the attribute is parsed again only when it changed by
//! other means (`setAttribute`). Before, the prelude parsed and serialized
//! the whole attribute in script for every write.
//!
//! <https://drafts.csswg.org/cssom/#the-cssstyledeclaration-interface>

use std::collections::HashMap;

use oxide_js::vm::CallCtx;
use rustomium_dom::NodeId;

use crate::dom::node::with_dom;
use crate::rt::{JsResult, Value, Vm};
use crate::state::env;

/// The parsed inline blocks, by element.
#[derive(Debug, Default)]
pub struct InlineStyles {
    blocks: HashMap<NodeId, Block>,
    /// Whether a value parses for a property (`CSS.supports`), for the
    /// last values written.
    supported: HashMap<(String, String), bool>,
}

/// Most `supported` answers kept.
const MAX_SUPPORTED: usize = 1024;

/// Most blocks kept (older ones are parsed again when used).
const MAX_BLOCKS: usize = 8192;

#[derive(Debug, Clone, Default)]
struct Block {
    /// The `style` attribute text the declarations were parsed from (or
    /// serialized into).
    text: String,
    decls: Vec<Decl>,
}

#[derive(Debug, Clone, PartialEq)]
struct Decl {
    name: String,
    value: String,
    important: bool,
}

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
fn canon_numbers(v: &str) -> String {
    if !v.contains('.') {
        return v.to_owned();
    }
    let chars: Vec<char> = v.chars().collect();
    let mut out = String::with_capacity(v.len() + 4);
    let mut i = 0;
    // The character before the current one in the same unquoted part
    // (`None` at the start of the value or of a part).
    let mut prev: Option<char> = None;
    while i < chars.len() {
        let c = chars[i];
        // Quoted strings (with escapes) and `url(...)` are copied as they are.
        if c == '"' || c == '\'' {
            let mut j = i + 1;
            let mut closed = false;
            while j < chars.len() {
                if chars[j] == '\\' {
                    j += 2;
                    continue;
                }
                if chars[j] == c {
                    closed = true;
                    break;
                }
                j += 1;
            }
            if closed {
                out.extend(&chars[i..=j]);
                i = j + 1;
                prev = None;
                continue;
            }
        }
        if (c == 'u' || c == 'U')
            && chars.len() >= i + 4
            && chars[i..i + 4]
                .iter()
                .collect::<String>()
                .eq_ignore_ascii_case("url(")
            && let Some(close) = chars[i + 4..].iter().position(|&x| x == ')')
        {
            out.extend(&chars[i..i + 4 + close + 1]);
            i += 4 + close + 1;
            prev = None;
            continue;
        }
        // `(^|[^\w.#\\-])(-?)\.(\d)` → `$1$20.$3`.
        let boundary = prev.is_none_or(|p| {
            !(p.is_ascii_alphanumeric() || matches!(p, '_' | '.' | '#' | '\\' | '-'))
        });
        if boundary {
            let (minus, dot) = if c == '-' { (true, i + 1) } else { (false, i) };
            if chars.get(dot) == Some(&'.') && chars.get(dot + 1).is_some_and(char::is_ascii_digit)
            {
                if minus {
                    out.push('-');
                }
                out.push_str("0.");
                out.push(chars[dot + 1]);
                prev = Some(chars[dot + 1]);
                i = dot + 2;
                continue;
            }
        }
        out.push(c);
        prev = Some(c);
        i += 1;
    }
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
            value = canon_numbers(&value);
        }
        out.retain(|d| d.name != name);
        out.push(Decl {
            name,
            value,
            important,
        });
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

fn serialize(decls: &[Decl]) -> String {
    let mut out = String::new();
    for d in decls {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&d.name);
        out.push_str(": ");
        out.push_str(&d.value);
        if d.important {
            out.push_str(" !important");
        }
        out.push(';');
    }
    out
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

impl InlineStyles {
    /// The block of `el` for its current `style` attribute `text`.
    fn block(&mut self, el: NodeId, text: &str) -> &mut Block {
        if self.blocks.len() >= MAX_BLOCKS && !self.blocks.contains_key(&el) {
            self.blocks.clear();
        }
        let b = self.blocks.entry(el).or_default();
        if b.text != text {
            b.text = text.to_owned();
            b.decls = parse_declarations(text);
        }
        b
    }
}

/// Runs `f` on the parsed block of `el` (for its current `style`
/// attribute).
fn with_block<R>(vm: &Vm, el: NodeId, f: impl FnOnce(&mut Block) -> R) -> R {
    let env = env(vm);
    let dom = env.dom.borrow();
    let text = dom
        .element(el)
        .and_then(|e| e.attribute("style"))
        .unwrap_or("");
    let mut styles = env.inline_styles.borrow_mut();
    f(styles.block(el, text))
}

/// Whether `value` parses for property `name` (the declaration, with
/// `important`, is about to be written into a `style` attribute: the
/// style engine keeps what this parsed for it).
fn supported(vm: &Vm, name: &str, value: &str, important: bool) -> bool {
    let env = env(vm);
    let mut styles = env.inline_styles.borrow_mut();
    let key = (name.to_owned(), value.to_owned());
    if let Some(&s) = styles.supported.get(&key) {
        return s;
    }
    let s = rustomium_style::stylesheet::supports_inline_declaration(name, value, important);
    if styles.supported.len() >= MAX_SUPPORTED {
        styles.supported.clear();
    }
    styles.supported.insert(key, s);
    s
}

/// The declaration of `name` (normalized), or of the shorthand it is a
/// side of.
fn get(b: &Block, name: &str) -> Option<(String, bool)> {
    if let Some(d) = b.decls.iter().find(|d| d.name == name) {
        return Some((d.value.clone(), d.important));
    }
    for (sh, longhands) in SHORTHANDS {
        if let Some(i) = longhands.iter().position(|l| *l == name)
            && let Some(d) = b.decls.iter().find(|d| d.name == *sh)
        {
            return Some((box_side(&d.value, i), d.important));
        }
    }
    None
}

fn element_arg(vm: &Vm, c: &CallCtx<'_>) -> Option<NodeId> {
    let el = crate::view::node_arg(vm, &c.arg(0))?;
    with_dom(vm, |dom| dom.element(el).is_some()).then_some(el)
}

fn string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

/// Writes the declarations of `el` into its `style` attribute.
fn write(vm: &mut Vm, el: NodeId, decls: Vec<Decl>) -> JsResult<()> {
    let text = serialize(&decls);
    {
        let env = env(vm);
        let mut styles = env.inline_styles.borrow_mut();
        if styles.blocks.len() >= MAX_BLOCKS && !styles.blocks.contains_key(&el) {
            styles.blocks.clear();
        }
        styles.blocks.insert(
            el,
            Block {
                text: text.clone(),
                decls,
            },
        );
    }
    set_style_attribute(vm, el, &text)
}

/// Sets the `style` attribute as `[CEReactions]` members of
/// `CSSStyleDeclaration` do: an `attributeChangedCallback` runs before the
/// member returns.
fn set_style_attribute(vm: &mut Vm, el: NodeId, text: &str) -> JsResult<()> {
    crate::dom::custom_elements::ce_reactions(vm, |vm| {
        crate::dom::attrs::set_attribute_value(vm, el, "style", text);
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
    let found = with_block(vm, el, |b| get(b, &name));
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
    if value.contains([';', '{', '}']) {
        return Ok(Value::Undefined);
    }
    if !name.starts_with("--") {
        value = canon_numbers(&value);
    }
    // (A write of the value the declaration has changes nothing.)
    let same = with_block(vm, el, |b| {
        b.decls
            .iter()
            .any(|d| d.name == name && d.value == value && d.important == important)
    });
    if same || (!value.is_empty() && !supported(vm, &name, &value, important)) {
        return Ok(Value::Undefined);
    }
    let text = with_block(vm, el, |b| {
        let l = &mut b.decls;
        let i = l.iter().position(|d| d.name == name);
        let before = l.len();
        if value.is_empty() {
            if let Some(i) = i {
                l.remove(i);
            }
            if let Some((_, longhands)) = SHORTHANDS.iter().find(|(s, _)| *s == name) {
                l.retain(|d| !longhands.contains(&d.name.as_str()));
            }
            if l.len() == before {
                return None;
            }
        } else if let Some(i) = i {
            l[i].value = value;
            l[i].important = important;
        } else {
            l.push(Decl {
                name,
                value,
                important,
            });
        }
        // (The kept block is that of the text written below.)
        b.text = serialize(&b.decls);
        Some(b.text.clone())
    });
    if let Some(text) = text {
        set_style_attribute(vm, el, &text)?;
    }
    Ok(Value::Undefined)
}

/// `N.styleText(el)`: `cssText` of the inline block of `el`.
pub(crate) fn n_style_text(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = element_arg(vm, c) else {
        return Ok(Value::str(""));
    };
    let text = with_block(vm, el, |b| serialize(&b.decls));
    Ok(Value::str(&text))
}

/// `N.styleSetText(el, text)`: sets `cssText` of the inline block of `el`.
pub(crate) fn n_style_set_text(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = element_arg(vm, c) else {
        return Ok(Value::Undefined);
    };
    let text = string(vm, &c.arg(1))?;
    write(vm, el, parse_declarations(&text))?;
    Ok(Value::Undefined)
}

/// `N.styleNames(el)`: the property names of the inline block of `el`, in
/// order (`length`, `item()`, iteration).
pub(crate) fn n_style_names(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = element_arg(vm, c) else {
        return Ok(Value::Object(vm.new_array(Vec::new())));
    };
    let names: Vec<String> =
        with_block(vm, el, |b| b.decls.iter().map(|d| d.name.clone()).collect());
    let values = names.iter().map(|n| Value::str(n)).collect();
    Ok(Value::Object(vm.new_array(values)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_get_a_leading_zero() {
        assert_eq!(canon_numbers(".5"), "0.5");
        assert_eq!(canon_numbers("-.5em"), "-0.5em");
        assert_eq!(canon_numbers("1.5 .25"), "1.5 0.25");
        assert_eq!(canon_numbers("a.5"), "a.5");
        assert_eq!(canon_numbers("#.5"), "#.5");
        assert_eq!(canon_numbers("'.5' .5"), "'.5' 0.5");
        assert_eq!(canon_numbers("url(a.5) .5"), "url(a.5) 0.5");
        assert_eq!(canon_numbers("calc(.5px + -.5px)"), "calc(0.5px + -0.5px)");
        assert_eq!(canon_numbers("x-.5"), "x-.5");
    }

    #[test]
    fn declarations_parse_and_serialize() {
        let d = parse_declarations("color: red; COLOR : blue !important ; width:.5px;;--X: a;b");
        assert_eq!(
            serialize(&d),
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
