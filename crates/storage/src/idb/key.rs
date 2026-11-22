//! IndexedDB keys in an order-preserving binary encoding.
//!
//! Keys travel between the renderer and the storage service, and are stored
//! in SQLite, in an encoding whose byte order (`memcmp`, which is how SQLite
//! compares BLOBs) is the IndexedDB key order
//! (<https://w3c.github.io/IndexedDB/#compare-two-keys>): numbers < dates <
//! strings < binary < arrays, each compared by value. The script side
//! (`storage.js` in `rustomium-bindings`) produces the same encoding.
//!
//! | Key | Encoding |
//! |---|---|
//! | number | `0x10`, 8 bytes (IEEE 754 bits, sign-flipped, big endian) |
//! | date | `0x20`, 8 bytes (time value, as a number) |
//! | string | `0x30`, per UTF-16 code unit `0x01 hi lo`, then `0x00` |
//! | binary | `0x40`, per byte `0x01 b`, then `0x00` |
//! | array | `0x50`, the encoded elements, then `0x00` |
//!
//! `-0` is encoded as `+0` (they are equal keys); NaN is not a valid key.

/// Type tag of number keys.
pub const NUMBER: u8 = 0x10;
/// Type tag of date keys.
pub const DATE: u8 = 0x20;
/// Type tag of string keys.
pub const STRING: u8 = 0x30;
/// Type tag of binary keys.
pub const BINARY: u8 = 0x40;
/// Type tag of array keys.
pub const ARRAY: u8 = 0x50;

/// Deepest array nesting accepted in a key.
pub const MAX_DEPTH: usize = 128;
/// Largest encoded key accepted.
pub const MAX_KEY_BYTES: usize = 4 * 1024 * 1024;

/// A decoded key (used by tests and for key generator bookkeeping).
#[derive(Debug, Clone, PartialEq)]
pub enum Key {
    /// A number.
    Number(f64),
    /// A date (time value in ms).
    Date(f64),
    /// A string (UTF-16 code units).
    String(Vec<u16>),
    /// A byte sequence.
    Binary(Vec<u8>),
    /// An array of keys.
    Array(Vec<Key>),
}

fn push_f64(out: &mut Vec<u8>, v: f64) {
    let v = if v == 0.0 { 0.0 } else { v };
    let bits = v.to_bits();
    let ordered = if bits >> 63 == 1 {
        !bits
    } else {
        bits | (1 << 63)
    };
    out.extend_from_slice(&ordered.to_be_bytes());
}

fn read_f64(b: &[u8]) -> f64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[..8]);
    let ordered = u64::from_be_bytes(a);
    let bits = if ordered >> 63 == 1 {
        ordered & !(1 << 63)
    } else {
        !ordered
    };
    f64::from_bits(bits)
}

impl Key {
    /// Appends the encoding of `self` to `out`.
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            Key::Number(n) => {
                out.push(NUMBER);
                push_f64(out, *n);
            }
            Key::Date(n) => {
                out.push(DATE);
                push_f64(out, *n);
            }
            Key::String(s) => {
                out.push(STRING);
                for u in s {
                    out.push(1);
                    out.extend_from_slice(&u.to_be_bytes());
                }
                out.push(0);
            }
            Key::Binary(b) => {
                out.push(BINARY);
                for byte in b {
                    out.push(1);
                    out.push(*byte);
                }
                out.push(0);
            }
            Key::Array(items) => {
                out.push(ARRAY);
                for k in items {
                    k.encode_into(out);
                }
                out.push(0);
            }
        }
    }

    /// The encoding of `self`.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(&mut out);
        out
    }

    /// A number key.
    pub fn number(n: f64) -> Vec<u8> {
        Key::Number(n).encode()
    }

    /// A string key from Rust text.
    pub fn string(s: &str) -> Vec<u8> {
        Key::String(s.encode_utf16().collect()).encode()
    }
}

/// Parses one key at the start of `b`; returns it and the bytes used.
fn parse(b: &[u8], depth: usize) -> Option<(Key, usize)> {
    if depth > MAX_DEPTH {
        return None;
    }
    let tag = *b.first()?;
    match tag {
        NUMBER | DATE => {
            let v = read_f64(b.get(1..9)?);
            if v.is_nan() {
                return None;
            }
            Some((
                if tag == NUMBER {
                    Key::Number(v)
                } else {
                    Key::Date(v)
                },
                9,
            ))
        }
        STRING => {
            let mut i = 1;
            let mut s = Vec::new();
            loop {
                match *b.get(i)? {
                    0 => return Some((Key::String(s), i + 1)),
                    1 => {
                        let hi = *b.get(i + 1)?;
                        let lo = *b.get(i + 2)?;
                        s.push(u16::from_be_bytes([hi, lo]));
                        i += 3;
                    }
                    _ => return None,
                }
            }
        }
        BINARY => {
            let mut i = 1;
            let mut v = Vec::new();
            loop {
                match *b.get(i)? {
                    0 => return Some((Key::Binary(v), i + 1)),
                    1 => {
                        v.push(*b.get(i + 1)?);
                        i += 2;
                    }
                    _ => return None,
                }
            }
        }
        ARRAY => {
            let mut i = 1;
            let mut items = Vec::new();
            loop {
                if *b.get(i)? == 0 {
                    return Some((Key::Array(items), i + 1));
                }
                let (k, used) = parse(&b[i..], depth + 1)?;
                items.push(k);
                i += used;
            }
        }
        _ => None,
    }
}

/// Decodes a complete key (`None` if malformed or with trailing bytes).
pub fn decode(b: &[u8]) -> Option<Key> {
    if b.len() > MAX_KEY_BYTES {
        return None;
    }
    match parse(b, 0)? {
        (k, used) if used == b.len() => Some(k),
        _ => None,
    }
}

/// Whether `b` is a well-formed key encoding.
pub fn is_valid(b: &[u8]) -> bool {
    decode(b).is_some()
}

/// The value of a number key.
pub fn as_number(b: &[u8]) -> Option<f64> {
    (b.len() == 9 && b[0] == NUMBER).then(|| read_f64(&b[1..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(x: &str) -> Key {
        Key::String(x.encode_utf16().collect())
    }

    #[test]
    fn order_matches_indexeddb() {
        let keys = [
            Key::Number(f64::NEG_INFINITY),
            Key::Number(-1e300),
            Key::Number(-1.0),
            Key::Number(-0.5),
            Key::Number(0.0),
            Key::Number(1e-300),
            Key::Number(1.0),
            Key::Number(2.0),
            Key::Number(f64::INFINITY),
            Key::Date(-1.0),
            Key::Date(0.0),
            Key::Date(1.0),
            s(""),
            s("\0"),
            s("a"),
            s("a\0"),
            s("ab"),
            s("b"),
            Key::String(vec![0xD800]),
            Key::String(vec![0xFFFF]),
            Key::Binary(vec![]),
            Key::Binary(vec![0]),
            Key::Binary(vec![0, 0]),
            Key::Binary(vec![1]),
            Key::Binary(vec![255]),
            Key::Array(vec![]),
            Key::Array(vec![Key::Number(0.0)]),
            Key::Array(vec![Key::Number(0.0), Key::Number(0.0)]),
            Key::Array(vec![Key::Number(1.0)]),
            Key::Array(vec![s("")]),
            Key::Array(vec![Key::Array(vec![])]),
        ];
        let encoded: Vec<Vec<u8>> = keys.iter().map(Key::encode).collect();
        for i in 1..encoded.len() {
            assert!(
                encoded[i - 1] < encoded[i],
                "{:?} < {:?}",
                keys[i - 1],
                keys[i]
            );
        }
        for (k, e) in keys.iter().zip(&encoded) {
            assert_eq!(decode(e).as_ref(), Some(k));
        }
    }

    #[test]
    fn negative_zero_equals_zero() {
        assert_eq!(Key::Number(-0.0).encode(), Key::Number(0.0).encode());
    }

    #[test]
    fn rejects_malformed() {
        assert!(decode(&[]).is_none());
        assert!(decode(&[NUMBER, 1, 2]).is_none());
        assert!(decode(&[STRING, 1, 0]).is_none());
        assert!(decode(&[STRING, 2, 0]).is_none());
        assert!(decode(&[0x99]).is_none());
        let mut nan = vec![NUMBER];
        push_f64(&mut nan, f64::NAN);
        assert!(decode(&nan).is_none());
        assert!(decode(&[ARRAY]).is_none());
        let mut trailing = Key::Number(1.0).encode();
        trailing.push(0);
        assert!(decode(&trailing).is_none());
        // Deep nesting is refused, not a stack overflow.
        let mut deep = vec![ARRAY; 100_000];
        deep.extend(vec![0; 100_000]);
        assert!(decode(&deep).is_none());
    }

    #[test]
    fn numbers() {
        assert_eq!(as_number(&Key::number(42.5)), Some(42.5));
        assert_eq!(as_number(&Key::string("x")), None);
    }
}
