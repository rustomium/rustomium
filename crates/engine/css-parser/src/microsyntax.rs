//! `<an+b>` and `<urange>` microsyntaxes.
//!
//! <https://www.w3.org/TR/css-syntax-3/#anb-microsyntax>
//! <https://www.w3.org/TR/css-syntax-3/#urange>

use crate::parser::ComponentValue;
use crate::tokenizer::{Numeric, Token};

fn clamp_i32(v: f64) -> i32 {
    v.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

/// `digits` → integer (saturating), `None` if empty or not all ASCII digits.
fn parse_digits(s: &str) -> Option<i32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(clamp_i32(s.parse::<f64>().ok()?))
}

/// Parses `<an+b>` from component values (surrounding whitespace allowed)
/// and returns `(A, B)`.
///
/// <https://www.w3.org/TR/css-syntax-3/#the-anb-type>
pub fn parse_an_plus_b(values: &[ComponentValue]) -> Option<(i32, i32)> {
    let mut start = 0;
    let mut end = values.len();
    while start < end && values[start].is_whitespace() {
        start += 1;
    }
    while end > start && values[end - 1].is_whitespace() {
        end -= 1;
    }
    let v = &values[start..end];
    let tok = |i: usize| v.get(i).and_then(ComponentValue::token);
    let is_int = |n: &Numeric| n.is_integer;

    // Index of the next non-whitespace item at or after `i`.
    let next_non_ws = |mut i: usize| {
        while v.get(i).is_some_and(ComponentValue::is_whitespace) {
            i += 1;
        }
        i
    };

    // Parses an optional trailing ` <signed-integer>` or ` ['+'|'-'] <signless-integer>`
    // starting at `i`; returns B, or None if invalid.
    let tail_b = |i: usize| -> Option<i32> {
        let i = next_non_ws(i);
        if i >= v.len() {
            return Some(0);
        }
        match tok(i)? {
            Token::Number(n) if is_int(n) && n.has_sign => {
                (next_non_ws(i + 1) >= v.len()).then(|| clamp_i32(n.value))
            }
            Token::Delim(c @ ('+' | '-')) => {
                let j = next_non_ws(i + 1);
                match tok(j)? {
                    Token::Number(n)
                        if is_int(n) && !n.has_sign && next_non_ws(j + 1) >= v.len() =>
                    {
                        let b = clamp_i32(n.value);
                        Some(if *c == '-' { b.saturating_neg() } else { b })
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    };

    // Parses an optional signless integer for the `n-` forms.
    let tail_signless = |i: usize| -> Option<i32> {
        let j = next_non_ws(i);
        match tok(j)? {
            Token::Number(n) if is_int(n) && !n.has_sign && next_non_ws(j + 1) >= v.len() => {
                Some(clamp_i32(n.value).saturating_neg())
            }
            _ => None,
        }
    };

    // Handles an identifier-ish "n…" form given A and the rest of the name after "n".
    let ident_form = |a: i32, rest: &str, i: usize| -> Option<(i32, i32)> {
        if rest.is_empty() {
            return Some((a, tail_b(i + 1)?));
        }
        if rest == "-" {
            return Some((a, tail_signless(i + 1)?));
        }
        let digits = rest.strip_prefix('-')?;
        let b = parse_digits(digits)?;
        (next_non_ws(i + 1) >= v.len()).then_some((a, b.saturating_neg()))
    };

    match tok(0)? {
        Token::Ident(s) if s.eq_ignore_ascii_case("odd") && v.len() == 1 => Some((2, 1)),
        Token::Ident(s) if s.eq_ignore_ascii_case("even") && v.len() == 1 => Some((2, 0)),
        Token::Number(n) if is_int(n) && v.len() == 1 => Some((0, clamp_i32(n.value))),
        Token::Dimension(n, unit) if is_int(n) => {
            let lower = unit.to_ascii_lowercase();
            let rest = lower.strip_prefix('n')?;
            ident_form(clamp_i32(n.value), rest, 0)
        }
        Token::Ident(s) => {
            let lower = s.to_ascii_lowercase();
            if let Some(rest) = lower.strip_prefix("-n") {
                ident_form(-1, rest, 0)
            } else if let Some(rest) = lower.strip_prefix('n') {
                ident_form(1, rest, 0)
            } else {
                None
            }
        }
        Token::Delim('+') => {
            // '+' must be immediately followed by an n-ident.
            let Some(Token::Ident(s)) = tok(1) else {
                return None;
            };
            let lower = s.to_ascii_lowercase();
            let rest = lower.strip_prefix('n')?;
            ident_form(1, rest, 1)
        }
        _ => None,
    }
}

/// Parses `<urange>` (e.g. `U+0025-00FF`, `u+4??`) and returns the
/// inclusive range of code points.
///
/// <https://www.w3.org/TR/css-syntax-3/#urange-syntax>
pub fn parse_urange(values: &[ComponentValue]) -> Option<(u32, u32)> {
    let mut text = String::new();
    let mut iter = values.iter().peekable();
    // Leading/trailing whitespace is allowed, inner whitespace is not.
    while iter.peek().is_some_and(|v| v.is_whitespace()) {
        iter.next();
    }
    let first = iter.next()?;
    if !first.is_ident("u") {
        // `u+abc` tokenizes as the ident `u` then `+abc`…; `U+0-7F` may
        // also start with an ident such as `u` only.
        return None;
    }
    let mut trailing_ws = false;
    for v in iter {
        if v.is_whitespace() {
            trailing_ws = true;
            continue;
        }
        if trailing_ws {
            return None;
        }
        match v.token()? {
            Token::Delim(c) => text.push(*c),
            Token::Ident(s) => text.push_str(s),
            Token::Number(n) => text.push_str(&n.repr),
            Token::Dimension(n, unit) => {
                text.push_str(&n.repr);
                text.push_str(unit);
            }
            _ => return None,
        }
    }
    let rest = text.strip_prefix('+')?;
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() && i < 6 && bytes[i].is_ascii_hexdigit() {
        i += 1;
    }
    let hex = &rest[..i];
    let mut q = 0;
    while i + q < bytes.len() && hex.len() + q < 6 && bytes[i + q] == b'?' {
        q += 1;
    }
    if hex.is_empty() && q == 0 {
        return None;
    }
    let (start, end) = if q > 0 {
        if i + q != bytes.len() {
            return None;
        }
        let lo = u32::from_str_radix(&format!("{hex}{}", "0".repeat(q)), 16).ok()?;
        let hi = u32::from_str_radix(&format!("{hex}{}", "F".repeat(q)), 16).ok()?;
        (lo, hi)
    } else {
        let start = u32::from_str_radix(hex, 16).ok()?;
        if i == bytes.len() {
            (start, start)
        } else {
            let end_hex = rest[i..].strip_prefix('-')?;
            if end_hex.is_empty()
                || end_hex.len() > 6
                || !end_hex.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return None;
            }
            (start, u32::from_str_radix(end_hex, 16).ok()?)
        }
    };
    (end <= 0x10FFFF && start <= end).then_some((start, end))
}
