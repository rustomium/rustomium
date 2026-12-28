//! Header lists. Spec: <https://fetch.spec.whatwg.org/#concept-header-list>.

use serde::{Deserialize, Serialize};

/// An ordered header list. Names are stored lowercase; values are bytes
/// (HTTP header values are not guaranteed to be UTF-8).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Headers {
    entries: Vec<(String, Vec<u8>)>,
}

/// <https://fetch.spec.whatwg.org/#header-name>: an RFC 9110 token.
pub fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(is_token_byte)
}

/// <https://fetch.spec.whatwg.org/#header-value>: no NUL, CR or LF, and no
/// leading or trailing HTTP whitespace.
pub fn is_valid_header_value(value: &[u8]) -> bool {
    !value.iter().any(|&b| matches!(b, 0 | b'\r' | b'\n'))
        && !value.first().is_some_and(|&b| b == b' ' || b == b'\t')
        && !value.last().is_some_and(|&b| b == b' ' || b == b'\t')
}

/// <https://mimesniff.spec.whatwg.org/#http-token-code-point>
pub(crate) fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

impl Headers {
    /// An empty list.
    pub fn new() -> Headers {
        Headers::default()
    }

    /// Appends a header (names are lowercased).
    pub fn append(&mut self, name: &str, value: impl Into<Vec<u8>>) {
        self.entries.push((name.to_ascii_lowercase(), value.into()));
    }

    /// Replaces all headers named `name` with one value.
    pub fn set(&mut self, name: &str, value: impl Into<Vec<u8>>) {
        self.remove(name);
        self.append(name, value);
    }

    /// Removes all headers named `name`.
    pub fn remove(&mut self, name: &str) {
        self.entries.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
    }

    /// Whether a header named `name` exists.
    pub fn contains(&self, name: &str) -> bool {
        self.entries
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case(name))
    }

    /// The first value of `name` as UTF-8, if any (lossy).
    pub fn get(&self, name: &str) -> Option<String> {
        self.get_bytes(name)
            .map(|v| String::from_utf8_lossy(v).into_owned())
    }

    /// The first value of `name` as raw bytes.
    pub fn get_bytes(&self, name: &str) -> Option<&[u8]> {
        self.entries
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_slice())
    }

    /// All values of `name`, in order.
    pub fn get_all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a [u8]> + 'a {
        self.entries
            .iter()
            .filter(move |(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_slice())
    }

    /// All values of `name` joined with `", "`, as Fetch's "get" does.
    /// <https://fetch.spec.whatwg.org/#concept-header-list-get>
    pub fn get_combined(&self, name: &str) -> Option<String> {
        let values: Vec<String> = self
            .get_all(name)
            .map(|v| String::from_utf8_lossy(v).into_owned())
            .collect();
        (!values.is_empty()).then(|| values.join(", "))
    }

    /// Whether the response asks that its type is not guessed.
    /// <https://fetch.spec.whatwg.org/#determine-nosniff>
    pub fn nosniff(&self) -> bool {
        self.get_combined("x-content-type-options")
            .and_then(|v| v.split(',').next().map(|s| s.trim().to_owned()))
            .is_some_and(|v| v.eq_ignore_ascii_case("nosniff"))
    }

    /// Iterates over `(name, value)` pairs in order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.entries.iter().map(|(n, v)| (n.as_str(), v.as_slice()))
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the list is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Total size of names and values in bytes.
    pub(crate) fn byte_size(&self) -> usize {
        self.entries.iter().map(|(n, v)| n.len() + v.len()).sum()
    }
}

impl<'a> FromIterator<(&'a str, &'a str)> for Headers {
    fn from_iter<I: IntoIterator<Item = (&'a str, &'a str)>>(iter: I) -> Headers {
        let mut h = Headers::new();
        for (n, v) in iter {
            h.append(n, v.as_bytes());
        }
        h
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_operations() {
        let mut h: Headers = [("Content-Type", "text/html"), ("Set-Cookie", "a=1")]
            .into_iter()
            .collect();
        h.append("set-cookie", "b=2");
        assert_eq!(h.get("content-type").as_deref(), Some("text/html"));
        assert_eq!(h.get_combined("SET-COOKIE").as_deref(), Some("a=1, b=2"));
        h.set("Set-Cookie", "c");
        assert_eq!(h.get_all("set-cookie").count(), 1);
        h.remove("content-type");
        assert!(!h.contains("Content-Type"));
        assert!(is_valid_header_name("X-Foo"));
        assert!(!is_valid_header_name("bad name"));
        assert!(!is_valid_header_value(b"a\r\nb"));
        assert!(!is_valid_header_value(b" a"));
    }
}
