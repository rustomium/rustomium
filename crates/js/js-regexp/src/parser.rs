//! Builds the matcher's syntax tree from an already validated pattern
//! ([§22.2.1](https://tc39.es/ecma262/#sec-patterns), Annex B
//! [§B.1.2](https://tc39.es/ecma262/#sec-regular-expressions-patterns)).
//!
//! Character sets are resolved here (`CompileToCharSet`, §22.2.2.9), as are
//! the flags in effect at each node (modifiers `(?ims-ims:…)`, §22.2.2.2).
//! Groups are parsed with an explicit stack, so nesting depth costs no
//! native stack; v-mode nested classes recurse but are bounded.

use std::collections::BTreeSet;

use crate::charset::{
    self, CharSet, MAX_CP, MAX_CU, Property, close_over_case, fold_fixpoints, fold_set, simple_fold,
};
use crate::{Flags, RegExpError};

/// Maximum nesting of v-mode character classes (the validator allows 256
/// nested groups and classes in total).
const MAX_CLASS_DEPTH: u32 = 300;

/// The syntax tree of a pattern.
#[derive(Debug, Clone)]
pub(crate) enum Node {
    Empty,
    /// A literal character (`ic`: compare canonicalized).
    Char {
        c: u32,
        ic: bool,
    },
    /// A character set (`CharacterSetMatcher`); `invert` for non-v `[^…]`.
    Class {
        set: CharSet,
        invert: bool,
        ic: bool,
    },
    /// `.`; `all` when dotAll is in effect.
    Dot {
        all: bool,
    },
    /// `^`.
    Bol {
        multiline: bool,
    },
    /// `$`.
    Eol {
        multiline: bool,
    },
    /// `\b` (`negate` for `\B`); `uic` when Unicode + ignoreCase.
    WordBoundary {
        negate: bool,
        uic: bool,
    },
    /// Numbered backreference (several indices for a duplicated name).
    BackRef {
        groups: Vec<usize>,
        ic: bool,
    },
    /// `\k<name>` (resolved by the compiler).
    NamedRef {
        name: Vec<u32>,
        ic: bool,
    },
    Group {
        index: usize,
        body: Box<Node>,
    },
    Look {
        behind: bool,
        negate: bool,
        body: Box<Node>,
    },
    Repeat {
        body: Box<Node>,
        min: u64,
        max: Option<u64>,
        greedy: bool,
        /// Capture groups inside the body: `cap_lo..cap_hi` (1-based).
        cap_lo: usize,
        cap_hi: usize,
    },
    /// Strings of two or more characters from a v-mode class, tried
    /// longest first.
    Strings {
        strings: Vec<Vec<u32>>,
        ic: bool,
    },
    Seq(Vec<Node>),
    Alt(Vec<Node>),
}

/// The parsed pattern.
#[derive(Debug)]
pub(crate) struct Parsed {
    pub(crate) node: Node,
    pub(crate) group_count: usize,
    /// Group names (as code points) with their capture index, in order.
    pub(crate) names: Vec<(Vec<u32>, usize)>,
}

#[derive(Debug, Clone, Copy)]
struct Mods {
    ic: bool,
    multiline: bool,
    dot_all: bool,
}

#[derive(Debug)]
enum FrameKind {
    Root,
    Capture(usize),
    NonCapture,
    Look { behind: bool, negate: bool },
}

#[derive(Debug)]
struct Frame {
    kind: FrameKind,
    alts: Vec<Node>,
    seq: Vec<Node>,
    saved: Mods,
    cap_lo: usize,
}

/// A v-mode class value: characters plus strings (of length ≠ 1).
#[derive(Debug, Clone, Default)]
struct ClassSet {
    chars: CharSet,
    strings: BTreeSet<Vec<u32>>,
}

impl ClassSet {
    fn chars(chars: CharSet) -> ClassSet {
        ClassSet {
            chars,
            strings: BTreeSet::new(),
        }
    }
}

#[derive(Debug)]
struct Parser<'a> {
    s: &'a [u32],
    pos: usize,
    u: bool,
    v: bool,
    n: bool,
    total_groups: usize,
    groups: usize,
    names: Vec<(Vec<u32>, usize)>,
    mods: Mods,
    class_depth: u32,
}

fn ch(c: char) -> u32 {
    c as u32
}

fn is_digit(c: u32) -> bool {
    (ch('0')..=ch('9')).contains(&c)
}

fn is_octal(c: u32) -> bool {
    (ch('0')..=ch('7')).contains(&c)
}

fn hex_val(c: u32) -> Option<u32> {
    char::from_u32(c).and_then(|c| c.to_digit(16))
}

fn is_lead(c: u32) -> bool {
    (0xD800..=0xDBFF).contains(&c)
}

fn is_trail(c: u32) -> bool {
    (0xDC00..=0xDFFF).contains(&c)
}

fn internal<T>(pos: usize) -> Result<T, RegExpError> {
    Err(RegExpError::new(
        "invalid regular expression: unsupported construct",
        pos,
    ))
}

/// Parses `units` (code units, or code points in Unicode mode).
pub(crate) fn parse(
    units: &[u32],
    flags: Flags,
    total_groups: usize,
    has_named: bool,
) -> Result<Parsed, RegExpError> {
    let Flags {
        unicode,
        unicode_sets,
        ignore_case,
        multiline,
        dot_all,
        ..
    } = flags;
    let mut p = Parser {
        s: units,
        pos: 0,
        u: unicode || unicode_sets,
        v: unicode_sets,
        n: unicode || unicode_sets || has_named,
        total_groups,
        groups: 0,
        names: Vec::new(),
        mods: Mods {
            ic: ignore_case,
            multiline,
            dot_all,
        },
        class_depth: 0,
    };
    let node = p.pattern()?;
    Ok(Parsed {
        node,
        group_count: p.groups,
        names: p.names,
    })
}

fn seq_node(mut seq: Vec<Node>) -> Node {
    match seq.len() {
        0 => Node::Empty,
        1 => seq.pop().unwrap_or(Node::Empty),
        _ => Node::Seq(seq),
    }
}

fn alt_node(mut alts: Vec<Node>) -> Node {
    if alts.len() == 1 {
        alts.pop().unwrap_or(Node::Empty)
    } else {
        Node::Alt(alts)
    }
}

impl Parser<'_> {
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

    fn max_char(&self) -> u32 {
        if self.u { MAX_CP } else { MAX_CU }
    }

    /// `AllCharacters(rer)` (§22.2.2.9.3).
    fn all_chars(&self) -> CharSet {
        if self.v && self.mods.ic {
            fold_fixpoints()
        } else {
            CharSet::range(0, self.max_char())
        }
    }

    /// `CharacterComplement(rer, s)`.
    fn complement(&self, s: &CharSet) -> CharSet {
        self.all_chars().subtract(s)
    }

    /// `MaybeSimpleCaseFolding(rer, s)` for characters.
    fn maybe_fold(&self, s: CharSet) -> CharSet {
        if self.v && self.mods.ic {
            fold_set(&s)
        } else {
            s
        }
    }

    fn maybe_fold_string(&self, s: Vec<u32>) -> Vec<u32> {
        if self.v && self.mods.ic {
            s.into_iter().map(simple_fold).collect()
        } else {
            s
        }
    }

    fn pattern(&mut self) -> Result<Node, RegExpError> {
        let mut stack = vec![Frame {
            kind: FrameKind::Root,
            alts: Vec::new(),
            seq: Vec::new(),
            saved: self.mods,
            cap_lo: 1,
        }];
        loop {
            let Some(top) = stack.last_mut() else {
                return internal(self.pos);
            };
            // Lone surrogates are ordinary pattern characters.
            match self
                .peek()
                .map(|c| char::from_u32(c).unwrap_or(char::REPLACEMENT_CHARACTER))
            {
                None => {
                    if stack.len() != 1 {
                        return internal(self.pos);
                    }
                    let Some(mut f) = stack.pop() else {
                        return internal(self.pos);
                    };
                    f.alts.push(seq_node(f.seq));
                    return Ok(alt_node(f.alts));
                }
                Some('|') => {
                    self.pos += 1;
                    let seq = std::mem::take(&mut top.seq);
                    top.alts.push(seq_node(seq));
                }
                Some(')') => {
                    self.pos += 1;
                    if stack.len() < 2 {
                        return internal(self.pos);
                    }
                    let Some(mut f) = stack.pop() else {
                        return internal(self.pos);
                    };
                    f.alts.push(seq_node(f.seq));
                    let body = alt_node(f.alts);
                    self.mods = f.saved;
                    let (atom, quantifiable) = match f.kind {
                        FrameKind::Root => return internal(self.pos),
                        FrameKind::Capture(index) => (
                            Node::Group {
                                index,
                                body: Box::new(body),
                            },
                            true,
                        ),
                        FrameKind::NonCapture => (body, true),
                        FrameKind::Look { behind, negate } => (
                            Node::Look {
                                behind,
                                negate,
                                body: Box::new(body),
                            },
                            // Annex B QuantifiableAssertion.
                            !behind && !self.u,
                        ),
                    };
                    let node = if quantifiable {
                        self.quantified(atom, f.cap_lo)
                    } else {
                        atom
                    };
                    let Some(parent) = stack.last_mut() else {
                        return internal(self.pos);
                    };
                    parent.seq.push(node);
                }
                Some('(') => {
                    self.pos += 1;
                    let saved = self.mods;
                    let cap_lo = self.groups + 1;
                    let kind = if self.eat('?') {
                        match self.peek().and_then(char::from_u32) {
                            Some(':') => {
                                self.pos += 1;
                                FrameKind::NonCapture
                            }
                            Some('=' | '!') => {
                                let negate = self.at('!');
                                self.pos += 1;
                                FrameKind::Look {
                                    behind: false,
                                    negate,
                                }
                            }
                            Some('<') if self.at_k(1, '=') || self.at_k(1, '!') => {
                                let negate = self.at_k(1, '!');
                                self.pos += 2;
                                FrameKind::Look {
                                    behind: true,
                                    negate,
                                }
                            }
                            Some('<') => {
                                self.pos += 1;
                                let name = self.group_name()?;
                                self.groups += 1;
                                self.names.push((name, self.groups));
                                FrameKind::Capture(self.groups)
                            }
                            _ => {
                                self.modifiers()?;
                                FrameKind::NonCapture
                            }
                        }
                    } else {
                        self.groups += 1;
                        FrameKind::Capture(self.groups)
                    };
                    stack.push(Frame {
                        kind,
                        alts: Vec::new(),
                        seq: Vec::new(),
                        saved,
                        cap_lo,
                    });
                }
                Some(_) => {
                    let cap_lo = self.groups + 1;
                    let (node, quantifiable) = self.simple_term()?;
                    let node = if quantifiable {
                        self.quantified(node, cap_lo)
                    } else {
                        node
                    };
                    let Some(top) = stack.last_mut() else {
                        return internal(self.pos);
                    };
                    top.seq.push(node);
                }
            }
        }
    }

    /// `(?ims-ims:` after the `?` (§22.2.2.2 modifiers).
    fn modifiers(&mut self) -> Result<(), RegExpError> {
        let mut on = true;
        loop {
            let Some(c) = self.peek().and_then(char::from_u32) else {
                return internal(self.pos);
            };
            self.pos += 1;
            match c {
                'i' => self.mods.ic = on,
                'm' => self.mods.multiline = on,
                's' => self.mods.dot_all = on,
                '-' => on = false,
                ':' => return Ok(()),
                _ => return internal(self.pos),
            }
        }
    }

    /// Parses an optional quantifier and wraps `atom`.
    fn quantified(&mut self, atom: Node, cap_lo: usize) -> Node {
        let (min, max) = match self.peek().and_then(char::from_u32) {
            Some('*') => {
                self.pos += 1;
                (0, None)
            }
            Some('+') => {
                self.pos += 1;
                (1, None)
            }
            Some('?') => {
                self.pos += 1;
                (0, Some(1))
            }
            Some('{') => match self.braced() {
                Some((end, min, max)) => {
                    self.pos = end;
                    (min, max)
                }
                None => return atom,
            },
            _ => return atom,
        };
        let greedy = !self.eat('?');
        Node::Repeat {
            body: Box::new(atom),
            min,
            max,
            greedy,
            cap_lo,
            cap_hi: self.groups + 1,
        }
    }

    /// `{n}`, `{n,}`, `{n,m}` at `self.pos`: (end, min, max).
    fn braced(&self) -> Option<(usize, u64, Option<u64>)> {
        let mut i = self.pos + 1;
        let digits = |i: &mut usize| {
            let start = *i;
            let mut v: u64 = 0;
            while let Some(&c) = self.s.get(*i).filter(|&&c| is_digit(c)) {
                v = v.saturating_mul(10).saturating_add(u64::from(c - ch('0')));
                *i += 1;
            }
            (*i > start).then_some(v)
        };
        let min = digits(&mut i)?;
        let mut max = Some(min);
        if self.s.get(i) == Some(&ch(',')) {
            i += 1;
            max = digits(&mut i);
        }
        if self.s.get(i) != Some(&ch('}')) {
            return None;
        }
        Some((i + 1, min, max))
    }

    /// Assertions and atoms other than groups. Returns (node, quantifiable).
    fn simple_term(&mut self) -> Result<(Node, bool), RegExpError> {
        let Some(c) = self.peek() else {
            return internal(self.pos);
        };
        let m = self.mods;
        match char::from_u32(c) {
            Some('^') => {
                self.pos += 1;
                Ok((
                    Node::Bol {
                        multiline: m.multiline,
                    },
                    false,
                ))
            }
            Some('$') => {
                self.pos += 1;
                Ok((
                    Node::Eol {
                        multiline: m.multiline,
                    },
                    false,
                ))
            }
            Some('\\') if self.at_k(1, 'b') || self.at_k(1, 'B') => {
                let negate = self.at_k(1, 'B');
                self.pos += 2;
                Ok((
                    Node::WordBoundary {
                        negate,
                        uic: self.u && m.ic,
                    },
                    false,
                ))
            }
            Some('.') => {
                self.pos += 1;
                Ok((Node::Dot { all: m.dot_all }, true))
            }
            Some('\\') => Ok((self.atom_escape()?, true)),
            Some('[') => {
                let node = if self.v {
                    let set = self.class_v()?;
                    self.class_set_node(set)
                } else {
                    self.class()?
                };
                Ok((node, true))
            }
            _ => {
                self.pos += 1;
                Ok((self.char_node(c), true))
            }
        }
    }

    fn char_node(&self, c: u32) -> Node {
        Node::Char {
            c,
            ic: self.mods.ic,
        }
    }

    fn set_node(&self, set: CharSet) -> Node {
        Node::Class {
            set,
            invert: false,
            ic: self.mods.ic,
        }
    }

    /// The matcher for a v-mode class: strings by descending length, then
    /// the single characters, then the empty string (§22.2.2.7 CompileAtom).
    fn class_set_node(&self, set: ClassSet) -> Node {
        if set.strings.is_empty() {
            return self.set_node(set.chars);
        }
        let mut alts = Vec::new();
        let mut empty = false;
        let mut strings = Vec::new();
        for s in set.strings {
            if s.is_empty() {
                empty = true;
            } else {
                strings.push(s);
            }
        }
        if !strings.is_empty() {
            alts.push(Node::Strings {
                strings,
                ic: self.mods.ic,
            });
        }
        if !set.chars.is_empty() {
            alts.push(self.set_node(set.chars));
        }
        if empty {
            alts.push(Node::Empty);
        }
        alt_node(alts)
    }

    /// `GroupName` after `<`, through `>`.
    fn group_name(&mut self) -> Result<Vec<u32>, RegExpError> {
        let mut name = Vec::new();
        loop {
            let Some(c) = self.peek() else {
                return internal(self.pos);
            };
            self.pos += 1;
            if c == ch('>') {
                return Ok(name);
            }
            if c == ch('\\') {
                if !self.eat('u') {
                    return internal(self.pos);
                }
                match self.unicode_escape_u() {
                    Some(cp) => name.push(cp),
                    None => return internal(self.pos),
                }
            } else if is_lead(c)
                && let Some(t) = self.peek().filter(|&t| is_trail(t))
            {
                self.pos += 1;
                name.push(0x10000 + ((c - 0xD800) << 10) + (t - 0xDC00));
            } else {
                name.push(c);
            }
        }
    }

    /// `RegExpUnicodeEscapeSequence[+UnicodeMode]` after `\u`.
    fn unicode_escape_u(&mut self) -> Option<u32> {
        if self.eat('{') {
            let mut v: u32 = 0;
            while let Some(d) = self.peek().and_then(hex_val) {
                v = v.saturating_mul(16).saturating_add(d);
                self.pos += 1;
            }
            if !self.eat('}') {
                return None;
            }
            return Some(v.min(MAX_CP));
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
            v = v * 16 + self.peek_at(k).and_then(hex_val)?;
        }
        self.pos += 4;
        Some(v)
    }

    /// Annex B `LegacyOctalEscapeSequence` at a digit 0-7.
    fn legacy_octal(&mut self) -> u32 {
        let d1 = self.peek().unwrap_or(ch('0')).saturating_sub(ch('0'));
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

    /// `AtomEscape` (at the backslash).
    fn atom_escape(&mut self) -> Result<Node, RegExpError> {
        self.pos += 1;
        let Some(c) = self.peek() else {
            return internal(self.pos);
        };
        match char::from_u32(c) {
            Some('1'..='9') => {
                let start = self.pos;
                let mut v: usize = 0;
                while let Some(d) = self.peek().filter(|&d| is_digit(d)) {
                    v = v.saturating_mul(10).saturating_add((d - ch('0')) as usize);
                    self.pos += 1;
                }
                if v <= self.total_groups {
                    return Ok(Node::BackRef {
                        groups: vec![v],
                        ic: self.mods.ic,
                    });
                }
                // Annex B: a legacy octal escape or an identity escape.
                self.pos = start;
                if c >= ch('8') {
                    self.pos += 1;
                    Ok(self.char_node(c))
                } else {
                    let v = self.legacy_octal();
                    Ok(self.char_node(v))
                }
            }
            Some('0') if self.peek_at(1).is_some_and(is_digit) && !self.u => {
                let v = self.legacy_octal();
                Ok(self.char_node(v))
            }
            Some('k') if self.n => {
                self.pos += 1;
                if !self.eat('<') {
                    return internal(self.pos);
                }
                let name = self.group_name()?;
                Ok(Node::NamedRef {
                    name,
                    ic: self.mods.ic,
                })
            }
            Some('d' | 'D' | 's' | 'S' | 'w' | 'W') => {
                self.pos += 1;
                let set = self.class_escape(c);
                Ok(self.set_node(set))
            }
            Some('p' | 'P') if self.u => {
                let set = self.property_escape()?;
                Ok(self.class_set_node(set))
            }
            _ => {
                let v = self.character_escape(false)?;
                Ok(self.char_node(v))
            }
        }
    }

    /// `\d \D \s \S \w \W` (§22.2.2.9 CharacterClassEscape).
    fn class_escape(&self, c: u32) -> CharSet {
        let lower = char::from_u32(c).map_or('d', |c| c.to_ascii_lowercase());
        let base = match lower {
            's' => charset::space(),
            'w' => self.maybe_fold(charset::word_chars(self.u && self.mods.ic)),
            _ => charset::digits(),
        };
        let base = if self.u {
            base
        } else {
            base.intersect(&CharSet::range(0, MAX_CU))
        };
        if char::from_u32(c).is_some_and(|c| c.is_ascii_uppercase()) {
            self.complement(&base)
        } else {
            base
        }
    }

    /// `CharacterEscape` after the backslash. For the Annex B `\c`
    /// fallback the value is the backslash and `c` is left unconsumed.
    fn character_escape(&mut self, in_class: bool) -> Result<u32, RegExpError> {
        let Some(c) = self.peek() else {
            return internal(self.pos);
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
                if in_class
                    && !self.u
                    && let Some(l) = next.filter(|&l| is_digit(l) || l == ch('_'))
                {
                    // Annex B ClassControlLetter.
                    self.pos += 2;
                    return Ok(l % 32);
                }
                return Ok(ch('\\'));
            }
            Some('0') if !self.peek_at(1).is_some_and(is_digit) => 0,
            Some('x') => {
                if let (Some(a), Some(b)) = (
                    self.peek_at(1).and_then(hex_val),
                    self.peek_at(2).and_then(hex_val),
                ) {
                    self.pos += 3;
                    return Ok(a * 16 + b);
                }
                ch('x')
            }
            Some('u') => {
                self.pos += 1;
                if self.u {
                    return match self.unicode_escape_u() {
                        Some(v) => Ok(v),
                        None => internal(self.pos),
                    };
                }
                return Ok(self.hex4().unwrap_or(ch('u')));
            }
            _ => c,
        };
        self.pos += 1;
        Ok(v)
    }

    /// `\p{…}` / `\P{…}` at the `p`/`P`
    /// (§22.2.2.9 UnicodePropertyValueExpression).
    fn property_escape(&mut self) -> Result<ClassSet, RegExpError> {
        let negated = self.at('P');
        self.pos += 1;
        if !self.eat('{') {
            return internal(self.pos);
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
            return internal(self.pos);
        }
        match charset::property(&name, value.as_deref()) {
            Property::Chars(set) => {
                let set = self.maybe_fold(set);
                Ok(ClassSet::chars(if negated {
                    self.complement(&set)
                } else {
                    set
                }))
            }
            Property::Strings(singles, strings) => {
                let mut out = ClassSet::chars(self.maybe_fold(singles));
                for s in strings {
                    let s = self.maybe_fold_string(s);
                    if s.len() == 1 {
                        out.chars.add(&CharSet::single(s[0]));
                    } else {
                        out.strings.insert(s);
                    }
                }
                Ok(out)
            }
        }
    }

    fn enter_class(&mut self) -> Result<(), RegExpError> {
        self.class_depth += 1;
        if self.class_depth > MAX_CLASS_DEPTH {
            return Err(RegExpError::new(
                "invalid regular expression: too much nesting",
                self.pos,
            ));
        }
        Ok(())
    }

    // ----- Classes without `v` -----

    fn class(&mut self) -> Result<Node, RegExpError> {
        self.pos += 1; // [
        let invert = self.eat('^');
        let mut set = CharSet::new();
        loop {
            match self.peek() {
                None => return internal(self.pos),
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
                match (a.as_single(), b.as_single(), &a, &b) {
                    (Some(x), Some(y), ClassAtom::Char(_), ClassAtom::Char(_)) => {
                        set.add(&CharSet::range(x, y));
                    }
                    _ => {
                        // Annex B: `[\d-x]` is the union of both and `-`.
                        set.add(&a.set());
                        set.add(&CharSet::single(ch('-')));
                        set.add(&b.set());
                    }
                }
            } else {
                set.add(&a.set());
            }
        }
        Ok(Node::Class {
            set,
            invert,
            ic: self.mods.ic,
        })
    }

    fn class_atom(&mut self) -> Result<ClassAtom, RegExpError> {
        let Some(c) = self.peek() else {
            return internal(self.pos);
        };
        if c != ch('\\') {
            self.pos += 1;
            return Ok(ClassAtom::Char(c));
        }
        self.pos += 1;
        let Some(e) = self.peek() else {
            return internal(self.pos);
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
                Ok(ClassAtom::Set(self.class_escape(e)))
            }
            Some('p' | 'P') if self.u => Ok(ClassAtom::Set(self.property_escape()?.chars)),
            Some('0'..='9') if e != ch('0') || self.peek_at(1).is_some_and(is_digit) => {
                if e >= ch('8') {
                    self.pos += 1;
                    Ok(ClassAtom::Char(e))
                } else {
                    Ok(ClassAtom::Char(self.legacy_octal()))
                }
            }
            _ => Ok(ClassAtom::Char(self.character_escape(true)?)),
        }
    }

    // ----- Classes with `v` (§22.2.2.9 ClassSetExpression) -----

    /// `[` ClassContents `]`.
    fn class_v(&mut self) -> Result<ClassSet, RegExpError> {
        self.enter_class()?;
        self.pos += 1; // [
        let negated = self.eat('^');
        let set = self.class_set_expression()?;
        if !self.eat(']') {
            return internal(self.pos);
        }
        self.class_depth -= 1;
        if negated {
            return Ok(ClassSet::chars(self.complement(&set.chars)));
        }
        Ok(set)
    }

    fn at_double(&self, c: char) -> bool {
        self.at(c) && self.at_k(1, c)
    }

    fn class_set_expression(&mut self) -> Result<ClassSet, RegExpError> {
        if self.at(']') {
            return Ok(ClassSet::default());
        }
        let mut acc = self.class_set_range_or_operand()?;
        if self.at_double('&') {
            while self.at_double('&') {
                self.pos += 2;
                let b = self.class_set_operand()?;
                acc = ClassSet {
                    chars: acc.chars.intersect(&b.chars),
                    strings: acc.strings.intersection(&b.strings).cloned().collect(),
                };
            }
            return Ok(acc);
        }
        if self.at_double('-') {
            while self.at_double('-') {
                self.pos += 2;
                let b = self.class_set_operand()?;
                acc = ClassSet {
                    chars: acc.chars.subtract(&b.chars),
                    strings: acc.strings.difference(&b.strings).cloned().collect(),
                };
            }
            return Ok(acc);
        }
        while !self.at(']') {
            if self.peek().is_none() {
                return internal(self.pos);
            }
            let b = self.class_set_range_or_operand()?;
            acc.chars.add(&b.chars);
            acc.strings.extend(b.strings);
        }
        Ok(acc)
    }

    fn class_set_range_or_operand(&mut self) -> Result<ClassSet, RegExpError> {
        let (set, single) = self.class_set_operand_inner()?;
        if let Some(a) = single
            && self.at('-')
            && !self.at_k(1, '-')
        {
            self.pos += 1;
            let (_, b) = self.class_set_operand_inner()?;
            let Some(b) = b else {
                return internal(self.pos);
            };
            return Ok(ClassSet::chars(self.maybe_fold(CharSet::range(a, b))));
        }
        Ok(set)
    }

    fn class_set_operand(&mut self) -> Result<ClassSet, RegExpError> {
        Ok(self.class_set_operand_inner()?.0)
    }

    /// `ClassSetOperand`, with the raw character if it is a single `ClassSetCharacter`.
    fn class_set_operand_inner(&mut self) -> Result<(ClassSet, Option<u32>), RegExpError> {
        let Some(c) = self.peek() else {
            return internal(self.pos);
        };
        if c == ch('[') {
            return Ok((self.class_v()?, None));
        }
        if c == ch('\\') {
            match self.peek_at(1).and_then(char::from_u32) {
                Some('q') => {
                    self.pos += 2;
                    if !self.eat('{') {
                        return internal(self.pos);
                    }
                    return Ok((self.class_string_disjunction()?, None));
                }
                Some(e @ ('d' | 'D' | 's' | 'S' | 'w' | 'W')) => {
                    self.pos += 2;
                    return Ok((ClassSet::chars(self.class_escape(e as u32)), None));
                }
                Some('p' | 'P') => {
                    self.pos += 1;
                    return Ok((self.property_escape()?, None));
                }
                _ => {}
            }
        }
        let c = self.class_set_character()?;
        Ok((
            ClassSet::chars(self.maybe_fold(CharSet::single(c))),
            Some(c),
        ))
    }

    fn class_set_character(&mut self) -> Result<u32, RegExpError> {
        let Some(c) = self.peek() else {
            return internal(self.pos);
        };
        if c == ch('\\') {
            self.pos += 1;
            let Some(e) = self.peek() else {
                return internal(self.pos);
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
        self.pos += 1;
        Ok(c)
    }

    /// `\q{…}` after the `{`.
    fn class_string_disjunction(&mut self) -> Result<ClassSet, RegExpError> {
        let mut out = ClassSet::default();
        let mut cur = Vec::new();
        loop {
            match self.peek() {
                None => return internal(self.pos),
                Some(c) if c == ch('}') || c == ch('|') => {
                    self.pos += 1;
                    let s = self.maybe_fold_string(std::mem::take(&mut cur));
                    if s.len() == 1 {
                        out.chars.add(&CharSet::single(s[0]));
                    } else {
                        out.strings.insert(s);
                    }
                    if c == ch('}') {
                        return Ok(out);
                    }
                }
                Some(_) => cur.push(self.class_set_character()?),
            }
        }
    }
}

#[derive(Debug)]
enum ClassAtom {
    Char(u32),
    Set(CharSet),
}

impl ClassAtom {
    fn as_single(&self) -> Option<u32> {
        match self {
            ClassAtom::Char(c) => Some(*c),
            ClassAtom::Set(_) => None,
        }
    }

    fn set(&self) -> CharSet {
        match self {
            ClassAtom::Char(c) => CharSet::single(*c),
            ClassAtom::Set(s) => s.clone(),
        }
    }
}

/// Closes a class over case when it will be matched case-insensitively.
pub(crate) fn class_for_matching(set: &CharSet, ic: bool, unicode: bool) -> CharSet {
    if ic {
        close_over_case(set, unicode)
    } else {
        set.clone()
    }
}
