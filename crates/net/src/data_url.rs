//! `data:` URLs. Spec: <https://fetch.spec.whatwg.org/#data-urls>.

use rustomium_url::Url;
use rustomium_url::percent::percent_decode;

use crate::mime::MimeType;

/// The result of processing a `data:` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataUrl {
    /// The MIME type (defaults to `text/plain;charset=US-ASCII`).
    pub mime_type: MimeType,
    /// The decoded body.
    pub body: Vec<u8>,
}

/// The `data:` URL processor. Returns `None` on failure.
///
/// <https://fetch.spec.whatwg.org/#data-url-processor>
pub fn process(url: &Url) -> Option<DataUrl> {
    if url.scheme() != "data" {
        return None;
    }
    let input = url.serialize(true);
    let input = &input["data:".len()..];
    let comma = input.find(',')?;
    let mut mime_type = input[..comma]
        .trim_matches(|c: char| c.is_ascii_whitespace())
        .to_owned();
    let encoded_body = &input[comma + 1..];
    let mut body = percent_decode(encoded_body.as_bytes());

    // Ends with ';', then zero or more U+0020, then "base64" (any case).
    if let Some(stripped) = strip_base64_suffix(&mime_type) {
        // Isomorphic decode: each byte is one code point.
        let string_body: String = body.iter().map(|&b| char::from(b)).collect();
        body = forgiving_base64_decode(&string_body)?;
        mime_type = stripped;
    }
    if mime_type.starts_with(';') {
        mime_type.insert_str(0, "text/plain");
    }
    let mime_type = MimeType::parse(&mime_type).unwrap_or_else(|| MimeType {
        type_: "text".into(),
        subtype: "plain".into(),
        parameters: vec![("charset".into(), "US-ASCII".into())],
    });
    Some(DataUrl { mime_type, body })
}

/// If `mime` ends with `;` + spaces + `base64`, returns it with that suffix removed.
fn strip_base64_suffix(mime: &str) -> Option<String> {
    let len = mime.len();
    if len < 6 || !mime.is_char_boundary(len - 6) || !mime[len - 6..].eq_ignore_ascii_case("base64")
    {
        return None;
    }
    let rest = mime[..len - 6].trim_end_matches(' ');
    rest.strip_suffix(';').map(str::to_owned)
}

/// <https://infra.spec.whatwg.org/#forgiving-base64-decode>
pub fn forgiving_base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut data: Vec<u8> = Vec::with_capacity(input.len());
    for c in input.chars() {
        if matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' ') {
            continue;
        }
        if !c.is_ascii() {
            return None;
        }
        data.push(c as u8);
    }
    if data.len().is_multiple_of(4) {
        if data.ends_with(b"==") {
            data.truncate(data.len() - 2);
        } else if data.ends_with(b"=") {
            data.truncate(data.len() - 1);
        }
    }
    if data.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    let mut buffer: u32 = 0;
    let mut bits = 0;
    for &b in &data {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buffer = buffer << 6 | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(s: &str) -> Option<(String, Vec<u8>)> {
        process(&Url::parse(s).ok()?).map(|d| (d.mime_type.to_string(), d.body))
    }

    #[test]
    fn data_urls() {
        assert_eq!(
            run("data:,X"),
            Some(("text/plain;charset=US-ASCII".into(), b"X".to_vec()))
        );
        assert_eq!(
            run("data:text/html;base64,PGI+"),
            Some(("text/html".into(), b"<b>".to_vec()))
        );
        assert_eq!(
            run("data:;base64 ,YQ"),
            Some(("text/plain;charset=US-ASCII".into(), b"a".to_vec()))
        );
        assert_eq!(run("data:x/x;base64,a"), None);
        assert_eq!(run("data:text/plain"), None);
        assert_eq!(
            run("data:,%FF#frag"),
            Some(("text/plain;charset=US-ASCII".into(), vec![255]))
        );
    }

    #[test]
    fn base64() {
        assert_eq!(forgiving_base64_decode(" ab cd "), Some(vec![105, 183, 29]));
        assert_eq!(forgiving_base64_decode("ab=="), Some(vec![105]));
        assert_eq!(forgiving_base64_decode("ab="), None);
        assert_eq!(forgiving_base64_decode("a"), None);
        assert_eq!(forgiving_base64_decode(""), Some(vec![]));
    }
}
