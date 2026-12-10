//! The `font` attribute: CSS `font` shorthand parsing and serialization
//! (HTML §4.12.5.1.8 "Text styles").

use rustomium_text::{FontFamily, FontWeight, TextStyle};

/// A parsed `font` value.
#[derive(Clone, Debug, PartialEq)]
pub struct FontSpec {
    /// `italic` / `oblique`.
    pub italic: bool,
    /// `oblique` (serialized as such).
    pub oblique: bool,
    /// `small-caps`.
    pub small_caps: bool,
    /// Weight (100–900).
    pub weight: f32,
    /// Stretch keyword, if not `normal`.
    pub stretch: Option<&'static str>,
    /// Size in CSS px.
    pub size: f64,
    /// Families: (name, quoted, generic).
    pub families: Vec<Family>,
}

/// One `font-family` entry.
#[derive(Clone, Debug, PartialEq)]
pub struct Family {
    /// The name.
    pub name: String,
    /// It was given as a string.
    pub quoted: bool,
}

impl Default for FontSpec {
    /// `10px sans-serif`.
    fn default() -> Self {
        FontSpec {
            italic: false,
            oblique: false,
            small_caps: false,
            weight: 400.0,
            stretch: None,
            size: 10.0,
            families: vec![Family {
                name: "sans-serif".into(),
                quoted: false,
            }],
        }
    }
}

const GENERICS: &[&str] = &[
    "serif",
    "sans-serif",
    "cursive",
    "fantasy",
    "monospace",
    "system-ui",
    "ui-serif",
    "ui-sans-serif",
    "ui-monospace",
    "ui-rounded",
    "math",
    "emoji",
    "fangsong",
];

const STRETCHES: &[&str] = &[
    "ultra-condensed",
    "extra-condensed",
    "condensed",
    "semi-condensed",
    "semi-expanded",
    "expanded",
    "extra-expanded",
    "ultra-expanded",
];

fn fmt_num(v: f64) -> String {
    if v == v.trunc() && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        let s = format!("{v:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

impl FontSpec {
    /// Serializes as the `font` getter returns it.
    pub fn serialize(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.oblique {
            parts.push("oblique".into());
        } else if self.italic {
            parts.push("italic".into());
        }
        if self.small_caps {
            parts.push("small-caps".into());
        }
        if self.weight != 400.0 {
            parts.push(if self.weight == 700.0 {
                "bold".into()
            } else {
                fmt_num(f64::from(self.weight))
            });
        }
        if let Some(s) = self.stretch {
            parts.push(s.into());
        }
        parts.push(format!("{}px", fmt_num(self.size)));
        let fams: Vec<String> = self
            .families
            .iter()
            .map(|f| {
                if f.quoted || needs_quotes(&f.name) {
                    quote(&f.name)
                } else {
                    f.name.clone()
                }
            })
            .collect();
        parts.push(fams.join(", "));
        parts.join(" ")
    }

    /// The text style used for shaping.
    pub fn text_style(&self) -> TextStyle {
        let families = self
            .families
            .iter()
            .map(|f| {
                if f.quoted {
                    return FontFamily::named(&f.name);
                }
                match f.name.as_str() {
                    "serif" | "ui-serif" | "fangsong" => FontFamily::Serif,
                    "sans-serif" | "ui-sans-serif" | "ui-rounded" | "cursive" | "fantasy"
                    | "emoji" | "math" => FontFamily::SansSerif,
                    "monospace" | "ui-monospace" => FontFamily::Monospace,
                    "system-ui" => FontFamily::SystemUi,
                    n => FontFamily::named(n),
                }
            })
            .collect();
        TextStyle {
            families,
            size: self.size as f32,
            weight: FontWeight(self.weight),
            italic: self.italic || self.oblique,
            language: None,
            features: Vec::new(),
            ..TextStyle::default()
        }
    }
}

fn needs_quotes(name: &str) -> bool {
    // Multi-word names serialize quoted (as browsers do).
    name.contains(' ')
}

fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\a "),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Tokens of the shorthand: whitespace-separated words, quoted strings,
/// commas and slashes.
#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Word(String),
    Str(String),
    Comma,
    Slash,
}

fn tokenize(s: &str) -> Option<Vec<Tok>> {
    let mut out = Vec::new();
    let mut chars = s.chars().peekable();
    while let Some(&c) = chars.peek() {
        match c {
            ' ' | '\t' | '\n' | '\r' | '\x0c' => {
                chars.next();
            }
            ',' => {
                chars.next();
                out.push(Tok::Comma);
            }
            '/' => {
                chars.next();
                out.push(Tok::Slash);
            }
            '"' | '\'' => {
                let q = c;
                chars.next();
                let mut v = String::new();
                loop {
                    match chars.next() {
                        None => break,
                        Some(c) if c == q => break,
                        Some('\\') => match chars.next() {
                            None => {}
                            Some('\n') => {}
                            Some(h) if h.is_ascii_hexdigit() => {
                                let mut hex = String::from(h);
                                while hex.len() < 6 {
                                    match chars.peek() {
                                        Some(&d) if d.is_ascii_hexdigit() => {
                                            hex.push(d);
                                            chars.next();
                                        }
                                        _ => break,
                                    }
                                }
                                if matches!(chars.peek(), Some(' ')) {
                                    chars.next();
                                }
                                let cp = u32::from_str_radix(&hex, 16).unwrap_or(0xFFFD);
                                v.push(
                                    char::from_u32(cp)
                                        .filter(|&c| c != '\0')
                                        .unwrap_or('\u{FFFD}'),
                                );
                            }
                            Some(e) => v.push(e),
                        },
                        Some('\n') => return None,
                        Some(c) => v.push(c),
                    }
                }
                out.push(Tok::Str(v));
            }
            ';' | '{' | '}' | '(' | ')' | '!' | '[' | ']' | '@' => return None,
            _ => {
                let mut w = String::new();
                while let Some(&c) = chars.peek() {
                    if matches!(
                        c,
                        ' ' | '\t' | '\n' | '\r' | '\x0c' | ',' | '/' | '"' | '\''
                    ) {
                        break;
                    }
                    if matches!(c, ';' | '{' | '}' | '(' | ')' | '!' | '[' | ']' | '@') {
                        return None;
                    }
                    w.push(c);
                    chars.next();
                }
                out.push(Tok::Word(w));
            }
        }
    }
    Some(out)
}

/// Splits `12.5px` into (12.5, "px").
fn number_unit(w: &str) -> Option<(f64, String)> {
    let b = w.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let ds = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i == ds || (i == ds + 1 && b[ds] == b'.') {
        return None;
    }
    // Exponent.
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        if j < b.len() && b[j].is_ascii_digit() {
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            i = j;
        }
    }
    let n: f64 = w[..i].parse().ok()?;
    Some((n, w[i..].to_ascii_lowercase()))
}

/// Parses a `<font-size>` word given the parent size `base` and the root
/// element's font size `root` (px).
fn parse_size(w: &str, base: f64, root: f64) -> Option<f64> {
    let l = w.to_ascii_lowercase();
    let kw = match l.as_str() {
        "xx-small" => Some(9.0),
        "x-small" => Some(10.0),
        "small" => Some(13.0),
        "medium" => Some(16.0),
        "large" => Some(18.0),
        "x-large" => Some(24.0),
        "xx-large" => Some(32.0),
        "xxx-large" => Some(48.0),
        "larger" => Some(base * 1.2),
        "smaller" => Some(base / 1.2),
        _ => None,
    };
    if kw.is_some() {
        return kw;
    }
    let (n, unit) = number_unit(w)?;
    if n < 0.0 {
        return None;
    }
    let px = match unit.as_str() {
        "px" => n,
        "pt" => n * 4.0 / 3.0,
        "pc" => n * 16.0,
        "in" => n * 96.0,
        "cm" => n * 96.0 / 2.54,
        "mm" => n * 96.0 / 25.4,
        "q" => n * 96.0 / 101.6,
        "em" => n * base,
        "rem" => n * root,
        "rex" | "rch" => n * root * 0.5,
        "ex" => n * base * 0.5,
        "ch" => n * base * 0.5,
        "%" => n * base / 100.0,
        "" if n == 0.0 => 0.0,
        _ => return None,
    };
    px.is_finite().then_some(px)
}

fn is_line_height(t: &Tok) -> bool {
    match t {
        Tok::Word(w) => {
            w.eq_ignore_ascii_case("normal")
                || number_unit(w).is_some_and(|(n, u)| {
                    n >= 0.0
                        && matches!(
                            u.as_str(),
                            "" | "px"
                                | "pt"
                                | "pc"
                                | "in"
                                | "cm"
                                | "mm"
                                | "q"
                                | "em"
                                | "rem"
                                | "rex"
                                | "rch"
                                | "ex"
                                | "ch"
                                | "%"
                        )
                })
        }
        _ => false,
    }
}

fn is_ident(w: &str) -> bool {
    let mut chars = w.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let ok_start = |c: char| c.is_alphabetic() || c == '_' || !c.is_ascii();
    if first == '-' {
        match chars.clone().next() {
            Some(c) if ok_start(c) || c == '-' => {}
            _ => return false,
        }
    } else if !ok_start(first) {
        return false;
    }
    w.chars()
        .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || !c.is_ascii())
}

/// Parses a `font` value; `base` is the parent font size for relative
/// sizes (`rem` and friends use 10px). `None` for invalid values (and
/// CSS-wide keywords).
pub fn parse_font(s: &str, base: f64) -> Option<FontSpec> {
    parse_font_with(s, base, 10.0)
}

/// [`parse_font`] with the root element's font size `root` for `rem`,
/// `rex` and `rch` (canvas elements: their document's root element).
pub fn parse_font_with(s: &str, base: f64, root: f64) -> Option<FontSpec> {
    let toks = tokenize(s)?;
    if toks.is_empty() {
        return None;
    }
    // System fonts.
    if let [Tok::Word(w)] = toks.as_slice() {
        let l = w.to_ascii_lowercase();
        if matches!(
            l.as_str(),
            "caption" | "icon" | "menu" | "message-box" | "small-caption" | "status-bar"
        ) {
            return Some(FontSpec {
                size: 13.0,
                families: vec![Family {
                    name: "system-ui".into(),
                    quoted: false,
                }],
                ..FontSpec::default()
            });
        }
    }
    let mut spec = FontSpec {
        families: Vec::new(),
        ..FontSpec::default()
    };
    let mut i = 0;
    let (mut style, mut variant, mut weight, mut stretch) = (false, false, false, false);
    let mut size = None;
    for _ in 0..5 {
        let Some(Tok::Word(w)) = toks.get(i) else {
            break;
        };
        let l = w.to_ascii_lowercase();
        if l == "normal" {
            i += 1;
            continue;
        }
        if !style && (l == "italic" || l == "oblique") {
            spec.italic = true;
            spec.oblique = l == "oblique";
            style = true;
            i += 1;
            continue;
        }
        if !variant && l == "small-caps" {
            spec.small_caps = true;
            variant = true;
            i += 1;
            continue;
        }
        if !weight {
            let wv = match l.as_str() {
                "bold" => Some(700.0),
                "bolder" => Some(700.0),
                "lighter" => Some(100.0),
                _ => match number_unit(w) {
                    // A bare number is a weight only if a size follows.
                    Some((n, u)) if u.is_empty() && (1.0..=1000.0).contains(&n) => {
                        match toks.get(i + 1) {
                            Some(Tok::Word(_)) => Some(n as f32),
                            _ => None,
                        }
                    }
                    _ => None,
                },
            };
            if let Some(wv) = wv {
                spec.weight = wv;
                weight = true;
                i += 1;
                continue;
            }
        }
        if !stretch && let Some(s) = STRETCHES.iter().find(|s| **s == l) {
            spec.stretch = Some(s);
            stretch = true;
            i += 1;
            continue;
        }
        if let Some(px) = parse_size(w, base, root) {
            size = Some(px);
            i += 1;
        }
        break;
    }
    spec.size = size?;
    // Optional line height.
    if matches!(toks.get(i), Some(Tok::Slash)) {
        if !toks.get(i + 1).is_some_and(is_line_height) {
            return None;
        }
        i += 2;
    }
    // Families.
    let rest = &toks[i..];
    if rest.is_empty() {
        return None;
    }
    for group in rest.split(|t| *t == Tok::Comma) {
        match group {
            [Tok::Str(s)] => spec.families.push(Family {
                name: s.clone(),
                quoted: true,
            }),
            words if !words.is_empty() => {
                let mut names = Vec::new();
                for t in words {
                    let Tok::Word(w) = t else {
                        return None;
                    };
                    if !is_ident(w) {
                        return None;
                    }
                    names.push(w.clone());
                }
                if names.len() == 1 {
                    let l = names[0].to_ascii_lowercase();
                    if matches!(
                        l.as_str(),
                        "inherit" | "initial" | "unset" | "default" | "revert" | "revert-layer"
                    ) {
                        return None;
                    }
                    if GENERICS.contains(&l.as_str()) {
                        names[0] = l;
                    }
                } else if names.iter().any(|n| {
                    matches!(
                        n.to_ascii_lowercase().as_str(),
                        "inherit" | "initial" | "unset" | "default"
                    )
                }) {
                    return None;
                }
                spec.families.push(Family {
                    name: names.join(" "),
                    quoted: false,
                });
            }
            _ => return None,
        }
    }
    Some(spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Option<String> {
        parse_font(s, 10.0).map(|f| f.serialize())
    }

    #[test]
    fn basic() {
        assert_eq!(p("20px serif").as_deref(), Some("20px serif"));
        assert_eq!(p("20PX   SERIF").as_deref(), Some("20px serif"));
        assert_eq!(p("  15px sans-serif  ").as_deref(), Some("15px sans-serif"));
        assert_eq!(
            p("small-caps italic 400 12px/2 Unknown Font, sans-serif").as_deref(),
            Some("italic small-caps 12px \"Unknown Font\", sans-serif")
        );
        assert_eq!(
            p("small-caps italic 400 12px/2 \"Unknown Font #2\", sans-serif").as_deref(),
            Some("italic small-caps 12px \"Unknown Font #2\", sans-serif")
        );
        assert_eq!(
            p("20px cursive,fantasy,monospace,sans-serif,serif,UnquotedFont,\"QuotedFont\\\\\\\",\"").as_deref(),
            Some("20px cursive, fantasy, monospace, sans-serif, serif, UnquotedFont, \"QuotedFont\\\\\\\",\"")
        );
        assert_eq!(p("bold 1em serif").as_deref(), Some("bold 10px serif"));
        assert_eq!(parse_font("50% serif", 144.0).map(|f| f.size), Some(72.0));
    }

    #[test]
    fn invalid() {
        for s in [
            "",
            "bogus",
            "inherit",
            "10px {bogus}",
            "10px initial",
            "10px default",
            "10px inherit",
            "var(--x)",
            "1em serif; background: green; margin: 10px",
        ] {
            assert_eq!(p(s), None, "{s}");
        }
    }
}
