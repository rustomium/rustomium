//! html5lib-tests runner for the HTML parser (`cargo xtask html5lib [filter]`).
//!
//! Runs html5lib-tests `tokenizer/*.test` (JSON) and the tree-construction
//! `.dat` files (now maintained in WPT, `html/syntax/parsing/resources/`): tokenizer
//! tests against `rustomium_html_parser::testing`, tree-construction tests through
//! the real DOM via `rustomium_dom::testing`. Parse-error counts/codes are not
//! compared yet; only tokens and trees are. The `scripted_*.dat` cases run their scripts
//! (`document.write`, DOM mutation from `<script>`) through the real engine
//! (`rustomium_script::testing`). Expectations: `tests/expectations/html5lib.txt`.

use std::path::Path;
use std::process::ExitCode;

use rustomium_html_parser::testing::{self, TestToken, TokenizerState};
use serde_json::Value;

use crate::report::{self, Options, Outcome};
use crate::suites::{self, HTML5LIB, WPT};

#[derive(Debug, PartialEq, Eq)]
struct TreeTest {
    data: String,
    fragment_context: Option<String>,
    scripting: bool,
    expected: String,
    /// Run the test's scripts (`scripted_*.dat`).
    scripted: bool,
}

#[derive(Debug)]
enum Job {
    Tree(TreeTest),
    Tokenize {
        input: String,
        state: TokenizerState,
        last_start_tag: Option<String>,
        expected: Result<Vec<TestToken>, String>,
    },
}

const DAT_SECTIONS: &[&str] = &[
    "#description",
    "#data",
    "#errors",
    "#new-errors",
    "#document-fragment",
    "#script-off",
    "#script-on",
    "#document",
];

/// Parses a tree-construction `.dat` file.
fn parse_dat(text: &str) -> Vec<TreeTest> {
    #[derive(Default)]
    struct Raw<'a> {
        data: Vec<&'a str>,
        fragment: Vec<&'a str>,
        document: Vec<&'a str>,
        script_off: bool,
    }
    fn finish(raw: Raw<'_>, out: &mut Vec<TreeTest>) {
        let mut document = raw.document;
        while document.last().is_some_and(|l| l.is_empty()) {
            document.pop();
        }
        out.push(TreeTest {
            data: raw.data.join("\n"),
            fragment_context: raw.fragment.first().map(|f| f.trim().to_owned()),
            scripting: !raw.script_off,
            expected: document.join("\n"),
            scripted: false,
        });
    }

    let mut out = Vec::new();
    let mut current: Option<Raw<'_>> = None;
    let mut section = "";
    for line in text.lines() {
        if DAT_SECTIONS.contains(&line) {
            // A test starts with `#description` (optional) or `#data`.
            let starts_test = line == "#description"
                || (line == "#data" && !(section == "#description" && current.is_some()));
            if starts_test {
                if let Some(raw) = current.take() {
                    finish(raw, &mut out);
                }
                current = Some(Raw::default());
            }
            if line == "#script-off"
                && let Some(raw) = current.as_mut()
            {
                raw.script_off = true;
            }
            section = line;
            continue;
        }
        let Some(raw) = current.as_mut() else {
            continue;
        };
        match section {
            "#data" => raw.data.push(line),
            "#document-fragment" => raw.fragment.push(line),
            "#document" => raw.document.push(line),
            _ => {}
        }
    }
    if let Some(raw) = current {
        finish(raw, &mut out);
    }
    out
}

/// Decodes `\uXXXX` escapes used by tests marked `doubleEscaped`.
/// Lone surrogates (not representable in Rust strings) become U+FFFD.
fn unescape(s: &str) -> String {
    fn hex4(chars: &[char]) -> Option<u32> {
        if chars.len() < 4 {
            return None;
        }
        u32::from_str_radix(&chars[..4].iter().collect::<String>(), 16).ok()
    }
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\'
            && chars.get(i + 1) == Some(&'u')
            && let Some(hi) = hex4(&chars[i + 2..])
        {
            i += 6;
            if (0xD800..0xDC00).contains(&hi)
                && chars.get(i) == Some(&'\\')
                && chars.get(i + 1) == Some(&'u')
                && let Some(lo) = hex4(&chars[i + 2..]).filter(|lo| (0xDC00..0xE000).contains(lo))
            {
                i += 6;
                let cp = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
                out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                continue;
            }
            out.push(char::from_u32(hi).unwrap_or('\u{FFFD}'));
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn json_str(v: &Value, unesc: bool) -> Result<String, String> {
    v.as_str()
        .map(|s| if unesc { unescape(s) } else { s.to_owned() })
        .ok_or_else(|| format!("expected string, got {v}"))
}

fn json_opt_str(v: &Value, unesc: bool) -> Result<Option<String>, String> {
    if v.is_null() {
        Ok(None)
    } else {
        json_str(v, unesc).map(Some)
    }
}

fn token_from_json(v: &Value, unesc: bool) -> Result<TestToken, String> {
    let parts = v
        .as_array()
        .ok_or_else(|| format!("token is not an array: {v}"))?;
    let arg = |i: usize| parts.get(i).unwrap_or(&Value::Null);
    let kind = arg(0).as_str().unwrap_or_default();
    Ok(match kind {
        "DOCTYPE" => TestToken::Doctype {
            name: json_opt_str(arg(1), unesc)?,
            public_id: json_opt_str(arg(2), unesc)?,
            system_id: json_opt_str(arg(3), unesc)?,
            // html5lib's last field is "correctness", the inverse of force-quirks.
            force_quirks: !arg(4).as_bool().unwrap_or(false),
        },
        "StartTag" => TestToken::StartTag {
            name: json_str(arg(1), unesc)?,
            attributes: arg(2)
                .as_object()
                .map(|attrs| {
                    attrs
                        .iter()
                        .map(|(k, v)| {
                            Ok((
                                if unesc { unescape(k) } else { k.clone() },
                                json_str(v, unesc)?,
                            ))
                        })
                        .collect::<Result<Vec<_>, String>>()
                })
                .transpose()?
                .unwrap_or_default(),
            self_closing: arg(3).as_bool().unwrap_or(false),
        },
        "EndTag" => TestToken::EndTag {
            name: json_str(arg(1), unesc)?,
        },
        "Comment" => TestToken::Comment(json_str(arg(1), unesc)?),
        "ProcessingInstruction" => TestToken::ProcessingInstruction {
            target: json_str(arg(1), unesc)?,
            data: json_opt_str(arg(2), unesc)?.unwrap_or_default(),
        },
        "Character" => TestToken::Character(json_str(arg(1), unesc)?),
        other => return Err(format!("unknown token kind {other:?}")),
    })
}

/// Merges adjacent character tokens and sorts attributes so streams compare structurally.
fn normalize(tokens: Vec<TestToken>) -> Vec<TestToken> {
    let mut out: Vec<TestToken> = Vec::with_capacity(tokens.len());
    for token in tokens {
        match (out.last_mut(), token) {
            (Some(TestToken::Character(prev)), TestToken::Character(next)) => prev.push_str(&next),
            (
                _,
                TestToken::StartTag {
                    name,
                    mut attributes,
                    self_closing,
                },
            ) => {
                attributes.sort();
                out.push(TestToken::StartTag {
                    name,
                    attributes,
                    self_closing,
                });
            }
            (_, token) => out.push(token),
        }
    }
    out
}

fn tokenizer_state(name: &str) -> Option<TokenizerState> {
    Some(match name {
        "Data state" => TokenizerState::Data,
        "PLAINTEXT state" => TokenizerState::Plaintext,
        "RCDATA state" => TokenizerState::Rcdata,
        "RAWTEXT state" => TokenizerState::Rawtext,
        "Script data state" => TokenizerState::ScriptData,
        "CDATA section state" => TokenizerState::CdataSection,
        _ => return None,
    })
}

fn sorted_files(dir: &Path, ext: &str) -> Result<Vec<std::path::PathBuf>, String> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == ext))
        .collect();
    files.sort();
    Ok(files)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .expect("file has a name")
        .to_string_lossy()
        .into_owned()
}

fn collect_tokenizer(
    root: &Path,
    opts: &Options,
    ids: &mut Vec<String>,
    jobs: &mut Vec<Job>,
) -> Result<(), String> {
    for path in sorted_files(&root.join("tokenizer"), "test")? {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let json: Value =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let name = file_name(&path);
        // `xmlViolationTests` describe an XML-compatible mode we do not implement.
        let tests = json
            .get("tests")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for (n, test) in tests.iter().enumerate() {
            let unesc = test
                .get("doubleEscaped")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let input = json_str(test.get("input").unwrap_or(&Value::Null), unesc)?;
            let expected = test
                .get("output")
                .and_then(Value::as_array)
                .ok_or_else(|| "missing output".to_owned())
                .and_then(|out| {
                    out.iter()
                        .map(|t| token_from_json(t, unesc))
                        .collect::<Result<Vec<_>, _>>()
                })
                .map(normalize);
            let last_start_tag = test
                .get("lastStartTag")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let states: Vec<String> = test
                .get("initialStates")
                .and_then(Value::as_array)
                .map(|s| {
                    s.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_else(|| vec!["Data state".to_owned()]);
            for state_name in states {
                let id = format!("tokenizer/{name}#{} ({state_name})", n + 1);
                if !opts.matches(&id) {
                    continue;
                }
                let Some(state) = tokenizer_state(&state_name) else {
                    return Err(format!("{id}: unknown initial state"));
                };
                ids.push(id);
                jobs.push(Job::Tokenize {
                    input: input.clone(),
                    state,
                    last_start_tag: last_start_tag.clone(),
                    expected: expected.clone(),
                });
            }
        }
    }
    Ok(())
}

fn collect_tree(
    root: &Path,
    opts: &Options,
    ids: &mut Vec<String>,
    jobs: &mut Vec<Job>,
) -> Result<(), String> {
    let dir = root
        .join("html")
        .join("syntax")
        .join("parsing")
        .join("resources");
    for path in sorted_files(&dir, "dat")? {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let name = file_name(&path);
        for (n, mut test) in parse_dat(&text).into_iter().enumerate() {
            test.scripted = name.starts_with("scripted_");
            let id = format!("tree-construction/{name}#{}", n + 1);
            if opts.matches(&id) {
                ids.push(id);
                jobs.push(Job::Tree(test));
            }
        }
    }
    Ok(())
}

fn run_job(job: &Job) -> Outcome {
    match job {
        Job::Tree(t) => {
            let actual = if t.scripted && t.fragment_context.is_none() && t.scripting {
                rustomium_script::testing::tree_construction_scripted(&t.data)
            } else {
                rustomium_dom::testing::tree_construction(
                    &t.data,
                    t.fragment_context.as_deref(),
                    t.scripting,
                )
            };
            if actual.trim_end_matches('\n') == t.expected {
                Outcome::Pass
            } else {
                Outcome::Fail(format!(
                    "tree mismatch\n--- expected\n{}\n--- actual\n{actual}",
                    t.expected
                ))
            }
        }
        Job::Tokenize {
            input,
            state,
            last_start_tag,
            expected,
        } => {
            let expected = match expected {
                Ok(e) => e,
                Err(e) => return Outcome::Fail(format!("bad test data: {e}")),
            };
            match testing::tokenize(input, *state, last_start_tag.as_deref()) {
                Err(testing::Unimplemented) => Outcome::Unimplemented,
                Ok(actual) => {
                    let actual = normalize(actual);
                    if &actual == expected {
                        Outcome::Pass
                    } else {
                        Outcome::Fail(format!(
                            "token mismatch: expected {expected:?}, got {actual:?}"
                        ))
                    }
                }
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
    let started = std::time::Instant::now();
    let collected = suites::require(&HTML5LIB).and_then(|tokenizer_root| {
        let wpt_root = suites::require(&WPT)?;
        collect_tokenizer(&tokenizer_root, &opts, &mut ids, &mut jobs)?;
        collect_tree(&wpt_root, &opts, &mut ids, &mut jobs)
    });
    if let Err(e) = collected {
        eprintln!("xtask: {e}");
        return ExitCode::FAILURE;
    }
    eprintln!(
        "xtask: collected {} html5lib cases in {:.1?}",
        jobs.len(),
        started.elapsed()
    );
    let started = std::time::Instant::now();
    let outcomes = report::run_parallel(&jobs, run_job);
    eprintln!("xtask: ran in {:.1?}", started.elapsed());
    let run = report::Run {
        name: "html5lib",
        command: "cargo xtask html5lib",
        sources: &[&HTML5LIB, &WPT],
    };
    report::finish(&run, &ids, &outcomes, &opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dat_documents_and_fragments() {
        let dat = "#data\nTest\n#errors\n(1,0): expected-doctype\n#document\n| <html>\n|   <head>\n|   <body>\n|     \"Test\"\n\n#data\n<td>x\n#errors\n#document-fragment\ntr\n#script-off\n#document\n| <td>\n|   \"x\"\n";
        let tests = parse_dat(dat);
        assert_eq!(tests.len(), 2);
        assert_eq!(tests[0].data, "Test");
        assert_eq!(
            tests[0].expected,
            "| <html>\n|   <head>\n|   <body>\n|     \"Test\""
        );
        assert!(tests[0].scripting && tests[0].fragment_context.is_none());
        assert_eq!(tests[1].fragment_context.as_deref(), Some("tr"));
        assert!(!tests[1].scripting);
    }

    #[test]
    fn parses_dat_descriptions() {
        let dat = "#data
a
#errors
#document
| \"a\"

#description
why
it matters
#data
b
#errors
#document
| \"b\"
";
        let tests = parse_dat(dat);
        assert_eq!(tests.len(), 2);
        assert_eq!(tests[0].expected, "| \"a\"");
        assert_eq!(tests[1].data, "b");
        assert_eq!(tests[1].expected, "| \"b\"");
    }

    #[test]
    fn unescapes_surrogate_pairs_and_lone_surrogates() {
        assert_eq!(
            unescape("a\\u0041\\uD83D\\uDE00\\uDC00"),
            "aA\u{1F600}\u{FFFD}"
        );
    }

    #[test]
    fn normalize_merges_characters_and_sorts_attributes() {
        let tokens = vec![
            TestToken::Character("a".into()),
            TestToken::Character("b".into()),
            TestToken::StartTag {
                name: "p".into(),
                attributes: vec![("z".into(), "1".into()), ("a".into(), "2".into())],
                self_closing: false,
            },
        ];
        assert_eq!(
            normalize(tokens),
            vec![
                TestToken::Character("ab".into()),
                TestToken::StartTag {
                    name: "p".into(),
                    attributes: vec![("a".into(), "2".into()), ("z".into(), "1".into())],
                    self_closing: false,
                },
            ]
        );
    }
}
