//! Generates `src/tokenizer/entities.rs`, the named character reference table,
//! from the WHATWG `entities.json`.
//!
//! ```sh
//! curl -o entities.json https://html.spec.whatwg.org/entities.json
//! cargo run -p rustomium-html-parser --example gen_entities -- entities.json
//! ```
//!
//! An optional second argument overrides the output path. The JSON parser
//! below is intentionally minimal: it accepts the subset of JSON that
//! `entities.json` uses (objects, arrays, strings, non-negative integers).

use std::fmt::Write as _;
use std::process::ExitCode;

const DEFAULT_OUTPUT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/tokenizer/entities.rs");

#[derive(Debug)]
enum Json {
    Object(Vec<(String, Json)>),
    Array(Vec<Json>),
    String(String),
    Number(u64),
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Parser<'_> {
    fn skip_ws(&mut self) {
        while self
            .bytes
            .get(self.pos)
            .is_some_and(u8::is_ascii_whitespace)
        {
            self.pos += 1;
        }
    }

    fn expect(&mut self, b: u8) -> Result<(), String> {
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b) {
            self.pos += 1;
            Ok(())
        } else {
            Err(format!("expected {:?} at byte {}", b as char, self.pos))
        }
    }

    fn value(&mut self) -> Result<Json, String> {
        self.skip_ws();
        match self.bytes.get(self.pos) {
            Some(b'{') => {
                self.pos += 1;
                let mut members = Vec::new();
                self.skip_ws();
                if self.bytes.get(self.pos) == Some(&b'}') {
                    self.pos += 1;
                    return Ok(Json::Object(members));
                }
                loop {
                    self.skip_ws();
                    let Json::String(key) = self.value()? else {
                        return Err(format!("expected object key at byte {}", self.pos));
                    };
                    self.expect(b':')?;
                    members.push((key, self.value()?));
                    self.skip_ws();
                    match self.bytes.get(self.pos) {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(Json::Object(members));
                        }
                        _ => return Err(format!("bad object at byte {}", self.pos)),
                    }
                }
            }
            Some(b'[') => {
                self.pos += 1;
                let mut items = Vec::new();
                self.skip_ws();
                if self.bytes.get(self.pos) == Some(&b']') {
                    self.pos += 1;
                    return Ok(Json::Array(items));
                }
                loop {
                    items.push(self.value()?);
                    self.skip_ws();
                    match self.bytes.get(self.pos) {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(Json::Array(items));
                        }
                        _ => return Err(format!("bad array at byte {}", self.pos)),
                    }
                }
            }
            Some(b'"') => {
                self.pos += 1;
                let mut s = String::new();
                let mut units: Vec<u16> = Vec::new();
                loop {
                    let Some(&b) = self.bytes.get(self.pos) else {
                        return Err("unterminated string".into());
                    };
                    // Flush pending UTF-16 units (from `\u` escapes, which
                    // may form surrogate pairs) before anything else.
                    if (b != b'\\' || self.bytes.get(self.pos + 1) != Some(&b'u'))
                        && !units.is_empty()
                    {
                        s.push_str(&String::from_utf16_lossy(&units));
                        units.clear();
                    }
                    match b {
                        b'"' => {
                            self.pos += 1;
                            return Ok(Json::String(s));
                        }
                        b'\\' => {
                            let esc = *self.bytes.get(self.pos + 1).ok_or("bad escape")?;
                            self.pos += 2;
                            match esc {
                                b'u' => {
                                    let hex = self
                                        .bytes
                                        .get(self.pos..self.pos + 4)
                                        .and_then(|h| std::str::from_utf8(h).ok())
                                        .and_then(|h| u16::from_str_radix(h, 16).ok())
                                        .ok_or("bad \\u escape")?;
                                    units.push(hex);
                                    self.pos += 4;
                                }
                                b'n' => s.push('\n'),
                                b't' => s.push('\t'),
                                b'r' => s.push('\r'),
                                b'b' => s.push('\u{8}'),
                                b'f' => s.push('\u{c}'),
                                other => s.push(other as char),
                            }
                        }
                        _ => {
                            let rest = std::str::from_utf8(&self.bytes[self.pos..])
                                .map_err(|e| e.to_string())?;
                            let c = rest.chars().next().ok_or("unterminated string")?;
                            s.push(c);
                            self.pos += c.len_utf8();
                        }
                    }
                }
            }
            Some(b'0'..=b'9') => {
                let start = self.pos;
                while self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
                    self.pos += 1;
                }
                std::str::from_utf8(&self.bytes[start..self.pos])
                    .ok()
                    .and_then(|n| n.parse().ok())
                    .map(Json::Number)
                    .ok_or_else(|| format!("bad number at byte {start}"))
            }
            _ => Err(format!("unexpected input at byte {}", self.pos)),
        }
    }
}

fn escape(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            ' '..='~' => out.push(c),
            _ => {
                let _ = write!(out, "\\u{{{:x}}}", u32::from(c));
            }
        }
    }
    out
}

fn generate(json: &str) -> Result<String, String> {
    let mut parser = Parser {
        bytes: json.as_bytes(),
        pos: 0,
    };
    let Json::Object(members) = parser.value()? else {
        return Err("top level is not an object".into());
    };
    let mut entries = Vec::with_capacity(members.len());
    for (key, value) in members {
        let name = key
            .strip_prefix('&')
            .ok_or_else(|| format!("{key}: name does not start with '&'"))?;
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b';') {
            return Err(format!("{key}: unexpected characters in name"));
        }
        let Json::Object(fields) = value else {
            return Err(format!("{key}: value is not an object"));
        };
        let codepoints = fields
            .iter()
            .find(|(k, _)| k == "codepoints")
            .and_then(|(_, v)| match v {
                Json::Array(items) => Some(items),
                _ => None,
            })
            .ok_or_else(|| format!("{key}: missing codepoints"))?;
        let mut chars = String::new();
        for cp in codepoints {
            let Json::Number(n) = cp else {
                return Err(format!("{key}: codepoint is not a number"));
            };
            let c = u32::try_from(*n)
                .ok()
                .and_then(char::from_u32)
                .ok_or_else(|| format!("{key}: invalid codepoint {n}"))?;
            chars.push(c);
        }
        if chars.is_empty() || chars.chars().count() > 2 {
            return Err(format!("{key}: expected one or two code points"));
        }
        entries.push((name.to_owned(), chars));
    }
    entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    entries.dedup_by(|a, b| a.0 == b.0);
    let longest = entries.iter().map(|(n, _)| n.len()).max().unwrap_or(0);

    let mut out = String::new();
    out.push_str(
        "//! Named character references.\n\
         //!\n\
         //! GENERATED FILE — do not edit. Regenerate with\n\
         //! `cargo run -p rustomium-html-parser --example gen_entities -- entities.json`.\n\
         //!\n\
         //! Source: <https://html.spec.whatwg.org/entities.json>, part of the HTML\n\
         //! Standard (<https://html.spec.whatwg.org/multipage/named-characters.html>).\n\
         //! Copyright © WHATWG (Apple, Google, Mozilla, Microsoft). Licensed under the\n\
         //! Creative Commons Attribution 4.0 International License (CC BY 4.0,\n\
         //! <https://creativecommons.org/licenses/by/4.0/>). The data was converted\n\
         //! into a sorted Rust table; names omit the leading `&`.\n\n",
    );
    let _ = writeln!(
        out,
        "/// Length in bytes of the longest name (including a trailing `;`)."
    );
    let _ = writeln!(out, "pub(crate) const LONGEST_NAME: usize = {longest};\n");
    let _ = writeln!(
        out,
        "/// `(name, replacement)` pairs, sorted by the bytes of `name`."
    );
    out.push_str("#[rustfmt::skip]\n");
    let _ = writeln!(
        out,
        "pub(crate) static NAMED_CHARACTER_REFERENCES: [(&str, &str); {}] = [",
        entries.len()
    );
    for (name, chars) in &entries {
        let _ = writeln!(out, "    (\"{name}\", \"{}\"),", escape(chars));
    }
    out.push_str("];\n");
    Ok(out)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(input) = args.first() else {
        eprintln!("usage: gen_entities <entities.json> [output.rs]");
        return ExitCode::FAILURE;
    };
    let output = args.get(1).map_or(DEFAULT_OUTPUT, String::as_str);
    let result = std::fs::read_to_string(input)
        .map_err(|e| format!("cannot read {input}: {e}"))
        .and_then(|json| generate(&json))
        .and_then(|code| {
            std::fs::write(output, code).map_err(|e| format!("cannot write {output}: {e}"))
        });
    match result {
        Ok(()) => {
            eprintln!("wrote {output}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("gen_entities: {e}");
            ExitCode::FAILURE
        }
    }
}
