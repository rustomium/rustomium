//! Character sets, case canonicalization and Unicode property lookup for the
//! matcher ([§22.2.2.7.3 Canonicalize](https://tc39.es/ecma262/#sec-runtime-semantics-canonicalize-ch),
//! [§22.2.2.9 CompileToCharSet](https://tc39.es/ecma262/#sec-compiletocharset)).

use crate::match_tables::{
    BINARY, CASE_FOLD, GENERAL_CATEGORY, Ranges, SCRIPT, SCRIPT_EXTENSIONS, STRING_PROPERTY,
    UPPER_CANON,
};

/// Largest code point.
pub(crate) const MAX_CP: u32 = 0x10FFFF;
/// Largest code unit.
pub(crate) const MAX_CU: u32 = 0xFFFF;

/// A set of characters as sorted, disjoint, non-adjacent inclusive ranges.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CharSet {
    ranges: Vec<(u32, u32)>,
}

impl CharSet {
    pub(crate) fn new() -> CharSet {
        CharSet::default()
    }

    /// Builds a set from arbitrary (possibly overlapping, unsorted) ranges.
    pub(crate) fn from_ranges(mut ranges: Vec<(u32, u32)>) -> CharSet {
        ranges.retain(|&(a, b)| a <= b);
        ranges.sort_unstable();
        let mut out: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
        for (a, b) in ranges {
            match out.last_mut() {
                Some(last) if a <= last.1.saturating_add(1) => last.1 = last.1.max(b),
                _ => out.push((a, b)),
            }
        }
        CharSet { ranges: out }
    }

    pub(crate) fn single(c: u32) -> CharSet {
        CharSet {
            ranges: vec![(c, c)],
        }
    }

    pub(crate) fn range(a: u32, b: u32) -> CharSet {
        CharSet::from_ranges(vec![(a, b)])
    }

    pub(crate) fn ranges(&self) -> &[(u32, u32)] {
        &self.ranges
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    pub(crate) fn contains(&self, c: u32) -> bool {
        in_ranges(&self.ranges, c)
    }

    /// The only member, if the set has exactly one.
    pub(crate) fn as_single(&self) -> Option<u32> {
        match self.ranges.as_slice() {
            [(a, b)] if a == b => Some(*a),
            _ => None,
        }
    }

    pub(crate) fn union(&self, other: &CharSet) -> CharSet {
        let mut v = Vec::with_capacity(self.ranges.len() + other.ranges.len());
        v.extend_from_slice(&self.ranges);
        v.extend_from_slice(&other.ranges);
        CharSet::from_ranges(v)
    }

    pub(crate) fn add(&mut self, other: &CharSet) {
        *self = self.union(other);
    }

    pub(crate) fn intersect(&self, other: &CharSet) -> CharSet {
        let (mut i, mut j) = (0, 0);
        let mut out = Vec::new();
        while i < self.ranges.len() && j < other.ranges.len() {
            let (a, b) = self.ranges[i];
            let (c, d) = other.ranges[j];
            let lo = a.max(c);
            let hi = b.min(d);
            if lo <= hi {
                out.push((lo, hi));
            }
            if b < d {
                i += 1;
            } else {
                j += 1;
            }
        }
        CharSet { ranges: out }
    }

    /// Complement within `0..=max`.
    pub(crate) fn complement(&self, max: u32) -> CharSet {
        let mut out = Vec::new();
        let mut next = 0u32;
        for &(a, b) in &self.ranges {
            if a > max {
                break;
            }
            if a > next {
                out.push((next, a - 1));
            }
            next = b.saturating_add(1);
            if b >= max {
                next = max.saturating_add(1);
                break;
            }
        }
        if next <= max {
            out.push((next, max));
        }
        CharSet { ranges: out }
    }

    pub(crate) fn subtract(&self, other: &CharSet) -> CharSet {
        self.intersect(&other.complement(MAX_CP))
    }
}

pub(crate) fn in_ranges(ranges: &[(u32, u32)], c: u32) -> bool {
    ranges
        .binary_search_by(|&(lo, hi)| {
            if hi < c {
                std::cmp::Ordering::Less
            } else if lo > c {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

// ----- Canonicalize (§22.2.2.7.3) -----

/// Simple case folding `scf(c)`.
pub(crate) fn simple_fold(c: u32) -> u32 {
    match CASE_FOLD.binary_search_by_key(&c, |&(f, _)| f) {
        Ok(i) => CASE_FOLD.get(i).map_or(c, |&(_, t)| t),
        Err(_) => c,
    }
}

/// The non-Unicode `Canonicalize`: the single-code-unit full uppercase
/// mapping, unless it would map a non-ASCII character to ASCII.
pub(crate) fn upper_canon(c: u32) -> u32 {
    let Ok(cu) = u16::try_from(c) else {
        return c;
    };
    match UPPER_CANON.binary_search_by_key(&cu, |&(f, _)| f) {
        Ok(i) => UPPER_CANON.get(i).map_or(c, |&(_, t)| u32::from(t)),
        Err(_) => c,
    }
}

/// `Canonicalize(rer, ch)` for a regexp with IgnoreCase set.
#[inline]
pub(crate) fn canonicalize(c: u32, unicode: bool) -> u32 {
    if c < 0x80 {
        // Fast path, identical to the table entries for ASCII.
        let b = c as u8;
        return if unicode {
            u32::from(b.to_ascii_lowercase())
        } else {
            u32::from(b.to_ascii_uppercase())
        };
    }
    if unicode {
        simple_fold(c)
    } else {
        upper_canon(c)
    }
}

/// `{ Canonicalize(a) | a ∈ set } ∪ set`: testing `Canonicalize(ch)` for
/// membership in this set answers "is there a member `a` with
/// `Canonicalize(a) = Canonicalize(ch)`" (the mapping is idempotent).
pub(crate) fn close_over_case(set: &CharSet, unicode: bool) -> CharSet {
    // Both tables are sorted by source code point: visit only the entries
    // inside the set's ranges (a scan of the whole table per class made
    // case-insensitive patterns with many classes slow to compile).
    let mut extra = Vec::new();
    for &(a, b) in set.ranges() {
        if unicode {
            let i = CASE_FOLD.partition_point(|&(f, _)| f < a);
            for &(f, t) in CASE_FOLD[i..].iter().take_while(|&&(f, _)| f <= b) {
                debug_assert!(set.contains(f));
                extra.push((t, t));
            }
        } else {
            let i = UPPER_CANON.partition_point(|&(f, _)| u32::from(f) < a);
            for &(_, t) in UPPER_CANON[i..]
                .iter()
                .take_while(|&&(f, _)| u32::from(f) <= b)
            {
                extra.push((u32::from(t), u32::from(t)));
            }
        }
    }
    if extra.is_empty() {
        return set.clone();
    }
    set.union(&CharSet::from_ranges(extra))
}

/// `MaybeSimpleCaseFolding` on a set of characters: `{ scf(a) | a ∈ set }`.
pub(crate) fn fold_set(set: &CharSet) -> CharSet {
    let mut removed = Vec::new();
    let mut added = Vec::new();
    for &(f, t) in CASE_FOLD {
        if set.contains(f) {
            removed.push((f, f));
            added.push((t, t));
        }
    }
    if removed.is_empty() {
        return set.clone();
    }
    set.subtract(&CharSet::from_ranges(removed))
        .union(&CharSet::from_ranges(added))
}

/// Code points `c` with `scf(c) = c` (`AllCharacters` for v + i).
pub(crate) fn fold_fixpoints() -> CharSet {
    let sources: Vec<(u32, u32)> = CASE_FOLD.iter().map(|&(f, _)| (f, f)).collect();
    CharSet::range(0, MAX_CP).subtract(&CharSet::from_ranges(sources))
}

// ----- Class escapes (§22.2.2.9) -----

pub(crate) fn digits() -> CharSet {
    CharSet::range(0x30, 0x39)
}

/// WhiteSpace and LineTerminator code points (`\s`).
pub(crate) fn space() -> CharSet {
    CharSet::from_ranges(vec![
        (0x09, 0x0D),
        (0x20, 0x20),
        (0xA0, 0xA0),
        (0x1680, 0x1680),
        (0x2000, 0x200A),
        (0x2028, 0x2029),
        (0x202F, 0x202F),
        (0x205F, 0x205F),
        (0x3000, 0x3000),
        (0xFEFF, 0xFEFF),
    ])
}

/// `WordCharacters(rer)` ([§22.2.2.9.4](https://tc39.es/ecma262/#sec-wordcharacters)).
pub(crate) fn word_chars(unicode_ignore_case: bool) -> CharSet {
    let basic = CharSet::from_ranges(vec![(0x30, 0x39), (0x41, 0x5A), (0x5F, 0x5F), (0x61, 0x7A)]);
    if !unicode_ignore_case {
        return basic;
    }
    // extraWordChars: characters outside basicWordChars whose canonical
    // form is in it (U+017F, U+212A).
    let mut extra = Vec::new();
    for &(f, t) in CASE_FOLD {
        if !basic.contains(f) && basic.contains(t) {
            extra.push((f, f));
        }
    }
    basic.union(&CharSet::from_ranges(extra))
}

pub(crate) fn is_line_terminator(c: u32) -> bool {
    matches!(c, 0x0A | 0x0D | 0x2028 | 0x2029)
}

// ----- Unicode properties (§22.2.2.9 UnicodeMatchProperty / Value) -----

/// The result of a `\p{…}` lookup.
#[derive(Debug, Clone)]
pub(crate) enum Property {
    Chars(CharSet),
    /// A property of strings: single code points and longer strings.
    Strings(CharSet, Vec<Vec<u32>>),
}

fn lookup(table: &'static [(&'static str, Ranges)], name: &str) -> Option<Ranges> {
    table
        .binary_search_by(|&(n, _)| n.cmp(name))
        .ok()
        .and_then(|i| table.get(i))
        .map(|&(_, r)| r)
}

/// Looks up `\p{name}` or `\p{name=value}`. Unknown names (which the
/// validator rejects anyway) give the empty set.
pub(crate) fn property(name: &str, value: Option<&str>) -> Property {
    let ranges = match value {
        Some(value) => match name {
            "General_Category" | "gc" => lookup(GENERAL_CATEGORY, value),
            "Script" | "sc" => lookup(SCRIPT, value),
            "Script_Extensions" | "scx" => lookup(SCRIPT_EXTENSIONS, value),
            _ => None,
        },
        None => lookup(GENERAL_CATEGORY, name).or_else(|| lookup(BINARY, name)),
    };
    if let Some(r) = ranges {
        return Property::Chars(CharSet::from_ranges(r.to_vec()));
    }
    if value.is_none()
        && let Ok(i) = STRING_PROPERTY.binary_search_by(|&(n, _, _)| n.cmp(name))
        && let Some(&(_, singles, strings)) = STRING_PROPERTY.get(i)
    {
        return Property::Strings(
            CharSet::from_ranges(singles.to_vec()),
            strings.iter().map(|s| s.to_vec()).collect(),
        );
    }
    Property::Chars(CharSet::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `close_over_case` visits only the table entries inside the set; it
    /// must agree with a scan of the whole table.
    #[test]
    fn close_over_case_matches_full_scan() {
        let sets = [
            CharSet::range(0x61, 0x7A),
            CharSet::from_ranges(vec![(0x30, 0x39), (0x41, 0x5A), (0xC0, 0x24F)]),
            CharSet::from_ranges(vec![(0x0, 0x40), (0x3A0, 0x3FF), (0x10400, 0x1044F)]),
            CharSet::range(0, MAX_CP),
            CharSet::from_ranges(vec![(0x212A, 0x212A), (0x17F, 0x17F)]),
        ];
        for unicode in [false, true] {
            for set in &sets {
                let mut extra = Vec::new();
                let table: Vec<(u32, u32)> = if unicode {
                    CASE_FOLD.to_vec()
                } else {
                    UPPER_CANON
                        .iter()
                        .map(|&(f, t)| (u32::from(f), u32::from(t)))
                        .collect()
                };
                for (f, t) in table {
                    if set.contains(f) {
                        extra.push((t, t));
                    }
                }
                let expected = set.union(&CharSet::from_ranges(extra));
                assert_eq!(
                    close_over_case(set, unicode).ranges(),
                    expected.ranges(),
                    "unicode {unicode}"
                );
            }
        }
    }

    #[test]
    fn set_ops() {
        let a = CharSet::from_ranges(vec![(5, 10), (0, 2), (3, 4), (20, 30)]);
        assert_eq!(a.ranges(), &[(0, 10), (20, 30)]);
        let b = CharSet::range(8, 22);
        assert_eq!(a.intersect(&b).ranges(), &[(8, 10), (20, 22)]);
        assert_eq!(a.subtract(&b).ranges(), &[(0, 7), (23, 30)]);
        assert_eq!(a.complement(40).ranges(), &[(11, 19), (31, 40)]);
        assert_eq!(CharSet::range(0, 40).complement(40).ranges(), &[]);
        assert_eq!(CharSet::new().complement(5).ranges(), &[(0, 5)]);
    }

    #[test]
    fn canon() {
        assert_eq!(canonicalize('a' as u32, false), 'A' as u32);
        assert_eq!(canonicalize('A' as u32, true), 'a' as u32);
        assert_eq!(canonicalize(0x17F, false), 0x17F); // ſ stays (non-ASCII → ASCII)
        assert_eq!(canonicalize(0x17F, true), 's' as u32);
        assert_eq!(canonicalize(0x212A, true), 'k' as u32);
        assert_eq!(canonicalize(0x3C2, true), 0x3C3); // ς → σ
        assert_eq!(canonicalize(0xDF, false), 0xDF); // ß uppercases to "SS"
        assert_eq!(canonicalize(0x1E9E, true), 0xDF);
        assert_eq!(canonicalize(0x10400, true), 0x10428); // Deseret
        assert_eq!(canonicalize(0x10400, false), 0x10400);
        assert!(word_chars(true).contains(0x17F));
        assert!(word_chars(true).contains(0x212A));
        assert!(!word_chars(false).contains(0x17F));
    }

    #[test]
    fn properties() {
        let Property::Chars(lu) = property("Lu", None) else {
            panic!()
        };
        assert!(lu.contains('A' as u32) && !lu.contains('a' as u32));
        let Property::Chars(gr) = property("Script", Some("Greek")) else {
            panic!()
        };
        assert!(gr.contains(0x3B1));
        let Property::Chars(any) = property("Any", None) else {
            panic!()
        };
        assert_eq!(any.ranges(), &[(0, MAX_CP)]);
        assert!(matches!(property("RGI_Emoji", None), Property::Strings(..)));
        let Property::Chars(none) = property("Bogus", None) else {
            panic!()
        };
        assert!(none.is_empty());
    }
}
