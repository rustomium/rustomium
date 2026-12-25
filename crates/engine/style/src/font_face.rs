//! The descriptors of `@font-face` rules and of script-created `FontFace`s
//! (CSS Fonts 4 §4): validation and serialization.

use rustomium_css_parser::{
    ComponentValue, Token, parse_component_values, parse_urange, serialize_component_values,
    serialize_identifier, serialize_string,
};

use crate::font_features::{descriptor_features_to_css, descriptor_variations_to_css};
use crate::input::{Input, split_commas};
use crate::stylesheet::FontFaceRule;
use crate::values::{parse_angle, parse_number, parse_percentage};

/// The serialized `value` of the `@font-face` descriptor `name`
/// (lowercase), or `None` when it is invalid or the descriptor is not known.
pub fn descriptor_to_css(name: &str, value: &str) -> Option<String> {
    let values = parse_component_values(value).output;
    match name {
        "src" => sources(&values),
        "font-family" => family(&values).map(|f| family_to_css(&f)),
        "font-weight" => pair(&values, weight),
        "font-stretch" | "font-width" => pair(&values, stretch),
        "font-style" => style(&values),
        "unicode-range" => unicode_range(value),
        "font-feature-settings" => descriptor_features_to_css(&values),
        "font-variation-settings" => descriptor_variations_to_css(&values),
        "font-display" => single(&values, |i| {
            word(i, &["auto", "block", "swap", "fallback", "optional"])
        }),
        "ascent-override" | "descent-override" | "line-gap-override" => {
            single(&values, |i| word(i, &["normal"]).or_else(|| percentage(i)))
        }
        "size-adjust" => single(&values, percentage),
        _ => None,
    }
}

/// The serialized value of the descriptor `name` of `rule`: the last valid
/// declaration.
pub fn rule_descriptor(rule: &FontFaceRule, name: &str) -> Option<String> {
    // (`font-stretch` is the legacy name of `font-width`.)
    let same = |n: &str| n == name || (name == "font-stretch" && n == "font-width");
    rule.descriptors
        .iter()
        .rev()
        .filter(|(n, _)| same(n))
        .find_map(|(_, v)| descriptor_to_css(name, &serialize_component_values(v)))
}

/// A `<family-name>` as text: its identifiers, or a string when it cannot be
/// written as identifiers.
pub fn family_to_css(name: &str) -> String {
    let mut out = String::new();
    let words: Vec<&str> = name.split(' ').collect();
    let plain = words.iter().all(|w| {
        !w.is_empty() && {
            let mut s = String::new();
            serialize_identifier(w, &mut s);
            s == *w
        }
    });
    if plain && !(words.len() == 1 && reserved(name)) {
        name.clone_into(&mut out);
    } else {
        serialize_string(name, &mut out);
    }
    out
}

/// The names a single unquoted identifier cannot be a family with.
fn reserved(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "serif"
            | "sans-serif"
            | "monospace"
            | "cursive"
            | "fantasy"
            | "system-ui"
            | "ui-serif"
            | "ui-sans-serif"
            | "ui-monospace"
            | "ui-rounded"
            | "emoji"
            | "math"
            | "fangsong"
    ) || css_wide(name)
}

fn single(
    values: &[ComponentValue],
    f: impl FnOnce(&mut Input<'_>) -> Option<String>,
) -> Option<String> {
    let mut i = Input::new(values);
    let v = f(&mut i)?;
    i.is_exhausted().then_some(v)
}

/// `auto | <value>{1,2}`; two equal values are one.
fn pair(values: &[ComponentValue], f: impl Fn(&mut Input<'_>) -> Option<String>) -> Option<String> {
    single(values, |i| {
        if let Some(a) = word(i, &["auto"]) {
            return Some(a);
        }
        let a = f(i)?;
        if i.is_exhausted() {
            return Some(a);
        }
        let b = f(i)?;
        Some(if a == b { a } else { format!("{a} {b}") })
    })
}

fn word(i: &mut Input<'_>, words: &[&str]) -> Option<String> {
    i.try_parse(|i| {
        let w = i.ident()?.to_ascii_lowercase();
        words.contains(&w.as_str()).then_some(w)
    })
}

fn number(v: f32) -> String {
    if v == 0.0 { "0".into() } else { format!("{v}") }
}

fn percentage(i: &mut Input<'_>) -> Option<String> {
    i.try_parse(|i| parse_percentage(i).filter(|p| *p >= 0.0))
        .map(|p| format!("{}%", number(p)))
}

fn weight(i: &mut Input<'_>) -> Option<String> {
    word(i, &["normal", "bold"]).or_else(|| {
        i.try_parse(|i| parse_number(i).filter(|n| (1.0..=1000.0).contains(n)))
            .map(number)
    })
}

fn stretch(i: &mut Input<'_>) -> Option<String> {
    word(
        i,
        &[
            "normal",
            "ultra-condensed",
            "extra-condensed",
            "condensed",
            "semi-condensed",
            "semi-expanded",
            "expanded",
            "extra-expanded",
            "ultra-expanded",
        ],
    )
    .or_else(|| percentage(i))
}

/// `auto | normal | italic | oblique [ <angle [-90deg,90deg]>{1,2} ]?`.
fn style(values: &[ComponentValue]) -> Option<String> {
    single(values, |i| {
        if let Some(w) = word(i, &["auto", "normal", "italic"]) {
            return Some(w);
        }
        let mut out = word(i, &["oblique"])?;
        let mut last = None;
        while !i.is_exhausted() {
            let a =
                i.try_parse(|i| parse_angle(i, false).filter(|a| (-90.0..=90.0).contains(a)))?;
            match last {
                None => out.push_str(&format!(" {}deg", number(a))),
                Some((n, _)) if n > 1 => return None,
                Some((_, b)) if b == a => {}
                Some(_) => out.push_str(&format!(" {}deg", number(a))),
            }
            last = Some((last.map_or(1, |(n, _): (u32, f32)| n + 1), a));
        }
        // (The default angle is not written.)
        Some(if out == "oblique 14deg" {
            "oblique".into()
        } else {
            out
        })
    })
}

fn unicode_range(text: &str) -> Option<String> {
    let values = parse_component_values(text).output;
    let mut out = Vec::new();
    for part in split_commas(&values) {
        let (a, b) = parse_urange(part)?;
        out.push(if a == b {
            format!("U+{a:X}")
        } else {
            format!("U+{a:X}-{b:X}")
        });
    }
    (!out.is_empty()).then(|| out.join(", "))
}

/// A `<family-name>`: a string or identifiers.
fn family(values: &[ComponentValue]) -> Option<String> {
    let mut i = Input::new(values);
    if let Some(s) = i.string() {
        return i.is_exhausted().then(|| s.to_owned());
    }
    let mut words = Vec::new();
    while let Some(w) = i.ident() {
        words.push(w);
    }
    let valid = match words.as_slice() {
        [] => false,
        [one] => !reserved(one),
        _ => true,
    };
    (valid && i.is_exhausted()).then(|| words.join(" "))
}

/// `src`: the valid components of the list (`None` when there is none).
fn sources(values: &[ComponentValue]) -> Option<String> {
    let out: Vec<String> = split_commas(values)
        .into_iter()
        .filter_map(source)
        .collect();
    (!out.is_empty()).then(|| out.join(", "))
}

/// `<url> [ format(<font-format>) ]? [ tech(<font-tech>#) ]? |
/// local(<family-name>)`.
fn source(values: &[ComponentValue]) -> Option<String> {
    let mut i = Input::new(values);
    let first = i.next()?;
    if let Some(f) = first.function()
        && f.name.eq_ignore_ascii_case("local")
    {
        let name = family(&f.arguments).or_else(|| {
            // (A generic name can be the name of an installed font.)
            let mut a = Input::new(&f.arguments);
            let one = a.ident()?;
            (a.is_exhausted() && !css_wide(one)).then(|| one.to_owned())
        })?;
        let mut out = String::from("local(");
        serialize_string(&name, &mut out);
        out.push(')');
        return i.is_exhausted().then_some(out);
    }
    let (url, modifiers) = crate::stylesheet::modified_url_of(first)?;
    if matches!(first, ComponentValue::Token(Token::String(_), _)) {
        return None;
    }
    let mut out = String::from("url(");
    serialize_string(&url, &mut out);
    modifiers.to_css(&mut out);
    out.push(')');
    let mut next = i.function();
    if let Some(f) = next
        && f.name.eq_ignore_ascii_case("format")
    {
        let mut a = Input::new(&f.arguments);
        let name = a.string().map(str::to_owned).or_else(|| {
            word(
                &mut a,
                &[
                    "collection",
                    "embedded-opentype",
                    "opentype",
                    "svg",
                    "truetype",
                    "woff",
                    "woff2",
                ],
            )
        })?;
        if !a.is_exhausted() {
            return None;
        }
        out.push_str(" format(");
        serialize_string(&name, &mut out);
        out.push(')');
        next = i.function();
    }
    if let Some(f) = next {
        const TECHS: [&str; 13] = [
            "features-opentype",
            "features-aat",
            "features-graphite",
            "color-COLRv0",
            "color-COLRv1",
            "color-SVG",
            "color-sbix",
            "color-CBDT",
            "variations",
            "palettes",
            "incremental",
            "incremental-patch",
            "incremental-range",
        ];
        if !f.name.eq_ignore_ascii_case("tech") {
            return None;
        }
        let mut techs = Vec::new();
        for part in split_commas(&f.arguments) {
            let mut a = Input::new(part);
            let t = a.ident()?;
            techs.push(*TECHS.iter().find(|k| k.eq_ignore_ascii_case(t))?);
            if !a.is_exhausted() {
                return None;
            }
        }
        out.push_str(&format!(" tech({})", techs.join(", ")));
    }
    i.is_exhausted().then_some(out)
}

fn css_wide(w: &str) -> bool {
    matches!(
        w.to_ascii_lowercase().as_str(),
        "initial" | "inherit" | "unset" | "default" | "revert" | "revert-layer"
    )
}

/// The family name written as `text`: a string or identifiers. `None` for
/// anything else.
pub fn parse_family(text: &str) -> Option<String> {
    let values = parse_component_values(text).output;
    match values.as_slice() {
        [ComponentValue::Token(Token::String(s), _)] => Some(s.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptors_are_checked_and_serialized() {
        let d = |n: &str, v: &str| descriptor_to_css(n, v);
        assert_eq!(d("font-weight", " BOLD ").as_deref(), Some("bold"));
        assert_eq!(d("font-weight", "100 900").as_deref(), Some("100 900"));
        assert_eq!(d("font-weight", "1001"), None);
        assert_eq!(d("font-weight", "inherit"), None);
        assert_eq!(d("font-width", "expanded").as_deref(), Some("expanded"));
        assert_eq!(d("font-stretch", "50% 200%").as_deref(), Some("50% 200%"));
        assert_eq!(d("font-stretch", "invalid"), None);
        assert_eq!(
            d("font-style", "oblique 40deg").as_deref(),
            Some("oblique 40deg")
        );
        assert_eq!(
            d("font-style", "oblique 10deg 20deg").as_deref(),
            Some("oblique 10deg 20deg")
        );
        assert_eq!(d("font-style", "oblique 1deg 2deg 3deg"), None);
        assert_eq!(d("font-style", "oblique 91deg"), None);
        assert_eq!(
            d("unicode-range", "U+0020-007F, u+4??").as_deref(),
            Some("U+20-7F, U+400-4FF")
        );
        assert_eq!(d("unicode-range", "20-7F"), None);
        assert_eq!(
            d("font-feature-settings", "'smcp' off").as_deref(),
            Some("\"smcp\" 0")
        );
        assert_eq!(
            d("font-variation-settings", "'wght' 850").as_deref(),
            Some("\"wght\" 850")
        );
        assert_eq!(d("ascent-override", "50%").as_deref(), Some("50%"));
        assert_eq!(d("ascent-override", "-50%"), None);
        assert_eq!(d("ascent-override", "10px"), None);
        assert_eq!(d("font-display", "swap").as_deref(), Some("swap"));
        assert_eq!(d("font-family", "'My Font'").as_deref(), Some("My Font"));
        assert_eq!(d("font-family", "serif"), None);
        assert_eq!(
            d(
                "src",
                "local(), url(a.woff2) format('woff2') tech(variations), local(A  B)"
            )
            .as_deref(),
            Some("url(\"a.woff2\") format(\"woff2\") tech(variations), local(\"A B\")")
        );
        for bad in [
            "local(), junk",
            "url(a) format()",
            "url(a) tech(x)",
            "url(a) tech(variations) format(woff)",
            "'a'",
        ] {
            assert_eq!(d("src", bad), None, "{bad}");
        }
    }

    #[test]
    fn family_names_are_quoted_when_they_must_be() {
        for (name, css) in [
            ("Lato", "Lato"),
            ("Segoe UI", "Segoe UI"),
            ("sans-serif", "\"sans-serif\""),
            ("A, B", "\"A, B\""),
            ("a 1", "\"a 1\""),
            ("", "\"\""),
            ("a  b", "\"a  b\""),
            (" a b", "\" a b\""),
        ] {
            assert_eq!(family_to_css(name), css);
        }
        assert_eq!(parse_family("'My Font'").as_deref(), Some("My Font"));
        assert_eq!(parse_family("My Font"), None);
    }
}
