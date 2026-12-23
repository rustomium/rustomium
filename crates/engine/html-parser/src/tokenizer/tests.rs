use super::*;

/// Tokenizes `chunks` (fed one by one) starting in `state`, merging adjacent
/// character tokens. Returns tokens (without EOF) and errors.
fn run_chunks(chunks: &[&str], state: State, last: Option<&str>) -> (Vec<Token>, Vec<ParseError>) {
    let mut tok = Tokenizer::with_error_sink(Vec::new());
    tok.set_state(state);
    tok.set_last_start_tag(last);
    let mut out: Vec<Token> = Vec::new();
    let push = |out: &mut Vec<Token>, t: Token| match (out.last_mut(), t) {
        (Some(Token::Characters(prev)), Token::Characters(next)) => prev.push_str(&next),
        (_, t) => out.push(t),
    };
    for chunk in chunks {
        tok.feed(chunk);
        while let Some(t) = tok.next_token() {
            push(&mut out, t);
        }
    }
    tok.end();
    while let Some(t) = tok.next_token() {
        push(&mut out, t);
    }
    assert_eq!(out.pop(), Some(Token::Eof), "EOF must be last");
    assert!(tok.is_finished());
    (out, tok.into_error_sink())
}

fn toks(input: &str) -> Vec<Token> {
    run_chunks(&[input], State::Data, None).0
}

fn codes(input: &str) -> Vec<ErrorCode> {
    run_chunks(&[input], State::Data, None)
        .1
        .iter()
        .map(|e| e.code)
        .collect()
}

fn chars(s: &str) -> Token {
    Token::Characters(s.into())
}

fn start(name: &str, attrs: &[(&str, &str)]) -> Token {
    Token::StartTag(Tag {
        name: name.into(),
        self_closing: false,
        attributes: attrs
            .iter()
            .map(|(n, v)| Attribute {
                name: (*n).into(),
                value: (*v).into(),
            })
            .collect(),
        duplicate_attributes: false,
    })
}

fn end(name: &str) -> Token {
    Token::EndTag(Tag {
        name: name.into(),
        ..Tag::default()
    })
}

fn attr_value(input: &str) -> String {
    match toks(input).first() {
        Some(Token::StartTag(t)) => t.attributes[0].value.clone(),
        other => panic!("expected a start tag, got {other:?}"),
    }
}

#[test]
fn basic_document() {
    assert_eq!(
        toks("<!DOCTYPE html><p id=a CLASS='b c'>x</p><!--c--><br/>"),
        vec![
            Token::Doctype(Doctype {
                name: Some("html".into()),
                ..Doctype::default()
            }),
            start("p", &[("id", "a"), ("class", "b c")]),
            chars("x"),
            end("p"),
            Token::Comment("c".into()),
            Token::StartTag(Tag {
                name: "br".into(),
                self_closing: true,
                ..Tag::default()
            }),
        ]
    );
}

#[test]
fn char_refs_without_semicolon_in_attributes() {
    // Historical: followed by '=' or alphanumeric → left alone, no error.
    assert_eq!(attr_value("<a href='?x=1&amp=2'>"), "?x=1&amp=2");
    assert_eq!(attr_value("<a href='&notit'>"), "&notit");
    assert_eq!(codes("<a href='&notit'>"), vec![]);
    // Otherwise resolved, with a missing-semicolon error.
    assert_eq!(attr_value("<a href='&amp-x'>"), "&-x");
    assert_eq!(
        codes("<a href='&amp-x'>"),
        vec![ErrorCode::MissingSemicolonAfterCharacterReference]
    );
    assert_eq!(attr_value("<a href=&amp>"), "&");
    assert_eq!(attr_value("<a href='&amp;x'>"), "&x");
    // Unquoted value, next char alphanumeric.
    assert_eq!(attr_value("<a b=&lta>"), "&lta");
    // In text the longest prefix match wins.
    assert_eq!(toks("I'm &notit; I"), vec![chars("I'm \u{AC}it; I")]);
    assert_eq!(toks("I'm &notin; I"), vec![chars("I'm \u{2209} I")]);
    // Unknown references.
    assert_eq!(toks("&zzzz;"), vec![chars("&zzzz;")]);
    assert_eq!(
        codes("&zzzz;"),
        vec![ErrorCode::UnknownNamedCharacterReference]
    );
    assert_eq!(toks("&"), vec![chars("&")]);
    assert_eq!(toks("&#"), vec![chars("&#")]);
    assert_eq!(toks("&#x;"), vec![chars("&#x;")]);
}

#[test]
fn numeric_char_refs() {
    let one = |input: &str| {
        let (t, e) = run_chunks(&[input], State::Data, None);
        (t, e.iter().map(|e| e.code).collect::<Vec<_>>())
    };
    assert_eq!(
        one("&#x0;"),
        (
            vec![chars("\u{FFFD}")],
            vec![ErrorCode::NullCharacterReference]
        )
    );
    assert_eq!(
        one("&#xD800;"),
        (
            vec![chars("\u{FFFD}")],
            vec![ErrorCode::SurrogateCharacterReference]
        )
    );
    assert_eq!(
        one("&#xFFFE;"),
        (
            vec![chars("\u{FFFE}")],
            vec![ErrorCode::NoncharacterCharacterReference]
        )
    );
    assert_eq!(
        one("&#x80;"),
        (
            vec![chars("\u{20AC}")],
            vec![ErrorCode::ControlCharacterReference]
        )
    );
    assert_eq!(
        one("&#x81;"),
        (
            vec![chars("\u{81}")],
            vec![ErrorCode::ControlCharacterReference]
        )
    );
    assert_eq!(
        one("&#13;"),
        (
            vec![chars("\r")],
            vec![ErrorCode::ControlCharacterReference]
        )
    );
    assert_eq!(
        one("&#x110000;"),
        (
            vec![chars("\u{FFFD}")],
            vec![ErrorCode::CharacterReferenceOutsideUnicodeRange]
        )
    );
    assert_eq!(
        one("&#99999999999999999999;"),
        (
            vec![chars("\u{FFFD}")],
            vec![ErrorCode::CharacterReferenceOutsideUnicodeRange]
        )
    );
    assert_eq!(
        one("&#65x"),
        (
            vec![chars("Ax")],
            vec![ErrorCode::MissingSemicolonAfterCharacterReference]
        )
    );
    assert_eq!(one("&#X41;"), (vec![chars("A")], vec![]));
    assert_eq!(attr_value("<a b='&#x41'>"), "A");
}

#[test]
fn appropriate_end_tags() {
    let run = |input: &str, state, last| run_chunks(&[input], state, last).0;
    assert_eq!(
        run("a</title>b", State::Rcdata, Some("title")),
        vec![chars("a"), end("title"), chars("b")]
    );
    assert_eq!(
        run("a</TITLE >", State::Rcdata, Some("title")),
        vec![chars("a"), end("title")]
    );
    assert_eq!(
        run("a</titlex>", State::Rcdata, Some("title")),
        vec![chars("a</titlex>")]
    );
    assert_eq!(
        run("a</title>", State::Rcdata, None),
        vec![chars("a</title>")]
    );
    assert_eq!(
        run("&amp;</style>", State::Rawtext, Some("style")),
        vec![chars("&amp;"), end("style")]
    );
    assert_eq!(
        run("&amp;</title>", State::Rcdata, Some("title")),
        vec![chars("&"), end("title")]
    );
    assert_eq!(
        run(
            "<!--<script></script>--></script>",
            State::ScriptData,
            Some("script")
        ),
        vec![chars("<!--<script></script>-->"), end("script")]
    );
    assert_eq!(
        run("</script", State::ScriptData, Some("script")),
        vec![chars("</script")]
    );
    assert_eq!(
        run("<p>&lt;", State::Plaintext, None),
        vec![chars("<p>&lt;")]
    );
}

#[test]
fn eof_in_various_states() {
    assert_eq!(toks("<"), vec![chars("<")]);
    assert_eq!(toks("</"), vec![chars("</")]);
    assert_eq!(toks("<a b='c"), vec![]);
    assert_eq!(codes("<a b='c"), vec![ErrorCode::EofInTag]);
    assert_eq!(toks("<!--x"), vec![Token::Comment("x".into())]);
    assert_eq!(codes("<!--x"), vec![ErrorCode::EofInComment]);
    assert_eq!(toks("<!x"), vec![Token::Comment("x".into())]);
    assert_eq!(
        toks("<!DOCTYPE"),
        vec![Token::Doctype(Doctype {
            force_quirks: true,
            ..Doctype::default()
        })]
    );
    assert_eq!(
        toks("<!DOCTYPE html PUBLIC \"x"),
        vec![Token::Doctype(Doctype {
            name: Some("html".into()),
            public_id: Some("x".into()),
            force_quirks: true,
            ..Doctype::default()
        })]
    );
    assert_eq!(toks("<?pi data"), vec![]);
    assert_eq!(
        codes("<?pi data"),
        vec![ErrorCode::EofInProcessingInstruction]
    );
    let (t, e) = run_chunks(&["<!--<script>"], State::ScriptData, Some("script"));
    assert_eq!(t, vec![chars("<!--<script>")]);
    assert_eq!(e[0].code, ErrorCode::EofInScriptHtmlCommentLikeText);
    let (t, e) = run_chunks(&["a]]"], State::CdataSection, None);
    assert_eq!(t, vec![chars("a]]")]);
    assert_eq!(e[0].code, ErrorCode::EofInCdata);
    assert_eq!(toks(""), vec![]);
}

#[test]
fn processing_instructions() {
    assert_eq!(
        toks("<?foo bar??>x"),
        vec![
            Token::ProcessingInstruction {
                target: "foo".into(),
                data: "bar?".into()
            },
            chars("x"),
        ]
    );
    assert_eq!(
        toks("<?xml version='1.0'?>"),
        vec![Token::Comment("?xml version='1.0'?".into())]
    );
    assert_eq!(
        codes("<?xml ?>"),
        vec![ErrorCode::DisallowedProcessingInstructionTarget]
    );
    assert_eq!(toks("<?1>"), vec![Token::Comment("?1".into())]);
    assert_eq!(toks("<?a.b>"), vec![Token::Comment("?a.b".into())]);
}

#[test]
fn duplicate_attributes_keep_first() {
    let Token::StartTag(mut tag) = start("a", &[("x", "1"), ("y", "")]) else {
        unreachable!();
    };
    tag.duplicate_attributes = true;
    assert_eq!(toks("<a x=1 X=2 y>"), vec![Token::StartTag(tag)]);
    assert_eq!(codes("<a x=1 X=2>"), vec![ErrorCode::DuplicateAttribute]);
}

#[test]
fn end_tag_errors() {
    assert_eq!(codes("</a b>"), vec![ErrorCode::EndTagWithAttributes]);
    assert_eq!(codes("</a/>"), vec![ErrorCode::EndTagWithTrailingSolidus]);
}

#[test]
fn newline_normalization_across_chunks() {
    let run = |chunks: &[&str]| run_chunks(chunks, State::Data, None).0;
    assert_eq!(run(&["a\r\nb\rc"]), vec![chars("a\nb\nc")]);
    assert_eq!(run(&["a\r", "\nb"]), vec![chars("a\nb")]);
    assert_eq!(run(&["a\r", "\r\n"]), vec![chars("a\n\n")]);
    assert_eq!(run(&["a\r", "", "\nb"]), vec![chars("a\nb")]);
    assert_eq!(run(&["a\r"]), vec![chars("a\n")]);
    assert_eq!(attr_value("<a b='1\r\n2'>"), "1\n2");
}

#[test]
fn incremental_lookahead() {
    let run = |chunks: &[&str]| run_chunks(chunks, State::Data, None).0;
    assert_eq!(run(&["&no", "tin;"]), vec![chars("\u{2209}")]);
    assert_eq!(run(&["&no", "t"]), vec![chars("\u{AC}")]);
    assert_eq!(
        run(&["<a b='&amp", "=1'>"]),
        vec![start("a", &[("b", "&amp=1")])]
    );
    assert_eq!(
        run(&["<!", "-", "-x--", ">"]),
        vec![Token::Comment("x".into())]
    );
    assert_eq!(
        run(&["<!DOC", "TYPE html PUB", "LIC \"p\">"]),
        vec![Token::Doctype(Doctype {
            name: Some("html".into()),
            public_id: Some("p".into()),
            ..Doctype::default()
        })]
    );
    // Character-by-character feeding gives the same result as one chunk.
    let input = "<!DOCTYPE html><p a='&notin;&not=x'>a&amp;b&#x41;<!--c-->\r\n<?x y?></p>";
    let split: Vec<String> = input.chars().map(String::from).collect();
    let split: Vec<&str> = split.iter().map(String::as_str).collect();
    assert_eq!(run(&split), toks(input));
}

#[test]
fn error_positions() {
    let (_, e) = run_chunks(&["ab\n\u{1F600}<a x=1 x=2>"], State::Data, None);
    assert_eq!(e.len(), 1);
    assert_eq!(e[0].code, ErrorCode::DuplicateAttribute);
    // Columns count UTF-16 code units, like html5lib-tests and DevTools.
    assert_eq!((e[0].position.line, e[0].position.column), (2, 11));
    assert_eq!(e[0].position.offset, 3 + 4 + 8);
    let (_, e) = run_chunks(&["\u{1}"], State::Data, None);
    assert_eq!(e[0].code, ErrorCode::ControlCharacterInInputStream);
    assert_eq!((e[0].position.line, e[0].position.column), (1, 1));
    let (_, e) = run_chunks(&["x\u{FDD0}"], State::Data, None);
    assert_eq!(e[0].code, ErrorCode::NoncharacterInInputStream);
    assert_eq!(e[0].position.column, 2);
}

#[test]
fn null_handling() {
    assert_eq!(toks("a\0b"), vec![chars("a\0b")]);
    let (t, _) = run_chunks(&["a\0b"], State::Rcdata, None);
    assert_eq!(t, vec![chars("a\u{FFFD}b")]);
    assert_eq!(toks("<a\0>"), vec![start("a\u{FFFD}", &[])]);
    assert_eq!(toks("<!--\0-->"), vec![Token::Comment("\u{FFFD}".into())]);
}

#[test]
fn cdata_depends_on_foreign_content() {
    assert_eq!(
        toks("<![CDATA[x]]>"),
        vec![Token::Comment("[CDATA[x]]".into())]
    );
    let mut tok = Tokenizer::new();
    tok.set_foreign_content(true);
    tok.feed("<![CDATA[a]b]]c]]]>d");
    tok.end();
    let all: Vec<Token> = std::iter::from_fn(|| tok.next_token()).collect();
    let text: String = all
        .iter()
        .filter_map(|t| match t {
            Token::Characters(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "a]b]]c]d");
}

#[test]
fn large_input_is_compacted() {
    let mut tok = Tokenizer::with_error_sink(Vec::new());
    let line = "<p class=x>hello &amp; world</p>\n";
    let n = 10_000;
    for _ in 0..n {
        tok.feed(line);
        while tok.next_token().is_some() {}
    }
    tok.feed("<a x x>");
    tok.end();
    let mut tags = 0;
    while let Some(t) = tok.next_token() {
        if matches!(t, Token::StartTag(_)) {
            tags += 1;
        }
    }
    assert_eq!(tags, 1);
    assert!(tok.buf.len() < line.len() * n / 2, "buffer was compacted");
    let errors = tok.into_error_sink();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].position.line, u32::try_from(n + 1).unwrap());
    assert_eq!(errors[0].position.column, 7);
    assert_eq!(errors[0].position.offset, line.len() * n + 6);
}

#[test]
fn sink_switches_state() {
    #[derive(Debug, Default)]
    struct Builder {
        log: Vec<Token>,
    }
    impl TokenSink for Builder {
        fn process_token<E: ParseErrorSink>(
            &mut self,
            token: Token,
            tokenizer: &mut Tokenizer<E>,
        ) -> SinkResult {
            if let Token::StartTag(tag) = &token
                && tag.name == "style"
            {
                tokenizer.set_state(State::Rawtext);
            }
            let pause = matches!(&token, Token::EndTag(t) if t.name == "style");
            self.log.push(token);
            if pause {
                SinkResult::Pause
            } else {
                SinkResult::Continue
            }
        }
    }
    let mut tok = Tokenizer::new();
    let mut sink = Builder::default();
    tok.feed("<style><b></style><b>");
    assert_eq!(tok.run(&mut sink), RunOutcome::Paused);
    assert_eq!(
        sink.log,
        vec![start("style", &[]), chars("<b>"), end("style")]
    );
    assert_eq!(tok.run(&mut sink), RunOutcome::NeedInput);
    tok.end();
    assert_eq!(tok.run(&mut sink), RunOutcome::Finished);
    assert_eq!(sink.log[3], start("b", &[]));
    assert_eq!(sink.log[4], Token::Eof);
}
