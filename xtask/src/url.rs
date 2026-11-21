//! WPT URL runner (`cargo xtask url [filter]`).
//!
//! Runs the data-driven WPT tests against `rustomium-url` and the `data:`
//! URL processor of `rustomium-net`, the way the corresponding WPT `.js`
//! harness files use them:
//!
//! - `url/resources/urltestdata.json`: `new URL(input, base)` and every getter.
//! - `url/resources/setters_tests.json`: each `URL` setter.
//! - `url/resources/IdnaTestV2.json` and `toascii.json`: domain to ASCII via
//!   `new URL("https://" + input + "/x")` (and the host/hostname setters for toascii).
//! - `fetch/data-urls/resources/data-urls.json` and `base64.json`: the
//!   Fetch `data:` URL processor and forgiving-base64.
//!
//! Lone surrogates in the JSON (which JS turns into U+FFFD when converting
//! to a USVString) are replaced by U+FFFD before parsing. Expectations:
//! `tests/expectations/url.txt`.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::ExitCode;

use rustomium_url::Url;
use serde_json::Value;

use crate::report::{self, Options, Outcome};
use crate::suites::{self, WPT};

type Fields = Vec<(String, String)>;

#[derive(Debug)]
enum Job {
    Parse {
        input: String,
        base: Option<String>,
        /// `None`: parsing must fail.
        expected: Option<Fields>,
    },
    Setter {
        href: String,
        attr: String,
        value: String,
        expected: Fields,
    },
    /// Domain to ASCII through the URL parser.
    Host {
        input: String,
        output: Option<String>,
    },
    /// Domain to ASCII through the `host`/`hostname` setters.
    HostSetter {
        input: String,
        output: Option<String>,
        attr: &'static str,
    },
    DataUrl {
        input: String,
        expected: Option<(String, Vec<u8>)>,
    },
    Base64 {
        input: String,
        expected: Option<Vec<u8>>,
    },
}

/// Replaces `\uXXXX` escapes of lone surrogates with `�`.
fn fix_lone_surrogates(json: &str) -> String {
    let b = json.as_bytes();
    let hex_at = |i: usize| -> Option<u32> {
        if b.get(i) == Some(&b'\\') && b.get(i + 1) == Some(&b'u') {
            std::str::from_utf8(b.get(i + 2..i + 6)?)
                .ok()
                .and_then(|h| u32::from_str_radix(h, 16).ok())
        } else {
            None
        }
    };
    let mut out = String::with_capacity(json.len());
    let mut i = 0;
    let mut last = 0;
    while i < b.len() {
        if b[i] != b'\\' {
            i += 1;
            continue;
        }
        match hex_at(i) {
            Some(0xD800..=0xDBFF) if matches!(hex_at(i + 6), Some(0xDC00..=0xDFFF)) => i += 12,
            Some(0xD800..=0xDFFF) => {
                out.push_str(&json[last..i]);
                out.push_str("\\uFFFD");
                i += 6;
                last = i;
            }
            Some(_) => i += 6,
            None => i += 2, // any other escape, including `\\`
        }
    }
    out.push_str(&json[last..]);
    out
}

fn load(path: &Path) -> Result<Value, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    serde_json::from_str(&fix_lone_surrogates(&text))
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn fields(v: &Value, skip: &[&str]) -> Fields {
    v.as_object()
        .map(|o| {
            o.iter()
                .filter(|(k, _)| !skip.contains(&k.as_str()))
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

fn bytes(v: &Value) -> Option<Vec<u8>> {
    v.as_array()?
        .iter()
        .map(|b| b.as_u64().and_then(|b| u8::try_from(b).ok()))
        .collect()
}

fn collect(
    wpt: &Path,
    opts: &Options,
    ids: &mut Vec<String>,
    jobs: &mut Vec<Job>,
) -> Result<(), String> {
    let mut push = |id: String, job: Job| {
        if opts.matches(&id) {
            ids.push(id);
            jobs.push(job);
        }
    };
    let url_dir = wpt.join("url").join("resources");

    let data = load(&url_dir.join("urltestdata.json"))?;
    for (i, t) in data.as_array().into_iter().flatten().enumerate() {
        let Some(input) = str_field(t, "input") else {
            continue;
        };
        let base = str_field(t, "base");
        let failure = t.get("failure").and_then(Value::as_bool) == Some(true);
        let id = format!(
            "urltestdata.json #{i} {input:?} @ {:?}",
            base.as_deref().unwrap_or("null")
        );
        let expected =
            (!failure).then(|| fields(t, &["input", "base", "failure", "relativeTo", "comment"]));
        push(
            id,
            Job::Parse {
                input,
                base,
                expected,
            },
        );
    }

    let data = load(&url_dir.join("setters_tests.json"))?;
    for (attr, cases) in data.as_object().into_iter().flatten() {
        if attr == "comment" {
            continue;
        }
        for (i, t) in cases.as_array().into_iter().flatten().enumerate() {
            let (Some(href), Some(value)) = (str_field(t, "href"), str_field(t, "new_value"))
            else {
                continue;
            };
            let expected = t
                .get("expected")
                .map(|e| fields(e, &[]))
                .unwrap_or_default();
            let id = format!("setters_tests.json {attr} #{i} {href:?} = {value:?}");
            push(
                id,
                Job::Setter {
                    href,
                    attr: attr.clone(),
                    value,
                    expected,
                },
            );
        }
    }

    for file in ["IdnaTestV2.json", "toascii.json"] {
        let data = load(&url_dir.join(file))?;
        for (i, t) in data.as_array().into_iter().flatten().enumerate() {
            let Some(input) = str_field(t, "input") else {
                continue;
            };
            if input.is_empty() && file == "IdnaTestV2.json" {
                continue; // cannot be tested through new URL()
            }
            let output = str_field(t, "output");
            push(
                format!("{file} #{i} {input:?}"),
                Job::Host {
                    input: input.clone(),
                    output: output.clone(),
                },
            );
            if file == "toascii.json" {
                for attr in ["host", "hostname"] {
                    push(
                        format!("{file} #{i} {input:?} ({attr} setter)"),
                        Job::HostSetter {
                            input: input.clone(),
                            output: output.clone(),
                            attr,
                        },
                    );
                }
            }
        }
    }

    let data_dir = wpt.join("fetch").join("data-urls").join("resources");
    let data = load(&data_dir.join("data-urls.json"))?;
    for (i, t) in data.as_array().into_iter().flatten().enumerate() {
        let Some(input) = t.get(0).and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        let expected = match (t.get(1).and_then(Value::as_str), t.get(2).and_then(bytes)) {
            (Some(mime), Some(body)) => Some((mime.to_owned(), body)),
            _ => None,
        };
        push(
            format!("data-urls.json #{i} {input:?}"),
            Job::DataUrl { input, expected },
        );
    }
    let data = load(&data_dir.join("base64.json"))?;
    for (i, t) in data.as_array().into_iter().flatten().enumerate() {
        let Some(input) = t.get(0).and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        let expected = t.get(1).and_then(bytes);
        push(
            format!("base64.json #{i} {input:?}"),
            Job::Base64 { input, expected },
        );
    }
    Ok(())
}

fn getter(url: &Url, name: &str) -> Option<String> {
    Some(match name {
        "href" => url.href(),
        "origin" => url.origin().ascii_serialization(),
        "protocol" => url.protocol(),
        "username" => url.username().to_owned(),
        "password" => url.password().to_owned(),
        "host" => url.host_with_port(),
        "hostname" => url.hostname(),
        "port" => url.port_string(),
        "pathname" => url.pathname(),
        "search" => url.search(),
        "hash" => url.hash(),
        _ => return None,
    })
}

fn compare(url: &Url, expected: &Fields) -> Outcome {
    let mut diffs = Vec::new();
    for (name, want) in expected {
        if let Some(got) = getter(url, name)
            && &got != want
        {
            diffs.push(format!("{name}: expected {want:?}, got {got:?}"));
        }
    }
    if diffs.is_empty() {
        Outcome::Pass
    } else {
        Outcome::Fail(diffs.join("; "))
    }
}

fn set(url: &mut Url, attr: &str, value: &str) {
    match attr {
        "href" => {
            let _ = url.set_href(value);
        }
        "protocol" => url.set_protocol(value),
        "username" => url.set_username(value),
        "password" => url.set_password(value),
        "host" => url.set_host(value),
        "hostname" => url.set_hostname(value),
        "port" => url.set_port(value),
        "pathname" => url.set_pathname(value),
        "search" => url.set_search(value),
        "hash" => url.set_hash(value),
        _ => {}
    }
}

fn run_data_url(input: &str) -> Option<(String, Vec<u8>)> {
    let url = Url::parse(input).ok()?;
    rustomium_net::data_url::process(&url).map(|d| (d.mime_type.to_string(), d.body))
}

fn run_job(job: &Job) -> Outcome {
    match job {
        Job::Parse {
            input,
            base,
            expected,
        } => {
            let base = match base.as_deref().map(Url::parse) {
                None => None,
                Some(Ok(b)) => Some(b),
                Some(Err(_)) => {
                    return if expected.is_none() {
                        Outcome::Pass
                    } else {
                        Outcome::Fail("base URL failed to parse".into())
                    };
                }
            };
            match (Url::parse_with_base(input, base.as_ref()), expected) {
                (Err(_), None) => Outcome::Pass,
                (Ok(u), None) => Outcome::Fail(format!("expected failure, got {:?}", u.href())),
                (Err(_), Some(_)) => Outcome::Fail("unexpected parse failure".into()),
                (Ok(u), Some(fields)) => compare(&u, fields),
            }
        }
        Job::Setter {
            href,
            attr,
            value,
            expected,
        } => {
            let Ok(mut url) = Url::parse(href) else {
                return Outcome::Fail("href failed to parse".into());
            };
            set(&mut url, attr, value);
            compare(&url, expected)
        }
        Job::Host { input, output } => {
            let parsed = Url::parse(&format!("https://{input}/x"));
            match (parsed, output) {
                (Err(_), None) => Outcome::Pass,
                (Ok(u), None) => Outcome::Fail(format!(
                    "expected failure, got host {:?}",
                    u.host_with_port()
                )),
                (Err(_), Some(_)) => Outcome::Fail("unexpected failure".into()),
                (Ok(u), Some(out)) => compare(
                    &u,
                    &vec![
                        ("host".into(), out.clone()),
                        ("hostname".into(), out.clone()),
                        ("pathname".into(), "/x".into()),
                        ("href".into(), format!("https://{out}/x")),
                    ],
                ),
            }
        }
        Job::HostSetter {
            input,
            output,
            attr,
        } => {
            let Ok(mut url) = Url::parse("https://x/x") else {
                return Outcome::Fail("cannot parse https://x/x".into());
            };
            set(&mut url, attr, input);
            let want = output.clone().unwrap_or_else(|| "x".into());
            compare(&url, &vec![(attr.to_string(), want)])
        }
        Job::DataUrl { input, expected } => {
            let got = run_data_url(input);
            if &got == expected {
                Outcome::Pass
            } else {
                Outcome::Fail(format!("expected {expected:?}, got {got:?}"))
            }
        }
        Job::Base64 { input, expected } => {
            let got = run_data_url(&format!("data:;base64,{input}")).map(|(_, body)| body);
            if &got == expected {
                Outcome::Pass
            } else {
                Outcome::Fail(format!("expected {expected:?}, got {got:?}"))
            }
        }
    }
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    let opts = match Options::parse(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("xtask: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut ids = Vec::new();
    let mut jobs = Vec::new();
    if let Err(e) = suites::require(&WPT).and_then(|wpt| collect(&wpt, &opts, &mut ids, &mut jobs))
    {
        eprintln!("xtask: {e}");
        return ExitCode::FAILURE;
    }
    eprintln!("xtask: collected {} URL cases", jobs.len());
    let outcomes = report::run_parallel(&jobs, run_job);

    // Per-file pass rates.
    let mut per_file: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for (id, outcome) in ids.iter().zip(&outcomes) {
        let file = id.split(' ').next().unwrap_or(id);
        let entry = per_file.entry(file).or_default();
        entry.1 += 1;
        if matches!(outcome, Outcome::Pass) {
            entry.0 += 1;
        }
    }
    for (file, (pass, total)) in &per_file {
        println!(
            "  {file}: {pass}/{total} ({:.2}%)",
            *pass as f64 * 100.0 / (*total).max(1) as f64
        );
    }

    let run = report::Run {
        name: "url",
        command: "cargo xtask url",
        sources: &[&WPT],
    };
    report::finish(&run, &ids, &outcomes, &opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lone_surrogates_are_replaced() {
        let fixed = fix_lone_surrogates(r#"["\uD800x", "😀", "\\uD800", "\uDC00"]"#);
        let v: Value = serde_json::from_str(&fixed).unwrap();
        assert_eq!(v[0], "\u{FFFD}x");
        assert_eq!(v[1], "\u{1F600}");
        assert_eq!(v[2], "\\uD800");
        assert_eq!(v[3], "\u{FFFD}");
    }
}
