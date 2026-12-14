//! Interned strings ("atoms") for identifiers and string values.
//!
//! Values are stored as UTF-16 code units because ECMAScript strings may
//! contain lone surrogates (e.g. `"\uD800"`). Frequently compared names
//! (keywords, `eval`, `arguments`, …) are pre-interned at fixed indices so
//! they are available as constants such as [`Atom::EVAL`].

use std::collections::HashMap;
use std::fmt;
use std::hash::{BuildHasherDefault, Hasher};
use std::rc::Rc;

/// An interned string. Compare atoms from the same [`Interner`] by value.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Atom(u32);

impl fmt::Debug for Atom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match KNOWN.get(self.0 as usize) {
            Some(s) => write!(f, "Atom({s:?})"),
            None => write!(f, "Atom(#{})", self.0),
        }
    }
}

impl Atom {
    /// The atom's index in its interner.
    pub fn index(self) -> u32 {
        self.0
    }

    /// Whether this is a `ReservedWord` other than the strict-mode-only ones
    /// ([§12.7.2](https://tc39.es/ecma262/#sec-keywords-and-reserved-words)).
    pub fn is_reserved_word(self) -> bool {
        self.0 < Atom::IMPLEMENTS.0
    }

    /// Whether this is reserved only in strict mode code
    /// (`implements` … `yield`, including `let` and `static`).
    pub fn is_strict_reserved_word(self) -> bool {
        (Atom::IMPLEMENTS.0..=Atom::YIELD.0).contains(&self.0)
    }
}

macro_rules! known_atoms {
    ($($id:ident => $s:literal),* $(,)?) => {
        #[allow(non_camel_case_types, clippy::upper_case_acronyms)]
        #[repr(u32)]
        enum Known { $($id),* }
        #[allow(missing_docs)]
        impl Atom {
            $(pub const $id: Atom = Atom(Known::$id as u32);)*
        }
        const KNOWN: &[&str] = &[$($s),*];
    };
}

known_atoms! {
    // ReservedWord (always reserved). Keep in sync with `Atom::is_reserved_word`.
    BREAK => "break", CASE => "case", CATCH => "catch", CLASS => "class", CONST => "const",
    CONTINUE => "continue", DEBUGGER => "debugger", DEFAULT => "default", DELETE => "delete",
    DO => "do", ELSE => "else", ENUM => "enum", EXPORT => "export", EXTENDS => "extends",
    FALSE => "false", FINALLY => "finally", FOR => "for", FUNCTION => "function", IF => "if",
    IMPORT => "import", IN => "in", INSTANCEOF => "instanceof", NEW => "new", NULL => "null",
    RETURN => "return", SUPER => "super", SWITCH => "switch", THIS => "this", THROW => "throw",
    TRUE => "true", TRY => "try", TYPEOF => "typeof", VAR => "var", VOID => "void",
    WHILE => "while", WITH => "with",
    // Reserved in strict mode code only.
    IMPLEMENTS => "implements", INTERFACE => "interface", PACKAGE => "package",
    PRIVATE => "private", PROTECTED => "protected", PUBLIC => "public", LET => "let",
    STATIC => "static", YIELD => "yield",
    // Contextual names.
    AWAIT => "await", ASYNC => "async", OF => "of", GET => "get", SET => "set",
    TARGET => "target", META => "meta", EVAL => "eval", ARGUMENTS => "arguments",
    CONSTRUCTOR => "constructor", PROTOTYPE => "prototype", PROTO => "__proto__",
    AS => "as", FROM => "from", USING => "using", SOURCE => "source", DEFER => "defer", STAR_DEFAULT => "*default*",
    EMPTY => "", HASH_CONSTRUCTOR => "#constructor",
    // Property names the scope analysis recognizes (`arguments.length`,
    // `f.apply(x, arguments)`).
    LENGTH => "length", APPLY => "apply",
}

/// A fast non-cryptographic hasher (FxHash) for the parser's tables.
#[derive(Default)]
pub(crate) struct FxHasher(u64);

impl Hasher for FxHasher {
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x51_7c_c1_b7_27_22_0a_95;
        let (chunks, rest) = bytes.as_chunks::<8>();
        for c in chunks {
            let v = u64::from_le_bytes(*c);
            self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(K);
        }
        for &b in rest {
            self.0 = (self.0.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
        }
    }

    fn write_usize(&mut self, n: usize) {
        self.write(&(n as u64).to_le_bytes());
    }

    fn write_u32(&mut self, n: u32) {
        const K: u64 = 0x51_7c_c1_b7_27_22_0a_95;
        self.0 = (self.0.rotate_left(5) ^ u64::from(n)).wrapping_mul(K);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

/// String table owning the contents of all [`Atom`]s of one parse (each
/// string is allocated once and shared by the map and the list).
pub struct Interner {
    map: HashMap<Rc<[u16]>, Atom, BuildHasherDefault<FxHasher>>,
    strings: Vec<Rc<[u16]>>,
}

impl Interner {
    /// Approximate bytes held by the interned strings and the table.
    pub fn heap_bytes(&self) -> usize {
        let strings: usize = self.strings.iter().map(|s| 16 + s.len() * 2).sum();
        strings + self.strings.capacity() * 16 + self.map.capacity() * 24
    }

    /// Drops up to `n` entries (see [`crate::Program::release_some`]):
    /// the map's (which only share the strings), then the strings
    /// themselves. Returns whether the table is released.
    pub(crate) fn release_some(&mut self, n: &mut usize) -> bool {
        if !self.map.is_empty() {
            let k = (*n).min(self.map.len());
            // Removes `k` entries; the others stay when the iterator is
            // dropped.
            self.map.extract_if(|_, _| true).take(k).for_each(drop);
            *n -= k;
            if !self.map.is_empty() || *n == 0 {
                return false;
            }
        }
        if self.map.capacity() > 0 {
            if *n == 0 {
                return false;
            }
            self.map = HashMap::default();
            *n -= 1;
        }
        crate::release_tail(&mut self.strings, n)
    }
}

impl fmt::Debug for Interner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Interner")
            .field("len", &self.strings.len())
            .finish()
    }
}

impl Default for Interner {
    fn default() -> Self {
        Self::new()
    }
}

impl Interner {
    /// Creates an interner pre-filled with the well-known atoms.
    pub fn new() -> Self {
        let mut i = Interner {
            map: HashMap::default(),
            strings: Vec::new(),
        };
        let mut buf = Vec::new();
        for s in KNOWN {
            buf.clear();
            buf.extend(s.encode_utf16());
            i.intern_utf16(&buf);
        }
        i
    }

    /// Interns UTF-16 code units.
    pub fn intern_utf16(&mut self, units: &[u16]) -> Atom {
        if let Some(&a) = self.map.get(units) {
            return a;
        }
        let atom = Atom(u32::try_from(self.strings.len()).expect("fewer than 2^32 atoms"));
        let shared: Rc<[u16]> = units.into();
        self.strings.push(shared.clone());
        self.map.insert(shared, atom);
        atom
    }

    /// Interns a Rust string.
    pub fn intern(&mut self, s: &str) -> Atom {
        let buf: Vec<u16> = s.encode_utf16().collect();
        self.intern_utf16(&buf)
    }

    /// Interns an ASCII-only byte string without allocating on hits.
    pub(crate) fn intern_ascii(&mut self, s: &[u8], scratch: &mut Vec<u16>) -> Atom {
        scratch.clear();
        scratch.extend(s.iter().map(|&b| u16::from(b)));
        self.intern_utf16(scratch)
    }

    /// Returns the UTF-16 contents of `atom`.
    pub fn get(&self, atom: Atom) -> &[u16] {
        &self.strings[atom.0 as usize]
    }

    /// Returns the contents of `atom` as a Rust string (lone surrogates
    /// become U+FFFD).
    pub fn to_string_lossy(&self, atom: Atom) -> String {
        String::from_utf16_lossy(self.get(atom))
    }

    /// Number of interned strings.
    pub fn len(&self) -> usize {
        self.strings.len()
    }

    /// Always false: the well-known atoms are always present.
    pub fn is_empty(&self) -> bool {
        self.strings.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_atoms_are_fixed() {
        let mut i = Interner::new();
        assert_eq!(i.intern("eval"), Atom::EVAL);
        assert_eq!(i.intern("with"), Atom::WITH);
        assert!(Atom::WITH.is_reserved_word());
        assert!(!Atom::LET.is_reserved_word());
        assert!(Atom::LET.is_strict_reserved_word());
        assert!(!Atom::AWAIT.is_strict_reserved_word());
        let x = i.intern("x");
        assert_eq!(i.intern("x"), x);
        assert_eq!(i.to_string_lossy(x), "x");
    }
}
