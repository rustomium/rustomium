//! `application/x-www-form-urlencoded` parsing and serialization.
//!
//! Spec: <https://url.spec.whatwg.org/#application/x-www-form-urlencoded>.

use crate::percent::{self, EncodeSet};

/// The `application/x-www-form-urlencoded` parser.
///
/// <https://url.spec.whatwg.org/#concept-urlencoded-parser>
pub fn parse(input: &[u8]) -> Vec<(String, String)> {
    let decode = |bytes: &[u8]| {
        let replaced: Vec<u8> = bytes
            .iter()
            .map(|&b| if b == b'+' { b' ' } else { b })
            .collect();
        String::from_utf8_lossy(&percent::percent_decode(&replaced)).into_owned()
    };
    input
        .split(|&b| b == b'&')
        .filter(|seq| !seq.is_empty())
        .map(|seq| {
            let (name, value) = match seq.iter().position(|&b| b == b'=') {
                Some(i) => (&seq[..i], &seq[i + 1..]),
                None => (seq, &[][..]),
            };
            (decode(name), decode(value))
        })
        .collect()
}

/// The `application/x-www-form-urlencoded` serializer (UTF-8).
///
/// <https://url.spec.whatwg.org/#concept-urlencoded-serializer>
pub fn serialize<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let mut out = String::new();
    for (name, value) in pairs {
        if !out.is_empty() {
            out.push('&');
        }
        out.push_str(&percent::percent_encode_bytes(
            name.as_bytes(),
            EncodeSet::FormUrlencoded,
            true,
        ));
        out.push('=');
        out.push_str(&percent::percent_encode_bytes(
            value.as_bytes(),
            EncodeSet::FormUrlencoded,
            true,
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let pairs = parse(b"a=1&&b=x+y%26z&c&=e&%FF=%zz");
        assert_eq!(
            pairs,
            vec![
                ("a".into(), "1".into()),
                ("b".into(), "x y&z".into()),
                ("c".into(), String::new()),
                (String::new(), "e".into()),
                ("\u{FFFD}".into(), "%zz".into()),
            ]
        );
        assert_eq!(
            serialize([("a b", "€~*"), ("x", "=&")]),
            "a+b=%E2%82%AC%7E*&x=%3D%26"
        );
    }
}
