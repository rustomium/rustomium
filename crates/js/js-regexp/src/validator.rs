//! Regular expression pattern syntax validation.
//!
//! Implements the grammar of [§22.2.1](https://tc39.es/ecma262/#sec-patterns)
//! with its early errors ([§22.2.1.1](https://tc39.es/ecma262/#sec-patterns-static-semantics-early-errors))
//! and, for patterns without `u`/`v`, the web-compatibility grammar of
//! [§B.1.2](https://tc39.es/ecma262/#sec-regular-expressions-patterns).
//!
//! Non-Unicode patterns are processed as UTF-16 code units, Unicode ones as
//! code points (this matters for e.g. ranges of astral characters).

use crate::property_names::{
    BINARY_PROPERTIES, GENERAL_CATEGORY_VALUES, SCRIPT_VALUES, STRING_PROPERTIES,
};
use crate::{Flags, RegExpError, unicode};

/// Maximum nesting of groups and classes.
const MAX_DEPTH: u32 = 256;

/// Maximum native stack used by validation (unoptimized builds use a few KiB
/// per nesting level, optimized ones a few hundred bytes).
const MAX_STACK_BYTES: usize = 128 * 1024;

/// The address of a local, used to bound stack use.
#[inline(never)]
fn stack_position() -> usize {
    let probe = 0u8;
    std::hint::black_box(&probe) as *const u8 as usize
}

/// Validates `pattern` (the source text between the slashes, or the string
/// given to `RegExp`) against the RegExp grammar for `flags`.
pub fn validate(pattern: &str, flags: Flags) -> Result<(), RegExpError> {
    let unicode_mode = flags.unicode || flags.unicode_sets;
    let mut units = Vec::with_capacity(pattern.len());
    let mut offs = Vec::with_capacity(pattern.len());
    for (i, c) in pattern.char_indices() {
        let cp = c as u32;
        if !unicode_mode && cp > 0xFFFF {
            let v = cp - 0x10000;
            units.push(0xD800 + (v >> 10));
            units.push(0xDC00 + (v & 0x3FF));
            offs.push(i);
            offs.push(i);
        } else {
            units.push(cp);
            offs.push(i);
        }
    }
    validate_units(units, offs, pattern.len(), flags)
}

/// Validates a pattern already split into characters: UTF-16 code units for
/// non-Unicode patterns, code points (with lone surrogates kept as is) for
/// Unicode ones. `offs[i]` is the offset reported for errors at `units[i]`.
pub(crate) fn validate_units(
    units: Vec<u32>,
    offs: Vec<usize>,
    end_off: usize,
    flags: Flags,
) -> Result<(), RegExpError> {
    let unicode_mode = flags.unicode || flags.unicode_sets;
    let (groups, has_named) = prescan(&units, flags.unicode_sets);
    let mut v = Validator {
        s: units,
        offs,
        end_off,
        pos: 0,
        u: unicode_mode,
        v: flags.unicode_sets,
        n: unicode_mode || has_named,
        group_count: groups,
        names: Vec::new(),
        backrefs: Vec::new(),
        path: Vec::new(),
        next_disjunction: 0,
        depth: 0,
        stack_base: stack_position(),
    };
    v.pattern()
}

/// Counts capturing groups and detects group names
/// ([§22.2.3.1 CountLeftCapturingParensWithin](https://tc39.es/ecma262/#sec-countleftcapturingparenswithin)).
pub(crate) fn prescan(s: &[u32], v_mode: bool) -> (u32, bool) {
    let (mut groups, mut named) = (0u32, false);
    let mut i = 0;
    let mut class_depth = 0u32;
    while i < s.len() {
        let c = s[i];
        if c == '\\' as u32 {
            i += 2;
            continue;
        }
        if class_depth > 0 {
            if c == ']' as u32 {
                class_depth -= 1;
            } else if c == '[' as u32 && v_mode {
                class_depth += 1;
            }
        } else if c == '[' as u32 {
            class_depth = 1;
        } else if c == '(' as u32 {
            if s.get(i + 1) != Some(&('?' as u32)) {
                groups += 1;
            } else if s.get(i + 2) == Some(&('<' as u32))
                && !matches!(s.get(i + 3), Some(&c) if c == '=' as u32 || c == '!' as u32)
            {
                groups += 1;
                named = true;
            }
        }
        i += 1;
    }
    (groups, named)
}

/// End position and digit ranges (`{min}` / `{min,max}`) of a braced quantifier.
type BracedQuantifier = (usize, (usize, usize), Option<(usize, usize)>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClassAtom {
    Char(u32),
    /// A class escape such as `\d` or `\p{L}`.
    Set,
}

#[derive(Debug)]
struct Validator {
    s: Vec<u32>,
    offs: Vec<usize>,
    end_off: usize,
    pos: usize,
    /// `UnicodeMode` (u or v flag).
    u: bool,
    /// `UnicodeSetsMode` (v flag).
    v: bool,
    /// `NamedCaptureGroups`.
    n: bool,
    group_count: u32,
    /// Group names with the (disjunction, alternative) path to them.
    names: Vec<(String, Vec<(u32, u32)>)>,
    backrefs: Vec<(String, usize)>,
    path: Vec<(u32, u32)>,
    next_disjunction: u32,
    depth: u32,
    stack_base: usize,
}

fn ch(c: char) -> u32 {
    c as u32
}

fn is_syntax_char(c: u32) -> bool {
    matches!(
        char::from_u32(c),
        Some('^' | '$' | '\\' | '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|')
    )
}

fn is_hex(c: u32) -> bool {
    char::from_u32(c).is_some_and(|c| c.is_ascii_hexdigit())
}

fn hex_val(c: u32) -> u32 {
    char::from_u32(c).and_then(|c| c.to_digit(16)).unwrap_or(0)
}

fn is_digit(c: u32) -> bool {
    (ch('0')..=ch('9')).contains(&c)
}

fn is_octal(c: u32) -> bool {
    (ch('0')..=ch('7')).contains(&c)
}

fn is_lead(c: u32) -> bool {
    (0xD800..=0xDBFF).contains(&c)
}

fn is_trail(c: u32) -> bool {
    (0xDC00..=0xDFFF).contains(&c)
}

/// `MightBothParticipate` ([§22.2.1.1](https://tc39.es/ecma262/#sec-mightbothparticipate)).
fn might_both_participate(a: &[(u32, u32)], b: &[(u32, u32)]) -> bool {
    for (x, y) in a.iter().zip(b) {
        if x.0 != y.0 {
            return true;
        }
        if x.1 != y.1 {
            return false;
        }
    }
    true
}

impl Validator {
    fn err<T>(&self, msg: impl Into<String>) -> Result<T, RegExpError> {
        let off = self.offs.get(self.pos).copied().unwrap_or(self.end_off);
        Err(RegExpError::new(
            format!("invalid regular expression: {}", msg.into()),
            off,
        ))
    }

    fn peek(&self) -> Option<u32> {
        self.s.get(self.pos).copied()
    }

    fn peek_at(&self, k: usize) -> Option<u32> {
        self.s.get(self.pos + k).copied()
    }

    fn at(&self, c: char) -> bool {
        self.peek() == Some(ch(c))
    }

    fn at_k(&self, k: usize, c: char) -> bool {
        self.peek_at(k) == Some(ch(c))
    }

    fn eat(&mut self, c: char) -> bool {
        if self.at(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn enter(&mut self) -> Result<(), RegExpError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH || stack_position().abs_diff(self.stack_base) > MAX_STACK_BYTES {
            return self.err("too much nesting");
        }
        Ok(())
    }

    fn pattern(&mut self) -> Result<(), RegExpError> {
        self.disjunction()?;
        if self.pos < self.s.len() {
            return if self.at(')') {
                self.err("unmatched ')'")
            } else {
                self.err("unexpected character")
            };
        }
        for (name, off) in &self.backrefs {
            if !self.names.iter().any(|(n, _)| n == name) {
                return Err(RegExpError::new(
                    format!(
                        "invalid regular expression: reference to undefined group name '{name}'"
                    ),
                    *off,
                ));
            }
        }
        Ok(())
    }

    fn disjunction(&mut self) -> Result<(), RegExpError> {
        let id = self.next_disjunction;
        self.next_disjunction += 1;
        let mut alt = 0;
        self.path.push((id, alt));
        self.alternative()?;
        while self.eat('|') {
            alt += 1;
            if let Some(last) = self.path.last_mut() {
                *last = (id, alt);
            }
            self.alternative()?;
        }
        self.path.pop();
        Ok(())
    }

    fn alternative(&mut self) -> Result<(), RegExpError> {
        while let Some(c) = self.peek() {
            if c == ch('|') || c == ch(')') {
                break;
            }
            self.term()?;
        }
        Ok(())
    }

    fn term(&mut self) -> Result<(), RegExpError> {
        match self.peek().and_then(char::from_u32) {
            Some('^' | '$') => {
                self.pos += 1;
                return Ok(());
            }
            Some('\\') if self.at_k(1, 'b') || self.at_k(1, 'B') => {
                self.pos += 2;
                return Ok(());
            }
            Some('(') if self.at_k(1, '?') => {
                let lookahead = self.at_k(2, '=') || self.at_k(2, '!');
                let lookbehind = self.at_k(2, '<') && (self.at_k(3, '=') || self.at_k(3, '!'));
                if lookahead || lookbehind {
                    self.pos += if lookahead { 3 } else { 4 };
                    self.group_body()?;
                    // Annex B: QuantifiableAssertion (lookaheads, non-Unicode only).
                    if lookahead && !self.u {
                        self.quantifier()?;
                    }
                    return Ok(());
                }
            }
            _ => {}
        }
        self.atom()?;
        self.quantifier()
    }

    /// Parses `Disjunction )` after a group opener.
    fn group_body(&mut self) -> Result<(), RegExpError> {
        self.enter()?;
        self.disjunction()?;
        self.depth -= 1;
        if !self.eat(')') {
            return self.err("unterminated group");
        }
        Ok(())
    }

    /// Returns the end position of a braced quantifier starting at `self.pos`
    /// together with its digit ranges.
    fn braced_quantifier(&self) -> Option<BracedQuantifier> {
        let mut i = self.pos;
        if self.s.get(i) != Some(&ch('{')) {
            return None;
        }
        i += 1;
        let a = i;
        while self.s.get(i).is_some_and(|&c| is_digit(c)) {
            i += 1;
        }
        if i == a {
            return None;
        }
        let first = (a, i);
        let mut second = None;
        if self.s.get(i) == Some(&ch(',')) {
            i += 1;
            let b = i;
            while self.s.get(i).is_some_and(|&c| is_digit(c)) {
                i += 1;
            }
            if i > b {
                second = Some((b, i));
            }
        }
        if self.s.get(i) != Some(&ch('}')) {
            return None;
        }
        Some((i + 1, first, second))
    }

    fn cmp_digits(&self, a: (usize, usize), b: (usize, usize)) -> std::cmp::Ordering {
        let trim = |(mut s, e): (usize, usize)| {
            while s + 1 < e && self.s[s] == ch('0') {
                s += 1;
            }
            &self.s[s..e]
        };
        let (x, y) = (trim(a), trim(b));
        x.len().cmp(&y.len()).then_with(|| x.cmp(y))
    }

    fn quantifier(&mut self) -> Result<(), RegExpError> {
        match self.peek().and_then(char::from_u32) {
            Some('*' | '+' | '?') => self.pos += 1,
            Some('{') => match self.braced_quantifier() {
                Some((end, first, second)) => {
                    if let Some(second) = second
                        && self.cmp_digits(first, second) == std::cmp::Ordering::Greater
                    {
                        return self.err("numbers out of order in {} quantifier");
                    }
                    self.pos = end;
                }
                None if self.u => return self.err("incomplete quantifier"),
                None => return Ok(()),
            },
            _ => return Ok(()),
        }
        self.eat('?');
        Ok(())
    }

    fn atom(&mut self) -> Result<(), RegExpError> {
        let Some(c) = self.peek() else {
            return self.err("unexpected end of pattern");
        };
        match char::from_u32(c) {
            Some('.') => self.pos += 1,
            Some('(') => self.group()?,
            Some('\\') => self.atom_escape()?,
            Some('[') => {
                if self.v {
                    self.class_v()?;
                } else {
                    self.class()?;
                }
            }
            Some('*' | '+' | '?') => return self.err("nothing to repeat"),
            Some('{') => {
                if self.u {
                    return self.err("lone quantifier brackets");
                }
                // Annex B: InvalidBracedQuantifier is an error; a lone `{` is a literal.
                if self.braced_quantifier().is_some() {
                    return self.err("nothing to repeat");
                }
                self.pos += 1;
            }
            Some('}' | ']') => {
                if self.u {
                    return self.err("lone quantifier brackets or unmatched ']'");
                }
                self.pos += 1;
            }
            _ => self.pos += 1,
        }
        Ok(())
    }

    fn group(&mut self) -> Result<(), RegExpError> {
        self.pos += 1; // (
        if self.eat('?') {
            match self.peek().and_then(char::from_u32) {
                Some(':') => self.pos += 1,
                Some('<') => {
                    self.pos += 1;
                    let name = self.group_name()?;
                    if self
                        .names
                        .iter()
                        .any(|(n, other)| *n == name && might_both_participate(other, &self.path))
                    {
                        return self.err(format!("duplicate capture group name '{name}'"));
                    }
                    self.names.push((name, self.path.clone()));
                }
                Some('i' | 'm' | 's' | '-') => self.modifiers()?,
                _ => return self.err("invalid group"),
            }
        }
        self.group_body()
    }

    /// `(?ims-ims:` ([§22.2.1.1](https://tc39.es/ecma262/#sec-patterns-static-semantics-early-errors)).
    fn modifiers(&mut self) -> Result<(), RegExpError> {
        let mut seen = [false; 3];
        let mut add_empty = true;
        let mut remove_empty = true;
        let mut removing = false;
        loop {
            let Some(c) = self.peek().and_then(char::from_u32) else {
                return self.err("invalid group");
            };
            let idx = match c {
                'i' => 0,
                'm' => 1,
                's' => 2,
                '-' if !removing => {
                    removing = true;
                    self.pos += 1;
                    continue;
                }
                ':' => break,
                _ => return self.err("invalid regular expression modifiers"),
            };
            if seen[idx] {
                return self.err("repeated flag in regular expression modifiers");
            }
            seen[idx] = true;
            if removing {
                remove_empty = false;
            } else {
                add_empty = false;
            }
            self.pos += 1;
        }
        if removing && add_empty && remove_empty {
            return self.err("empty regular expression modifiers");
        }
        self.pos += 1; // :
        Ok(())
    }

    /// `RegExpUnicodeEscapeSequence[+UnicodeMode]` after `\u`; returns the code point.
    fn unicode_escape_u(&mut self) -> Option<u32> {
        let start = self.pos;
        if self.eat('{') {
            let mut v: u32 = 0;
            let mut n = 0;
            while let Some(c) = self.peek().filter(|&c| is_hex(c)) {
                v = v.saturating_mul(16).saturating_add(hex_val(c));
                n += 1;
                self.pos += 1;
            }
            if n == 0 || v > 0x10FFFF || !self.eat('}') {
                self.pos = start;
                return None;
            }
            return Some(v);
        }
        let v = self.hex4()?;
        if is_lead(v) && self.at('\\') && self.at_k(1, 'u') {
            let save = self.pos;
            self.pos += 2;
            match self.hex4() {
                Some(t) if is_trail(t) => {
                    return Some(0x10000 + ((v - 0xD800) << 10) + (t - 0xDC00));
                }
                _ => self.pos = save,
            }
        }
        Some(v)
    }

    fn hex4(&mut self) -> Option<u32> {
        let mut v = 0;
        for k in 0..4 {
            let c = self.peek_at(k).filter(|&c| is_hex(c))?;
            v = v * 16 + hex_val(c);
        }
        self.pos += 4;
        Some(v)
    }

    /// `GroupName` after `<`, through `>`.
    fn group_name(&mut self) -> Result<String, RegExpError> {
        let mut name = String::new();
        loop {
            let Some(c) = self.peek() else {
                return self.err("invalid capture group name");
            };
            if c == ch('>') {
                break;
            }
            let cp = if c == ch('\\') {
                self.pos += 1;
                if !self.eat('u') {
                    return self.err("invalid capture group name");
                }
                match self.unicode_escape_u() {
                    Some(cp) => cp,
                    None => return self.err("invalid Unicode escape in capture group name"),
                }
            } else {
                self.pos += 1;
                if is_lead(c)
                    && let Some(t) = self.peek().filter(|&t| is_trail(t))
                {
                    self.pos += 1;
                    0x10000 + ((c - 0xD800) << 10) + (t - 0xDC00)
                } else {
                    c
                }
            };
            let ok = char::from_u32(cp).is_some_and(|c| {
                if name.is_empty() {
                    unicode::is_identifier_start(c)
                } else {
                    unicode::is_identifier_part(c)
                }
            });
            if !ok {
                return self.err("invalid capture group name");
            }
            name.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
        }
        if name.is_empty() {
            return self.err("invalid capture group name");
        }
        self.pos += 1; // >
        Ok(name)
    }

    /// Consumes an Annex B `LegacyOctalEscapeSequence` starting at a digit 0-7.
    fn legacy_octal(&mut self) -> u32 {
        let d1 = self.peek().unwrap_or(0) - ch('0');
        self.pos += 1;
        let mut v = d1;
        if let Some(d2) = self.peek().filter(|&c| is_octal(c)) {
            self.pos += 1;
            v = v * 8 + (d2 - ch('0'));
            if d1 <= 3
                && let Some(d3) = self.peek().filter(|&c| is_octal(c))
            {
                self.pos += 1;
                v = v * 8 + (d3 - ch('0'));
            }
        }
        v
    }

    fn atom_escape(&mut self) -> Result<(), RegExpError> {
        self.pos += 1; // backslash
        let Some(c) = self.peek() else {
            return self.err("\\ at end of pattern");
        };
        match char::from_u32(c) {
            Some('1'..='9') => {
                let start = self.pos;
                let mut v: u32 = 0;
                while let Some(d) = self.peek().filter(|&d| is_digit(d)) {
                    v = v.saturating_mul(10).saturating_add(d - ch('0'));
                    self.pos += 1;
                }
                if v > self.group_count {
                    if self.u {
                        self.pos = start;
                        return self.err("invalid escape (back reference to a missing group)");
                    }
                    // Annex B: reinterpret as a legacy octal or identity escape.
                    self.pos = start;
                    if c >= ch('8') {
                        self.pos += 1;
                    } else {
                        self.legacy_octal();
                    }
                }
            }
            Some('0') => {
                if self.peek_at(1).is_some_and(is_digit) {
                    if self.u {
                        return self.err("invalid decimal escape");
                    }
                    self.legacy_octal();
                } else {
                    self.pos += 1;
                }
            }
            Some('k') if self.n => {
                self.pos += 1;
                if !self.eat('<') {
                    return self.err("invalid named reference");
                }
                let off = self.offs.get(self.pos).copied().unwrap_or(self.end_off);
                let name = self.group_name()?;
                self.backrefs.push((name, off));
            }
            Some('d' | 'D' | 's' | 'S' | 'w' | 'W') => self.pos += 1,
            Some('p' | 'P') if self.u => {
                self.property_escape()?;
            }
            _ => {
                self.character_escape(false)?;
            }
        }
        Ok(())
    }

    /// `CharacterEscape` (positioned after the backslash). Returns the
    /// character value. For the Annex B `\c` fallback, the backslash itself
    /// is the value and `c` is left unconsumed.
    fn character_escape(&mut self, in_class: bool) -> Result<u32, RegExpError> {
        let Some(c) = self.peek() else {
            return self.err("\\ at end of pattern");
        };
        let v = match char::from_u32(c) {
            Some('f') => 0x0C,
            Some('n') => 0x0A,
            Some('r') => 0x0D,
            Some('t') => 0x09,
            Some('v') => 0x0B,
            Some('c') => {
                let next = self.peek_at(1);
                if let Some(l) =
                    next.filter(|&l| char::from_u32(l).is_some_and(|l| l.is_ascii_alphabetic()))
                {
                    self.pos += 2;
                    return Ok(l % 32);
                }
                if in_class && !self.u && next.is_some_and(|l| is_digit(l) || l == ch('_')) {
                    // Annex B ClassControlLetter.
                    self.pos += 2;
                    return Ok(next.unwrap_or(0) % 32);
                }
                if self.u {
                    return self.err("invalid unicode escape");
                }
                // Annex B: `\` [lookahead = c] is a literal backslash.
                return Ok(ch('\\'));
            }
            Some('0') if !self.peek_at(1).is_some_and(is_digit) => 0,
            Some('x') => {
                if let (Some(a), Some(b)) = (self.peek_at(1), self.peek_at(2))
                    && is_hex(a)
                    && is_hex(b)
                {
                    self.pos += 3;
                    return Ok(hex_val(a) * 16 + hex_val(b));
                }
                if self.u {
                    return self.err("invalid escape");
                }
                ch('x')
            }
            Some('u') => {
                self.pos += 1;
                if self.u {
                    return match self.unicode_escape_u() {
                        Some(v) => Ok(v),
                        None => self.err("invalid Unicode escape"),
                    };
                }
                if let Some(v) = self.hex4() {
                    return Ok(v);
                }
                return Ok(ch('u'));
            }
            _ => {
                if self.u {
                    if !(is_syntax_char(c) || c == ch('/') || (in_class && c == ch('-'))) {
                        return self.err("invalid escape");
                    }
                } else if self.n && c == ch('k') {
                    return self.err("invalid named reference");
                }
                c
            }
        };
        self.pos += 1;
        Ok(v)
    }

    /// `\p{…}` / `\P{…}` ([§22.2.2.9](https://tc39.es/ecma262/#sec-compiletocharset)).
    /// Returns whether it is a property of strings.
    fn property_escape(&mut self) -> Result<bool, RegExpError> {
        let negated = self.at('P');
        self.pos += 1;
        if !self.eat('{') {
            return self.err("invalid property name");
        }
        let read = |this: &mut Self| {
            let mut s = String::new();
            while let Some(c) = this
                .peek()
                .and_then(char::from_u32)
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            {
                s.push(c);
                this.pos += 1;
            }
            s
        };
        let name = read(self);
        let value = if self.eat('=') {
            Some(read(self))
        } else {
            None
        };
        if !self.eat('}') {
            return self.err("invalid property name");
        }
        let has = |t: &[&str], n: &str| t.binary_search(&n).is_ok();
        match value {
            Some(value) => {
                let ok = match name.as_str() {
                    "General_Category" | "gc" => has(GENERAL_CATEGORY_VALUES, &value),
                    "Script" | "sc" | "Script_Extensions" | "scx" => has(SCRIPT_VALUES, &value),
                    _ => false,
                };
                if !ok {
                    return self.err("invalid property name");
                }
                Ok(false)
            }
            None => {
                if has(GENERAL_CATEGORY_VALUES, &name) || has(BINARY_PROPERTIES, &name) {
                    Ok(false)
                } else if self.v && STRING_PROPERTIES.contains(&name.as_str()) {
                    if negated {
                        return self.err("negated property of strings");
                    }
                    Ok(true)
                } else {
                    self.err("invalid property name")
                }
            }
        }
    }

    // ----- Character classes without `v` -----

    fn class(&mut self) -> Result<(), RegExpError> {
        self.enter()?;
        self.pos += 1; // [
        self.eat('^');
        loop {
            match self.peek() {
                None => return self.err("unterminated character class"),
                Some(c) if c == ch(']') => {
                    self.pos += 1;
                    break;
                }
                _ => {}
            }
            let a = self.class_atom()?;
            if self.at('-') && self.peek_at(1).is_some_and(|c| c != ch(']')) {
                self.pos += 1;
                let b = self.class_atom()?;
                match (a, b) {
                    (ClassAtom::Char(x), ClassAtom::Char(y)) => {
                        if x > y {
                            return self.err("range out of order in character class");
                        }
                    }
                    _ if self.u => return self.err("invalid character class range"),
                    _ => {}
                }
            }
        }
        self.depth -= 1;
        Ok(())
    }

    fn class_atom(&mut self) -> Result<ClassAtom, RegExpError> {
        let Some(c) = self.peek() else {
            return self.err("unterminated character class");
        };
        if c != ch('\\') {
            self.pos += 1;
            return Ok(ClassAtom::Char(c));
        }
        self.pos += 1;
        let Some(e) = self.peek() else {
            return self.err("\\ at end of pattern");
        };
        match char::from_u32(e) {
            Some('b') => {
                self.pos += 1;
                Ok(ClassAtom::Char(8))
            }
            Some('-') if self.u => {
                self.pos += 1;
                Ok(ClassAtom::Char(e))
            }
            Some('d' | 'D' | 's' | 'S' | 'w' | 'W') => {
                self.pos += 1;
                Ok(ClassAtom::Set)
            }
            Some('p' | 'P') if self.u => {
                self.property_escape()?;
                Ok(ClassAtom::Set)
            }
            Some('0'..='9') if e != ch('0') || self.peek_at(1).is_some_and(is_digit) => {
                if self.u {
                    return self.err("invalid class escape");
                }
                if e >= ch('8') {
                    self.pos += 1;
                    Ok(ClassAtom::Char(e))
                } else {
                    Ok(ClassAtom::Char(self.legacy_octal()))
                }
            }
            Some('k') if self.u => self.err("invalid escape"),
            _ => Ok(ClassAtom::Char(self.character_escape(true)?)),
        }
    }

    // ----- Character classes with `v` (UnicodeSets) -----

    /// `[` ClassContents `]` in v-mode; returns `MayContainStrings`.
    fn class_v(&mut self) -> Result<bool, RegExpError> {
        self.enter()?;
        self.pos += 1; // [
        let negated = self.eat('^');
        let strings = self.class_set_expression()?;
        if !self.eat(']') {
            return self.err("unterminated character class");
        }
        if negated && strings {
            return self.err("negated character class may contain strings");
        }
        self.depth -= 1;
        Ok(!negated && strings)
    }

    fn at_double(&self, c: char) -> bool {
        self.at(c) && self.at_k(1, c)
    }

    fn class_set_expression(&mut self) -> Result<bool, RegExpError> {
        if self.at(']') {
            return Ok(false);
        }
        let (first_strings, first_is_range) = self.class_set_range_or_operand()?;
        if self.at_double('&') {
            if first_is_range {
                return self.err("invalid set operation in character class");
            }
            let mut all = first_strings;
            while self.at_double('&') {
                self.pos += 2;
                if self.at('&') {
                    return self.err("invalid character in character class");
                }
                let s = self.class_set_operand()?.0;
                all &= s;
            }
            if !self.at(']') {
                return self.err("invalid set operation in character class");
            }
            return Ok(all);
        }
        if self.at_double('-') {
            if first_is_range {
                return self.err("invalid set operation in character class");
            }
            while self.at_double('-') {
                self.pos += 2;
                self.class_set_operand()?;
            }
            if !self.at(']') {
                return self.err("invalid set operation in character class");
            }
            return Ok(first_strings);
        }
        let mut any = first_strings;
        while !self.at(']') {
            if self.peek().is_none() {
                return self.err("unterminated character class");
            }
            if self.at_double('&') || self.at_double('-') {
                return self.err("invalid set operation in character class");
            }
            any |= self.class_set_range_or_operand()?.0;
        }
        Ok(any)
    }

    /// Returns (MayContainStrings, is a range).
    fn class_set_range_or_operand(&mut self) -> Result<(bool, bool), RegExpError> {
        let (strings, single) = self.class_set_operand()?;
        if let Some(a) = single
            && self.at('-')
            && !self.at_k(1, '-')
        {
            self.pos += 1;
            let (_, b) = self.class_set_operand()?;
            let Some(b) = b else {
                return self.err("invalid character class range");
            };
            if a > b {
                return self.err("range out of order in character class");
            }
            return Ok((false, true));
        }
        Ok((strings, false))
    }

    /// `ClassSetOperand`; returns (MayContainStrings, the character if it is a single `ClassSetCharacter`).
    fn class_set_operand(&mut self) -> Result<(bool, Option<u32>), RegExpError> {
        let Some(c) = self.peek() else {
            return self.err("unterminated character class");
        };
        if c == ch('[') {
            return Ok((self.class_v()?, None));
        }
        if c == ch('\\') {
            match self.peek_at(1).and_then(char::from_u32) {
                Some('q') => {
                    self.pos += 2;
                    if !self.eat('{') {
                        return self.err("invalid escape");
                    }
                    return Ok((self.class_string_disjunction()?, None));
                }
                Some('d' | 'D' | 's' | 'S' | 'w' | 'W') => {
                    self.pos += 2;
                    return Ok((false, None));
                }
                Some('p' | 'P') => {
                    self.pos += 1;
                    return Ok((self.property_escape()?, None));
                }
                _ => {}
            }
        }
        Ok((false, Some(self.class_set_character()?)))
    }

    /// `ClassSetCharacter`.
    fn class_set_character(&mut self) -> Result<u32, RegExpError> {
        let Some(c) = self.peek() else {
            return self.err("unterminated character class");
        };
        if c == ch('\\') {
            self.pos += 1;
            let Some(e) = self.peek() else {
                return self.err("\\ at end of pattern");
            };
            if e == ch('b') {
                self.pos += 1;
                return Ok(8);
            }
            if "&-!#%,:;<=>@`~".chars().any(|p| ch(p) == e) {
                self.pos += 1;
                return Ok(e);
            }
            return self.character_escape(true);
        }
        if "()[]{}/-\\|".chars().any(|p| ch(p) == c) {
            return self.err("invalid character in character class");
        }
        if "&!#$%*+,.:;<=>?@^`~".chars().any(|p| ch(p) == c) && self.peek_at(1) == Some(c) {
            return self.err("invalid set operation in character class");
        }
        self.pos += 1;
        Ok(c)
    }

    /// `\q{…}` after the `{`; returns whether some alternative is not a single character.
    fn class_string_disjunction(&mut self) -> Result<bool, RegExpError> {
        let mut strings = false;
        let mut len = 0;
        loop {
            match self.peek() {
                None => return self.err("unterminated class string disjunction"),
                Some(c) if c == ch('}') => {
                    self.pos += 1;
                    if len != 1 {
                        strings = true;
                    }
                    return Ok(strings);
                }
                Some(c) if c == ch('|') => {
                    self.pos += 1;
                    if len != 1 {
                        strings = true;
                    }
                    len = 0;
                }
                Some(_) => {
                    self.class_set_character()?;
                    len += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(p: &str, f: &str) -> bool {
        validate(p, Flags::parse(f).unwrap()).is_ok()
    }

    #[test]
    fn basics() {
        assert!(ok("a|b*c+?", ""));
        assert!(!ok("*", ""));
        assert!(!ok("a**", ""));
        assert!(ok("a{2,3}", ""));
        assert!(!ok("a{3,2}", ""));
        assert!(ok("{", ""));
        assert!(!ok("{", "u"));
        assert!(!ok("{1}", ""));
        assert!(ok("]", ""));
        assert!(!ok("]", "u"));
        assert!(!ok("(", ""));
        assert!(!ok(")", ""));
    }

    #[test]
    fn escapes() {
        assert!(ok("\\1", ""));
        assert!(!ok("\\1", "u"));
        assert!(ok("(a)\\1", "u"));
        assert!(ok("\\c", ""));
        assert!(!ok("\\c", "u"));
        assert!(ok("\\u{1F600}", "u"));
        assert!(ok("\\u{1F600}", ""));
        assert!(!ok("\\u{110000}", "u"));
        assert!(!ok("\\a", "u"));
        assert!(ok("\\a", ""));
        assert!(ok("\\k", ""));
        assert!(!ok("\\k", "u"));
        assert!(!ok("(?<a>x)\\k", ""));
        assert!(ok("(?<a>x)\\k<a>", ""));
        assert!(!ok("(?<a>x)\\k<b>", ""));
    }

    #[test]
    fn groups() {
        assert!(!ok("(?<a>x)(?<a>y)", ""));
        assert!(ok("(?<a>x)|(?<a>y)", ""));
        assert!(!ok("(?<a>x)|(?<a>y)(?<a>z)", ""));
        assert!(ok("(?<\\u{1d4d1}>.)", ""));
        assert!(ok("(?i:a)(?-m:b)(?s-i:c)", ""));
        assert!(!ok("(?-:a)", ""));
        assert!(!ok("(?ii:a)", ""));
        assert!(!ok("(?i-i:a)", ""));
        assert!(ok("(?=a)*", ""));
        assert!(!ok("(?=a)*", "u"));
        assert!(!ok("(?<=a)*", ""));
    }

    #[test]
    fn classes() {
        assert!(ok("[a-z]", ""));
        assert!(!ok("[z-a]", ""));
        assert!(ok("[\\d-z]", ""));
        assert!(!ok("[\\d-z]", "u"));
        assert!(!ok("[😀-😂]", ""));
        assert!(ok("[😀-😂]", "u"));
        assert!(ok("\\p{Script=Greek}\\P{L}", "u"));
        assert!(!ok("\\p{Foo}", "u"));
        assert!(ok("\\p{Foo}", ""));
        assert!(ok("[\\p{RGI_Emoji}--\\q{x}]", "v"));
        assert!(!ok("[^\\p{RGI_Emoji}]", "v"));
        assert!(!ok("\\p{RGI_Emoji}", "u"));
        assert!(ok("[[a-z]&&[aeiou]]", "v"));
        assert!(!ok("[a-z&&b]", "v"));
        assert!(!ok("[a&&&b]", "v"));
        assert!(!ok("[(]", "v"));
        assert!(!ok("[a--]", "v"));
        assert!(!ok("[^\\q{ab}]", "v"));
        assert!(ok("[^\\q{a|b}]", "v"));
    }

    #[test]
    fn flags() {
        assert!(Flags::parse("dgimsuy").is_ok());
        assert!(Flags::parse("gg").is_err());
        assert!(Flags::parse("uv").is_err());
        assert!(Flags::parse("x").is_err());
    }
}
