//! css-parsing-tests runner (`cargo xtask css [filter]`).
//!
//! Runs <https://github.com/SimonSapin/css-parsing-tests> (CC0) against
//! `rustomium-css-parser` (syntax files, `An+B`, `stylesheet_bytes`) and the
//! colour parser in `rustomium-style` (`color_*.json`). Test ids are
//! `<file>:<index>`. Expectations: `tests/expectations/css.txt`.
//!
//! The suite was written against the 2021 CSS Syntax draft; a few
//! representation differences with the current specification are bridged
//! here, not in the parser:
//! - legacy `~=`, `|=`, `^=`, `$=`, `*=` and `||` tokens are rebuilt from two
//!   adjacent `<delim-token>`s (current Syntax tokenizes them as delims);
//! - `<unicode-range-token>`s use the tokenizer's opt-in legacy mode;
//! - declaration values are compared with leading/trailing whitespace
//!   trimmed (the current specification trims, the suite does not);
//! - EOF-in-string/url parse errors are appended after the last token, as
//!   the suite expects;
//! - numbers are compared with a small tolerance;
//! - the colour files predate a few CSS Color 4/5 resolutions that WPT
//!   (`css/css-color/parsing`) and browsers follow; their expectations are
//!   rewritten to the current specification by
//!   [`current_color_expectation`] (each rule cites its section).

use std::path::Path;
use std::process::ExitCode;

use rustomium_css_parser::{
    self as css, BlockItem, BlockKind, ComponentValue, ErrorKind, ParseError, Rule, Token,
    TokenizerOptions,
};
use serde_json::{Value, json};

use crate::report::{self, Options, Outcome};
use crate::suites::{self, CSS_PARSING_TESTS};

#[derive(Debug)]
struct Job {
    file: &'static str,
    input: Value,
    expected: Value,
}

const FILES: &[&str] = &[
    "component_value_list.json",
    "one_component_value.json",
    "declaration_list.json",
    "one_declaration.json",
    "blocks_contents.json",
    "rule_list.json",
    "one_rule.json",
    "stylesheet.json",
    "stylesheet_bytes.json",
    "An+B.json",
    "color_function_4.json",
    "color_functions_5.json",
    "color_hexadecimal_3.json",
    "color_hexadecimal_4.json",
    "color_hsl_3.json",
    "color_hsl_4.json",
    "color_hwb_4.json",
    "color_keywords_3.json",
    "color_keywords_4.json",
    "color_lab_4.json",
    "color_lch_4.json",
    "color_oklab_4.json",
    "color_oklch_4.json",
];

pub(crate) fn run(args: &[String]) -> ExitCode {
    let opts = match Options::parse(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("xtask: {e}");
            return ExitCode::FAILURE;
        }
    };
    let dir = match suites::require(&CSS_PARSING_TESTS) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("xtask: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut ids = Vec::new();
    let mut jobs = Vec::new();
    for &file in FILES {
        match load(&dir, file) {
            Ok(pairs) => {
                for (i, (input, expected)) in pairs.into_iter().enumerate() {
                    let id = format!("{file}:{i}");
                    if opts.matches(&id) {
                        ids.push(id);
                        jobs.push(Job {
                            file,
                            input,
                            expected,
                        });
                    }
                }
            }
            Err(e) => {
                eprintln!("xtask: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    let outcomes = report::run_parallel(&jobs, run_job);
    let run = report::Run {
        name: "css",
        command: "cargo xtask css",
        sources: &[&CSS_PARSING_TESTS],
    };
    report::finish(&run, &ids, &outcomes, &opts)
}

fn load(dir: &Path, file: &str) -> Result<Vec<(Value, Value)>, String> {
    let path = dir.join(file);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| format!("{}: invalid JSON: {e}", path.display()))?;
    let Value::Array(items) = value else {
        return Err(format!("{}: expected an array", path.display()));
    };
    let mut it = items.into_iter();
    let mut pairs = Vec::new();
    while let (Some(a), Some(b)) = (it.next(), it.next()) {
        pairs.push((a, b));
    }
    Ok(pairs)
}

fn run_job(job: &Job) -> Outcome {
    let actual = match compute(job) {
        Some(v) => v,
        None => return Outcome::Fail("unsupported input".into()),
    };
    let mut expected = normalize(job.file, &job.expected);
    if job.file.starts_with("color_") {
        expected = current_color_expectation(&expected, &actual);
    }
    if json_eq(&actual, &expected) {
        Outcome::Pass
    } else {
        Outcome::Fail(format!(
            "input {}: expected {expected}, got {actual}",
            job.input
        ))
    }
}

fn compute(job: &Job) -> Option<Value> {
    if job.file.starts_with("color_") {
        return Some(color(job.input.as_str()?, &job.expected));
    }
    if job.file == "stylesheet_bytes.json" {
        let obj = job.input.as_object()?;
        let bytes: Vec<u8> = obj
            .get("css_bytes")?
            .as_str()?
            .chars()
            .map(|c| c as u32 as u8)
            .collect();
        let protocol = obj.get("protocol_encoding").and_then(Value::as_str);
        let environment = obj.get("environment_encoding").and_then(Value::as_str);
        let (text, encoding) = css::decode_stylesheet_bytes(&bytes, protocol, environment);
        let parsed = css::parse_stylesheet(&text);
        let rules: Vec<Value> = parsed.output.iter().map(rule_result_json).collect();
        return Some(json!([rules, encoding.name()]));
    }
    let input = job.input.as_str()?;
    Some(match job.file {
        "component_value_list.json" => {
            let parsed = css::parse_component_values_with_options(
                input,
                TokenizerOptions {
                    unicode_range_tokens: true,
                },
            );
            let mut out = Value::Array(values_json(&parsed.output));
            append_eof_errors(&mut out, &parsed.errors);
            out
        }
        "one_component_value.json" => match css::parse_one_component_value(input).output {
            Ok(v) => values_json(std::slice::from_ref(&v))
                .into_iter()
                .next()
                .unwrap_or(Value::Null),
            Err(e) => error_json(&e),
        },
        "declaration_list.json" => Value::Array(
            css::parse_declaration_list(input)
                .output
                .iter()
                .map(item_json)
                .collect(),
        ),
        "blocks_contents.json" => Value::Array(
            css::parse_block_contents(input)
                .output
                .iter()
                .map(item_json)
                .collect(),
        ),
        "one_declaration.json" => match css::parse_one_declaration(input).output {
            Ok(d) => declaration_json(&d),
            Err(e) => error_json(&e),
        },
        "rule_list.json" => Value::Array(
            css::parse_rule_list(input)
                .output
                .iter()
                .map(rule_result_json)
                .collect(),
        ),
        "stylesheet.json" => Value::Array(
            css::parse_stylesheet(input)
                .output
                .iter()
                .map(rule_result_json)
                .collect(),
        ),
        "one_rule.json" => rule_result_json(&css::parse_one_rule(input).output),
        "An+B.json" => {
            let values = css::parse_component_values(input).output;
            match css::parse_an_plus_b(&values) {
                Some((a, b)) => json!([a, b]),
                None => Value::Null,
            }
        }
        _ => return None,
    })
}

fn color(input: &str, expected: &Value) -> Value {
    use rustomium_style::color::{SpecifiedColor, parse_color_str};
    match (parse_color_str(input), expected) {
        (Some(SpecifiedColor::LightDark(light, dark)), Value::Array(_)) => {
            json!([light.to_css_string_modern(), dark.to_css_string_modern()])
        }
        (None, Value::Array(_)) => json!([null, null]),
        (Some(c), _) => Value::String(c.to_css_string()),
        (None, _) => Value::Null,
    }
}

fn error_json(e: &ParseError) -> Value {
    let kind = match e.kind {
        ErrorKind::Empty => "empty",
        ErrorKind::ExtraInput => "extra-input",
        _ => "invalid",
    };
    json!(["error", kind])
}

fn rule_result_json(r: &Result<Rule, ParseError>) -> Value {
    match r {
        Ok(rule) => rule_json(rule),
        Err(e) => error_json(e),
    }
}

fn rule_json(rule: &Rule) -> Value {
    match rule {
        Rule::Qualified(q) => json!([
            "qualified rule",
            values_json(&q.prelude),
            values_json(&q.block)
        ]),
        Rule::At(a) => json!([
            "at-rule",
            &*a.name,
            values_json(&a.prelude),
            a.block.as_ref().map(|b| values_json(b))
        ]),
    }
}

fn item_json(item: &BlockItem) -> Value {
    match item {
        BlockItem::Declaration(d) => declaration_json(d),
        BlockItem::Rule(r) => rule_json(r),
        BlockItem::Error(e) => error_json(e),
    }
}

fn declaration_json(d: &css::Declaration) -> Value {
    json!([
        "declaration",
        &*d.name,
        trim_ws(values_json(&d.value)),
        d.important
    ])
}

fn trim_ws(mut v: Vec<Value>) -> Vec<Value> {
    while v.last().is_some_and(|x| x == " ") {
        v.pop();
    }
    while v.first().is_some_and(|x| x == " ") {
        v.remove(0);
    }
    v
}

/// Applies the comparison normalizations to an expected value.
fn normalize(file: &str, expected: &Value) -> Value {
    fn decl(v: &Value) -> Value {
        match v {
            Value::Array(a) if a.first().is_some_and(|x| x == "declaration") && a.len() == 4 => {
                let mut a = a.clone();
                if let Value::Array(vals) = &a[2] {
                    a[2] = Value::Array(trim_ws(vals.clone()));
                }
                Value::Array(a)
            }
            other => other.clone(),
        }
    }
    match file {
        "one_declaration.json" => decl(expected),
        "declaration_list.json" | "blocks_contents.json" => match expected {
            Value::Array(items) => Value::Array(items.iter().map(decl).collect()),
            other => other.clone(),
        },
        _ => expected.clone(),
    }
}

fn numeric_json(kind: &str, n: &css::Numeric) -> Vec<Value> {
    vec![
        json!(kind),
        json!(&*n.repr),
        json!(n.value),
        json!(if n.is_integer { "integer" } else { "number" }),
    ]
}

fn values_json(values: &[ComponentValue]) -> Vec<Value> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < values.len() {
        let v = &values[i];
        // Rebuild legacy match tokens from two adjacent delims.
        if let (
            ComponentValue::Token(Token::Delim(a), la),
            Some(ComponentValue::Token(Token::Delim(b), lb)),
        ) = (v, values.get(i + 1))
            && lb.offset == la.offset + 1
        {
            let merged = match (a, b) {
                ('~' | '|' | '^' | '$' | '*', '=') => Some(format!("{a}=")),
                ('|', '|') => Some("||".to_owned()),
                _ => None,
            };
            if let Some(m) = merged {
                out.push(Value::String(m));
                i += 2;
                continue;
            }
        }
        out.push(value_json(v));
        i += 1;
    }
    out
}

fn value_json(v: &ComponentValue) -> Value {
    match v {
        ComponentValue::Token(t, _) => token_json(t),
        ComponentValue::Function(f) => {
            let mut a = vec![json!("function"), json!(&*f.name)];
            a.extend(values_json(&f.arguments));
            Value::Array(a)
        }
        ComponentValue::Block(b) => {
            let name = match b.kind {
                BlockKind::Curly => "{}",
                BlockKind::Square => "[]",
                BlockKind::Paren => "()",
            };
            let mut a = vec![json!(name)];
            a.extend(values_json(&b.contents));
            Value::Array(a)
        }
    }
}

fn token_json(t: &Token) -> Value {
    match t {
        Token::Ident(s) => json!(["ident", &**s]),
        Token::Function(s) => json!(["function", &**s]),
        Token::AtKeyword(s) => json!(["at-keyword", &**s]),
        Token::Hash { value, is_id } => {
            json!(["hash", &**value, if *is_id { "id" } else { "unrestricted" }])
        }
        Token::String(s) => json!(["string", &**s]),
        Token::BadString => json!(["error", "bad-string"]),
        Token::Url(s) => json!(["url", &**s]),
        Token::BadUrl => json!(["error", "bad-url"]),
        Token::Delim(c) => json!(c.to_string()),
        Token::Number(n) => Value::Array(numeric_json("number", n)),
        Token::Percentage(n) => Value::Array(numeric_json("percentage", n)),
        Token::Dimension(n, unit) => {
            let mut a = numeric_json("dimension", n);
            a.push(json!(&**unit));
            Value::Array(a)
        }
        Token::UnicodeRange { start, end } => json!(["unicode-range", start, end]),
        Token::Whitespace => json!(" "),
        Token::Cdo => json!("<!--"),
        Token::Cdc => json!("-->"),
        Token::Colon => json!(":"),
        Token::Semicolon => json!(";"),
        Token::Comma => json!(","),
        Token::OpenSquare => json!("["),
        Token::CloseSquare => json!(["error", "]"]),
        Token::OpenParen => json!("("),
        Token::CloseParen => json!(["error", ")"]),
        Token::OpenCurly => json!("{"),
        Token::CloseCurly => json!(["error", "}"]),
    }
}

/// Appends `["error", "eof-in-string"|"eof-in-url"]` after the last token.
fn append_eof_errors(out: &mut Value, errors: &[ParseError]) {
    let kind = errors.iter().rev().find_map(|e| match e.kind {
        ErrorKind::EofInString => Some("eof-in-string"),
        ErrorKind::EofInUrl => Some("eof-in-url"),
        _ => None,
    });
    let Some(kind) = kind else { return };
    let mut target = out;
    loop {
        let Value::Array(items) = target else { return };
        let descend = items.last().is_some_and(|last| match last {
            Value::Array(a) => a
                .first()
                .and_then(Value::as_str)
                .is_some_and(|s| matches!(s, "function" | "{}" | "[]" | "()")),
            _ => false,
        });
        // A top-level list is a list of values; a function/block array
        // starts with its tag, which `descend` checks on the last item.
        if descend {
            target = items.last_mut().expect("checked non-empty");
        } else {
            items.push(json!(["error", kind]));
            return;
        }
    }
}

fn json_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            let (x, y) = (x.as_f64().unwrap_or(0.0), y.as_f64().unwrap_or(0.0));
            (x - y).abs() <= 1e-6 * y.abs().max(1.0)
        }
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| json_eq(a, b))
        }
        (Value::String(x), Value::String(y)) => x == y || colors_eq(x, y),
        _ => a == b,
    }
}

/// Compares two serialized colours, allowing small numeric differences.
fn colors_eq(a: &str, b: &str) -> bool {
    fn split(s: &str) -> Option<(String, Vec<String>)> {
        let open = s.find('(')?;
        let name = s[..open].to_owned();
        let inner = s[open + 1..].strip_suffix(')')?;
        let parts = inner
            .split([' ', ',', '/'])
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect();
        Some((name, parts))
    }
    let (Some((na, pa)), Some((nb, pb))) = (split(a), split(b)) else {
        return false;
    };
    na == nb
        && pa.len() == pb.len()
        && pa.iter().zip(&pb).all(|(x, y)| {
            x == y
                || match (x.parse::<f64>(), y.parse::<f64>()) {
                    (Ok(x), Ok(y)) => (x - y).abs() <= 1e-3 + 1e-5 * y.abs(),
                    _ => false,
                }
        })
}

/// Rewrites a colour expectation of the suite (generated with an older
/// cssparser) to what the current specifications require. Each adjustment
/// is narrow: it only rewrites the part the specification changed, so the
/// rest of the value is still checked.
///
/// - Legacy sRGB serialization (`rgb()`/`rgba()`) writes the red, green and
///   blue channels as integers: CSS Color 4 §15.2 "Serializing sRGB values"
///   (<https://drafts.csswg.org/css-color-4/#serializing-sRGB-values>);
///   WPT `color-valid-hsl.html` expects `hsl(120 30% 50%)` (green 165.75)
///   as `rgb(89, 166, 89)`. The suite writes unrounded channels.
/// - `lab()`/`lch()` lightness is clamped to [0, 100] and `oklab()`/`oklch()`
///   lightness to [0, 1] at parsed-value time: CSS Color 4 §8.2 and §8.3
///   (<https://drafts.csswg.org/css-color-4/#specifying-lab-lch>,
///   <https://drafts.csswg.org/css-color-4/#specifying-oklab-oklch>); WPT
///   `color-valid-lab.html` expects `lab(200 …)` as `lab(100 …)`. The suite
///   keeps 110 and -10. Likewise a negative `lch()`/`oklch()` chroma is
///   clamped to 0 (same sections; WPT expects `lch(20 -20 0)` as
///   `lch(20 0 0)`), where the suite keeps it.
/// - `hsl()`/`hwb()` with a missing component keep their own form instead
///   of becoming `rgb()` with `none` as 0 (CSS Color 4 §15.2, legacy forms
///   with missing components); WPT `color-valid-hsl.html` and
///   `color-computed-hsl.html` expect `hsl(120 none 50%)` as written. The
///   value is still checked: our serialization, with `none` read as 0, must
///   give the suite's colour.
/// - `device-cmyk()` computes to itself and serializes as `device-cmyk(…)`:
///   CSS Color 5 §10.3 and §11.5
///   (<https://drafts.csswg.org/css-color-5/#serializing-device-cmyk-values>).
///   The suite writes `color(device-cmyk …)`.
fn current_color_expectation(expected: &Value, actual: &Value) -> Value {
    match (expected, actual) {
        (Value::Array(e), Value::Array(a)) if e.len() == a.len() => Value::Array(
            e.iter()
                .zip(a)
                .map(|(e, a)| current_color_expectation(e, a))
                .collect(),
        ),
        (Value::String(e), a) => Value::String(current_color_string(e, a.as_str())),
        (e, _) => e.clone(),
    }
}

fn current_color_string(expected: &str, actual: Option<&str>) -> String {
    if let Some(rest) = expected.strip_prefix("color(device-cmyk ") {
        return format!("device-cmyk({rest}");
    }
    let Some(open) = expected.find('(') else {
        return expected.to_owned();
    };
    let (name, inner) = (&expected[..open], &expected[open + 1..]);
    let Some(inner) = inner.strip_suffix(')') else {
        return expected.to_owned();
    };
    match name {
        "rgb" | "rgba" => {
            let mut parts: Vec<String> = inner.split(", ").map(str::to_owned).collect();
            for p in parts.iter_mut().take(3) {
                if let Ok(v) = p.parse::<f64>() {
                    *p = format!("{}", v.round());
                }
            }
            let rounded = format!("{name}({})", parts.join(", "));
            // A legacy hsl()/hwb() with `none`, kept in its own form.
            if let Some(a) = actual
                .filter(|a| (a.starts_with("hsl(") || a.starts_with("hwb(")) && a.contains("none"))
            {
                let zeroed = a.replace("none", "0");
                let resolved =
                    rustomium_style::color::parse_color_str(&zeroed).map(|c| c.to_css_string());
                if resolved.is_some_and(|r| r == rounded || colors_eq(&r, &rounded)) {
                    return a.to_owned();
                }
            }
            rounded
        }
        "lab" | "lch" | "oklab" | "oklch" => {
            let max = if name.starts_with("ok") { 1.0 } else { 100.0 };
            let mut parts: Vec<String> = inner.split(' ').map(str::to_owned).collect();
            if let Some(Ok(l)) = parts.first().map(|l| l.parse::<f64>()) {
                parts[0] = format!("{}", l.clamp(0.0, max));
            }
            if name.ends_with("ch") {
                if let Some(Ok(c)) = parts.get(1).map(|c| c.parse::<f64>()) {
                    parts[1] = format!("{}", c.max(0.0));
                }
            }
            format!("{name}({})", parts.join(" "))
        }
        _ => expected.to_owned(),
    }
}
