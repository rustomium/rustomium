//! MIME types. Spec: <https://mimesniff.spec.whatwg.org/#understanding-mime-types>.

use std::fmt;

use crate::headers::is_token_byte;

/// A parsed MIME type record. <https://mimesniff.spec.whatwg.org/#mime-type>
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MimeType {
    /// The type, lowercase (e.g. `text`).
    pub type_: String,
    /// The subtype, lowercase (e.g. `html`).
    pub subtype: String,
    /// Parameters in order; names lowercase, values as given.
    pub parameters: Vec<(String, String)>,
}

fn is_http_whitespace(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | ' ')
}

fn is_token(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii() && is_token_byte(c as u8))
}

/// <https://mimesniff.spec.whatwg.org/#http-quoted-string-token-code-point>
fn is_quoted_string_token(s: &str) -> bool {
    s.chars().all(|c| {
        c == '\t' || ('\u{20}'..='\u{7E}').contains(&c) || ('\u{80}'..='\u{FF}').contains(&c)
    })
}

/// <https://fetch.spec.whatwg.org/#collect-an-http-quoted-string> with
/// extract-value set. `pos` points at the opening `"`.
fn collect_quoted_string(input: &[char], pos: &mut usize) -> String {
    let mut value = String::new();
    *pos += 1;
    loop {
        while let Some(&c) = input.get(*pos) {
            if c == '"' || c == '\\' {
                break;
            }
            value.push(c);
            *pos += 1;
        }
        let Some(&quote_or_backslash) = input.get(*pos) else {
            break;
        };
        *pos += 1;
        if quote_or_backslash == '\\' {
            match input.get(*pos) {
                None => {
                    value.push('\\');
                    break;
                }
                Some(&c) => {
                    value.push(c);
                    *pos += 1;
                }
            }
        } else {
            break;
        }
    }
    value
}

impl MimeType {
    /// Parses a MIME type. <https://mimesniff.spec.whatwg.org/#parse-a-mime-type>
    pub fn parse(input: &str) -> Option<MimeType> {
        let input: Vec<char> = input.trim_matches(is_http_whitespace).chars().collect();
        let mut pos = 0;
        let collect = |pos: &mut usize, stop: &dyn Fn(char) -> bool| -> String {
            let start = *pos;
            while *pos < input.len() && !stop(input[*pos]) {
                *pos += 1;
            }
            input[start..*pos].iter().collect()
        };
        let type_ = collect(&mut pos, &|c| c == '/');
        if !is_token(&type_) || pos >= input.len() {
            return None;
        }
        pos += 1;
        let subtype = collect(&mut pos, &|c| c == ';');
        let subtype = subtype.trim_end_matches(is_http_whitespace).to_owned();
        if !is_token(&subtype) {
            return None;
        }
        let mut mime = MimeType {
            type_: type_.to_ascii_lowercase(),
            subtype: subtype.to_ascii_lowercase(),
            parameters: Vec::new(),
        };
        while pos < input.len() {
            pos += 1; // skip ';'
            while pos < input.len() && is_http_whitespace(input[pos]) {
                pos += 1;
            }
            let name = collect(&mut pos, &|c| c == ';' || c == '=').to_ascii_lowercase();
            if pos < input.len() {
                if input[pos] == ';' {
                    continue;
                }
                pos += 1; // skip '='
            }
            if pos >= input.len() {
                break;
            }
            let value = if input[pos] == '"' {
                let v = collect_quoted_string(&input, &mut pos);
                collect(&mut pos, &|c| c == ';');
                v
            } else {
                let v = collect(&mut pos, &|c| c == ';');
                let v = v.trim_end_matches(is_http_whitespace).to_owned();
                if v.is_empty() {
                    continue;
                }
                v
            };
            if is_token(&name)
                && is_quoted_string_token(&value)
                && !mime.parameters.iter().any(|(n, _)| *n == name)
            {
                mime.parameters.push((name, value));
            }
        }
        Some(mime)
    }

    /// `type/subtype`. <https://mimesniff.spec.whatwg.org/#mime-type-essence>
    pub fn essence(&self) -> String {
        format!("{}/{}", self.type_, self.subtype)
    }

    /// The value of parameter `name` (lowercase), if present.
    pub fn parameter(&self, name: &str) -> Option<&str> {
        self.parameters
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// <https://mimesniff.spec.whatwg.org/#serialize-a-mime-type>
impl fmt::Display for MimeType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.type_, self.subtype)?;
        for (name, value) in &self.parameters {
            write!(f, ";{name}=")?;
            if is_token(value) {
                f.write_str(value)?;
            } else {
                f.write_str("\"")?;
                for c in value.chars() {
                    if c == '"' || c == '\\' {
                        f.write_str("\\")?;
                    }
                    write!(f, "{c}")?;
                }
                f.write_str("\"")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round(s: &str) -> Option<String> {
        MimeType::parse(s).map(|m| m.to_string())
    }

    #[test]
    fn parse_and_serialize() {
        assert_eq!(
            round(" Text/HTML ; Charset=\"utf-8\" ").as_deref(),
            Some("text/html;charset=utf-8")
        );
        assert_eq!(
            round("text/plain;a=\"b\\\"c\";a=d").as_deref(),
            Some("text/plain;a=\"b\\\"c\"")
        );
        assert_eq!(
            round("text/plain;x;y=;z=1").as_deref(),
            Some("text/plain;z=1")
        );
        assert_eq!(
            round("text/plain;q=\"unterminated").as_deref(),
            Some("text/plain;q=unterminated")
        );
        assert_eq!(round("text/"), None);
        assert_eq!(round("/plain"), None);
        assert_eq!(round("text"), None);
        let m = MimeType::parse("text/css;charset=UTF-8").unwrap();
        assert_eq!(m.essence(), "text/css");
        assert_eq!(m.parameter("charset"), Some("UTF-8"));
    }
}
