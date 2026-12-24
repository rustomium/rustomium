//! Splitting style sheet text into its rules for the CSSOM classes of
//! `compat.js`: the rules a sheet object holds are texts, taken from the
//! `<style>` or loaded sheet (megabytes on some pages) when a script
//! first reads or changes them.

use oxide_js::vm::conv::{is_js_whitespace, trim_js};
use oxide_js::vm::value::JsStr;
use oxide_js::vm::{CallCtx, JsResult, Value, Vm};

const fn ch(c: char) -> u16 {
    c as u16
}

const BACKSLASH: u16 = ch('\\');
const QUOTE: u16 = ch('"');
const APOSTROPHE: u16 = ch('\'');
const SLASH: u16 = ch('/');
const STAR: u16 = ch('*');

fn is_newline(c: u16) -> bool {
    matches!(c, 0x0a | 0x0c | 0x0d)
}

/// The position after the `*/` at or after `from`.
fn comment_end(t: &[u16], from: usize) -> Option<usize> {
    let from = from.min(t.len());
    t[from..]
        .windows(2)
        .position(|w| w == [STAR, SLASH])
        .map(|i| from + i + 2)
}

fn starts_with(t: &[u16], at: usize, s: &str) -> bool {
    t.get(at..at + s.len())
        .is_some_and(|x| x.iter().copied().eq(s.bytes().map(u16::from)))
}

/// Whether an unquoted-url function (`url(`) begins at `i`, not in the
/// middle of an identifier.
fn url_function(t: &[u16], i: usize) -> bool {
    let is = |k: usize, c: char| t.get(i + k).is_some_and(|&u| u | 0x20 == ch(c));
    if !(is(0, 'u') && is(1, 'r') && is(2, 'l') && t.get(i + 3) == Some(&ch('('))) {
        return false;
    }
    i == 0 || {
        let p = t[i - 1];
        !(p >= 0x80
            || p == BACKSLASH
            || p == ch('-')
            || p == ch('_')
            || (p as u8).is_ascii_alphanumeric())
    }
}

/// The top-level rules of `t`, trimmed, not checked; what is left open at
/// the end is closed. With `whole`, text after the last rule that is not a
/// rule is returned too.
fn split_rules(t: &[u16], whole: bool) -> Vec<Vec<u16>> {
    let n = t.len();
    let mut out: Vec<Vec<u16>> = Vec::new();
    let mut open: Vec<u16> = Vec::new();
    let (mut start, mut i) = (0, 0);
    let mut tail = "";
    let pending = |start: usize, end: usize| trim_js(&t[start..end.min(n)]);
    let blank = |start: usize, end: usize| t[start..end].iter().all(|&c| is_js_whitespace(c));
    while i < n {
        let c = t[i];
        // (Most of a sheet is none of these.)
        if c > 0x7f || (c as u8).is_ascii_alphanumeric() && c | 0x20 != ch('u') {
            i += 1;
            continue;
        }
        if c == SLASH && t.get(i + 1) == Some(&STAR) {
            let Some(end) = comment_end(t, i + 2) else {
                tail = "*/";
                break;
            };
            if open.is_empty() && blank(start, i) {
                start = end;
            }
            i = end;
            continue;
        }
        if c == BACKSLASH {
            i += if t.get(i + 1).is_some_and(|&c| is_newline(c)) {
                1
            } else {
                2
            };
            continue;
        }
        if c == QUOTE || c == APOSTROPHE {
            let mut j = i + 1;
            while j < n && t[j] != c && !is_newline(t[j]) {
                j += if t[j] == BACKSLASH { 2 } else { 1 };
            }
            if j >= n {
                tail = if c == QUOTE { "\"" } else { "'" };
                break;
            }
            // (A newline ends a bad string before it.)
            i = if t[j] == c { j + 1 } else { j };
            continue;
        }
        if url_function(t, i) {
            let mut j = i + 4;
            while j < n && matches!(t[j], 0x20 | 0x09 | 0x0a | 0x0c | 0x0d) {
                j += 1;
            }
            if !matches!(t.get(j), Some(&(QUOTE | APOSTROPHE))) {
                // An unquoted url token (or a bad url): through the next `)`.
                while j < n && t[j] != ch(')') {
                    j += if t[j] == BACKSLASH { 2 } else { 1 };
                }
                if j >= n {
                    tail = ")";
                    break;
                }
                i = j + 1;
                continue;
            }
        }
        if open.is_empty()
            && (starts_with(t, i, "<!--") || starts_with(t, i, "-->"))
            && blank(start, i)
        {
            // CDO and CDC tokens are ignored at the top level.
            i += if c == ch('<') { 4 } else { 3 };
            start = i;
            continue;
        }
        match char::from(c as u8) {
            '{' => open.push(ch('}')),
            '(' => open.push(ch(')')),
            '[' => open.push(ch(']')),
            // (A closer that ends no open block is an ordinary token.)
            '}' | ')' | ']' if open.last() == Some(&c) => {
                open.pop();
                if c == ch('}') && open.is_empty() {
                    out.push(pending(start, i + 1).to_vec());
                    start = i + 1;
                }
            }
            ';' if open.is_empty() && pending(start, i).first() == Some(&ch('@')) => {
                out.push(pending(start, i + 1).to_vec());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let rest = pending(start, n);
    if !rest.is_empty() || !tail.is_empty() {
        let at = rest.first() == Some(&ch('@'));
        if at || open.first() == Some(&ch('}')) {
            let mut r = t[start..].to_vec();
            r.extend(tail.encode_utf16());
            r.extend(open.iter().rev());
            let mut r = trim_js(&r).to_vec();
            if at && !matches!(r.last(), Some(&c) if c == ch('}') || c == ch(';')) {
                r.push(ch(';'));
            }
            out.push(r);
        } else if whole && !out.is_empty() {
            out.push(rest.to_vec());
        }
    }
    out
}

/// The end of a qualified rule's prelude (its `{`), past strings, comments
/// and () and [] blocks.
fn block_start(t: &[u16]) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = 0;
    while i < t.len() {
        let c = t[i];
        if c == ch('{') && depth == 0 {
            return Some(i);
        }
        if c == ch('(') || c == ch('[') {
            depth += 1;
        } else if c == ch(')') || c == ch(']') {
            depth = depth.saturating_sub(1);
        } else if c == BACKSLASH {
            i += 1;
        } else if c == QUOTE || c == APOSTROPHE {
            i += 1;
            while i < t.len() && t[i] != c {
                i += if t[i] == BACKSLASH { 2 } else { 1 };
            }
        } else if c == SLASH && t.get(i + 1) == Some(&STAR) {
            i = comment_end(t, i + 2)? - 1;
        }
        i += 1;
    }
    None
}

/// `N.cssSplitRules(text, whole)`: see [`split_rules`].
pub(crate) fn n_css_split_rules(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let text = vm.to_string(&c.arg(0))?;
    let rules = split_rules(text.units(), c.arg(1).to_boolean())
        .into_iter()
        .map(|r| Value::String(JsStr::from_vec(r)))
        .collect();
    Ok(Value::Object(vm.new_array(rules)))
}

/// `N.cssBlockStart(text)`: see [`block_start`]; -1 for none.
pub(crate) fn n_css_block_start(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let text = vm.to_string(&c.arg(0))?;
    Ok(Value::Number(
        block_start(text.units()).map_or(-1.0, |i| i as f64),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(s: &str, whole: bool) -> Vec<String> {
        let t: Vec<u16> = s.encode_utf16().collect();
        split_rules(&t, whole)
            .iter()
            .map(|r| String::from_utf16_lossy(r))
            .collect()
    }

    #[test]
    fn rules_are_split() {
        assert_eq!(
            split(
                "@charset \"x\"; /* } */ a{b:c} <!-- @media (x) { d { e: \"}\" } } --> f , g{}",
                false
            ),
            [
                "@charset \"x\";",
                "a{b:c}",
                "@media (x) { d { e: \"}\" } }",
                "f , g{}"
            ]
        );
        // Urls hold anything; `curl(` is another function.
        assert_eq!(
            split("a{b:URL( x}y;'z )}c{d:curl('}')}", false),
            ["a{b:URL( x}y;'z )}", "c{d:curl('}')}"]
        );
        // Escapes, bad strings, closers of nothing.
        assert_eq!(
            split("a\\{b{c:d}\ne{f:'x\n;}g)h{}", false),
            ["a\\{b{c:d}", "e{f:'x\n;}", "g)h{}"]
        );
    }

    #[test]
    fn the_end_of_the_text_closes_what_is_open() {
        assert_eq!(
            split("@media x { a { b: c", false),
            ["@media x { a { b: c}}"]
        );
        assert_eq!(split("a { b: url(x", false), ["a { b: url(x)}"]);
        assert_eq!(split("a { b: 'x", false), ["a { b: 'x'}"]);
        assert_eq!(split("a { /* x", false), ["a { /* x*/}"]);
        assert_eq!(split("@import 'x'", false), ["@import 'x';"]);
        assert_eq!(split("a{} b", false), ["a{}"]);
        assert_eq!(split("a{} b", true), ["a{}", "b"]);
        assert_eq!(split("b", true), Vec::<String>::new());
        assert_eq!(split("  ", true), Vec::<String>::new());
        assert_eq!(split("a{b:c\\", false), ["a{b:c\\}"]);
    }

    #[test]
    fn blocks_start_after_the_prelude() {
        let at = |s: &str| block_start(&s.encode_utf16().collect::<Vec<_>>());
        assert_eq!(at("a[b=\"{\"] /*{*/ {}"), Some(15));
        assert_eq!(at(":is({) \\{ {"), Some(10));
        assert_eq!(at("a /* {"), None);
        assert_eq!(at("a"), None);
    }
}
