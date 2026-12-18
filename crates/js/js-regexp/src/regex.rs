//! The public compiled-regexp type.

use crate::matcher::{self, Captures, MatchLimit, Program};
use crate::{Flags, RegExpError, parser, validator};

/// A compiled regular expression.
#[derive(Debug, Clone)]
pub struct Regex {
    prog: Program,
    group_count: usize,
    names: Vec<(Vec<u16>, Vec<usize>)>,
    unicode: bool,
}

fn is_lead(c: u16) -> bool {
    (0xD800..=0xDBFF).contains(&c)
}

fn is_trail(c: u16) -> bool {
    (0xDC00..=0xDFFF).contains(&c)
}

fn encode_utf16(cps: &[u32]) -> Vec<u16> {
    let mut out = Vec::with_capacity(cps.len());
    for &c in cps {
        if c > 0xFFFF {
            let v = c - 0x10000;
            out.push(0xD800 + (v >> 10) as u16);
            out.push(0xDC00 + (v & 0x3FF) as u16);
        } else {
            out.push(c as u16);
        }
    }
    out
}

impl Regex {
    /// Compiles `pattern` (UTF-16 code units; may contain lone surrogates)
    /// with parsed `flags`. Returns the same kind of errors as
    /// [`validate`](crate::validate) (early errors) for invalid patterns;
    /// error offsets are code-unit indices into `pattern`.
    pub fn new(pattern: &[u16], flags: Flags) -> Result<Regex, RegExpError> {
        Regex::build(pattern, flags, true)
    }

    /// Compiles `pattern` for the plain matcher, without the start filter,
    /// the branch guards and the character loops that skip ahead: the
    /// reference the tests compare the fast paths against. Matches are the
    /// same as with [`Regex::new`]; only the work (and so the budget used)
    /// differs.
    #[doc(hidden)]
    pub fn new_reference(pattern: &[u16], flags: Flags) -> Result<Regex, RegExpError> {
        Regex::build(pattern, flags, false)
    }

    fn build(pattern: &[u16], flags: Flags, fast: bool) -> Result<Regex, RegExpError> {
        let unicode = flags.unicode || flags.unicode_sets;
        // §22.2.3.4 ParsePattern: Unicode patterns are code points
        // (surrogate pairs combined), others code units.
        let mut units = Vec::with_capacity(pattern.len());
        let mut offs = Vec::with_capacity(pattern.len());
        let mut i = 0;
        while let Some(&u) = pattern.get(i) {
            offs.push(i);
            if unicode
                && is_lead(u)
                && let Some(&t) = pattern.get(i + 1).filter(|&&t| is_trail(t))
            {
                units.push(0x10000 + ((u32::from(u) - 0xD800) << 10) + (u32::from(t) - 0xDC00));
                i += 2;
            } else {
                units.push(u32::from(u));
                i += 1;
            }
        }
        validator::validate_units(units.clone(), offs, pattern.len(), flags)?;
        let (groups, has_named) = validator::prescan(&units, flags.unicode_sets);
        let parsed = parser::parse(&units, flags, groups as usize, has_named)?;
        let prog = matcher::compile(
            &parsed.node,
            parsed.group_count,
            &parsed.names,
            unicode,
            fast,
        )?;
        let mut names: Vec<(Vec<u16>, Vec<usize>)> = Vec::new();
        for (name, idx) in &parsed.names {
            let name = encode_utf16(name);
            match names.iter_mut().find(|(n, _)| *n == name) {
                Some((_, v)) => v.push(*idx),
                None => names.push((name, vec![*idx])),
            }
        }
        Ok(Regex {
            prog,
            group_count: parsed.group_count,
            names,
            unicode,
        })
    }

    /// Number of capturing groups (not counting group 0).
    pub fn capture_count(&self) -> usize {
        self.group_count
    }

    /// Group names in order of first appearance with all the capture
    /// indices (1-based) carrying that name (duplicate named groups in
    /// different alternatives share a name).
    pub fn group_names(&self) -> Vec<(Vec<u16>, Vec<usize>)> {
        self.names.clone()
    }

    /// Tries to match starting exactly at `pos` (no scanning). On success
    /// returns capture spans: index 0 = whole match, index i = group i,
    /// `None` = group did not participate. Spans are code-unit indices into
    /// `input`.
    ///
    /// In Unicode modes (u or v flag) `input` is interpreted as code points
    /// (surrogate pairs combine) but indices stay code-unit based. If `pos`
    /// points between the two halves of a surrogate pair, matching starts at
    /// the pair (the character "obtained from element `pos`", §22.2.7.2
    /// RegExpBuiltinExec step 12).
    pub fn match_at(
        &self,
        input: &[u16],
        pos: usize,
        budget: &mut u64,
    ) -> Result<Option<Captures>, MatchLimit> {
        let mut pos = pos;
        if self.unicode
            && pos > 0
            && input.get(pos).is_some_and(|&c| is_trail(c))
            && input.get(pos - 1).is_some_and(|&c| is_lead(c))
        {
            pos -= 1;
        }
        self.prog.exec_at(input, pos, budget)
    }

    /// Scans forward from `pos` for the first match (what RegExpBuiltinExec
    /// does for non-sticky regexps).
    pub fn find_from(
        &self,
        input: &[u16],
        pos: usize,
        budget: &mut u64,
    ) -> Result<Option<Captures>, MatchLimit> {
        self.prog.find_from(input, pos, budget)
    }
}
