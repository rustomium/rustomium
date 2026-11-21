//! Percent-encoding and decoding.
//!
//! Spec: <https://url.spec.whatwg.org/#percent-encoded-bytes>.

/// A percent-encode set: which bytes are written as `%XX`.
///
/// Every set contains all non-ASCII bytes, so a set only needs to decide
/// for ASCII bytes. Each set is a superset of the one before it in the
/// spec's list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeSet {
    /// <https://url.spec.whatwg.org/#c0-control-percent-encode-set>
    C0Control,
    /// <https://url.spec.whatwg.org/#fragment-percent-encode-set>
    Fragment,
    /// <https://url.spec.whatwg.org/#query-percent-encode-set>
    Query,
    /// <https://url.spec.whatwg.org/#special-query-percent-encode-set>
    SpecialQuery,
    /// <https://url.spec.whatwg.org/#path-percent-encode-set>
    Path,
    /// <https://url.spec.whatwg.org/#userinfo-percent-encode-set>
    Userinfo,
    /// <https://url.spec.whatwg.org/#component-percent-encode-set>
    Component,
    /// <https://url.spec.whatwg.org/#application-x-www-form-urlencoded-percent-encode-set>
    FormUrlencoded,
}

impl EncodeSet {
    /// Whether `byte` must be percent-encoded in this set.
    pub fn contains(self, byte: u8) -> bool {
        if !(0x20..=0x7E).contains(&byte) {
            return true;
        }
        match self {
            EncodeSet::C0Control => false,
            EncodeSet::Fragment => matches!(byte, b' ' | b'"' | b'<' | b'>' | b'`'),
            EncodeSet::Query => matches!(byte, b' ' | b'"' | b'#' | b'<' | b'>'),
            EncodeSet::SpecialQuery => EncodeSet::Query.contains(byte) || byte == b'\'',
            EncodeSet::Path => {
                EncodeSet::Query.contains(byte) || matches!(byte, b'?' | b'^' | b'`' | b'{' | b'}')
            }
            EncodeSet::Userinfo => {
                EncodeSet::Path.contains(byte)
                    || matches!(byte, b'/' | b':' | b';' | b'=' | b'@' | b'['..=b']' | b'|')
            }
            EncodeSet::Component => {
                EncodeSet::Userinfo.contains(byte) || matches!(byte, b'$'..=b'&' | b'+' | b',')
            }
            EncodeSet::FormUrlencoded => {
                EncodeSet::Component.contains(byte) || matches!(byte, b'!' | b'\''..=b')' | b'~')
            }
        }
    }
}

const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// Appends `%XX` for `byte` to `out`.
pub(crate) fn push_percent_byte(out: &mut String, byte: u8) {
    out.push('%');
    out.push(HEX[usize::from(byte >> 4)] as char);
    out.push(HEX[usize::from(byte & 0xF)] as char);
}

/// UTF-8 percent-encodes one code point and appends it to `out`.
///
/// <https://url.spec.whatwg.org/#utf-8-percent-encode>
pub(crate) fn encode_char(out: &mut String, c: char, set: EncodeSet) {
    if c.is_ascii() {
        let b = c as u8;
        if set.contains(b) {
            push_percent_byte(out, b);
        } else {
            out.push(c);
        }
    } else {
        let mut buf = [0; 4];
        for &b in c.encode_utf8(&mut buf).as_bytes() {
            push_percent_byte(out, b);
        }
    }
}

/// UTF-8 percent-encodes `input` with `set`.
///
/// <https://url.spec.whatwg.org/#string-utf-8-percent-encode>
pub fn utf8_percent_encode(input: &str, set: EncodeSet) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        encode_char(&mut out, c, set);
    }
    out
}

/// Percent-encodes arbitrary bytes with `set`. With `space_as_plus`, 0x20
/// becomes `+` (the `application/x-www-form-urlencoded` convention).
///
/// <https://url.spec.whatwg.org/#string-percent-encode-after-encoding>
pub fn percent_encode_bytes(input: &[u8], set: EncodeSet, space_as_plus: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input {
        if space_as_plus && b == b' ' {
            out.push('+');
        } else if set.contains(b) {
            push_percent_byte(&mut out, b);
        } else {
            out.push(b as char);
        }
    }
    out
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-decodes a byte sequence. Invalid `%` sequences are kept as is.
///
/// <https://url.spec.whatwg.org/#percent-decode>
pub fn percent_decode(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let b = input[i];
        if b == b'%'
            && let (Some(hi), Some(lo)) = (
                input.get(i + 1).copied().and_then(hex_value),
                input.get(i + 2).copied().and_then(hex_value),
            )
        {
            out.push(hi << 4 | lo);
            i += 3;
            continue;
        }
        out.push(b);
        i += 1;
    }
    out
}

/// Percent-decodes a string and decodes the result as UTF-8, replacing
/// invalid sequences with U+FFFD.
pub fn percent_decode_str(input: &str) -> String {
    String::from_utf8_lossy(&percent_decode(input.as_bytes())).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_nest() {
        let order = [
            EncodeSet::C0Control,
            EncodeSet::Fragment,
            EncodeSet::Query,
            EncodeSet::SpecialQuery,
            EncodeSet::Path,
            EncodeSet::Userinfo,
            EncodeSet::Component,
            EncodeSet::FormUrlencoded,
        ];
        for b in 0..=255u8 {
            if order[0].contains(b) {
                assert!(order.iter().all(|s| s.contains(b)), "{b}");
            }
        }
        assert!(EncodeSet::Path.contains(b'^'));
        assert!(!EncodeSet::Path.contains(b'/'));
        assert!(EncodeSet::Userinfo.contains(b'/'));
        assert!(!EncodeSet::FormUrlencoded.contains(b'*'));
    }

    #[test]
    fn encode_and_decode() {
        assert_eq!(
            utf8_percent_encode("a b€", EncodeSet::Path),
            "a%20b%E2%82%AC"
        );
        assert_eq!(percent_decode(b"%41%4g%"), b"A%4g%");
        assert_eq!(percent_decode_str("%E2%82%AC%FF"), "€\u{FFFD}");
        assert_eq!(
            percent_encode_bytes(b"a b&", EncodeSet::FormUrlencoded, true),
            "a+b%26"
        );
    }
}
