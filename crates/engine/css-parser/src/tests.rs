use super::*;

fn toks(s: &str) -> Vec<Token> {
    tokenize(s).into_iter().map(|(t, _)| t).collect()
}

fn ident(s: &str) -> Token {
    Token::Ident(s.into())
}

#[test]
fn tokenizes_basic_tokens() {
    assert_eq!(
        toks("a{b:c}"),
        vec![
            ident("a"),
            Token::OpenCurly,
            ident("b"),
            Token::Colon,
            ident("c"),
            Token::CloseCurly
        ]
    );
    assert_eq!(toks("/* x */ /**/"), vec![Token::Whitespace]);
    assert_eq!(
        toks("<!-- -->"),
        vec![Token::Cdo, Token::Whitespace, Token::Cdc]
    );
    assert!(matches!(&toks("#fff")[0], Token::Hash { value, is_id: true } if &**value == "fff"));
    assert!(matches!(&toks("#0a")[0], Token::Hash { is_id: false, .. }));
    assert_eq!(toks("@media"), vec![Token::AtKeyword("media".into())]);
}

#[test]
fn tokenizes_numbers() {
    let t = toks("12px -3.5% +4 1e3 .5em");
    match &t[0] {
        Token::Dimension(n, u) => {
            assert_eq!(n.value, 12.0);
            assert!(n.is_integer);
            assert_eq!(&**u, "px");
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(&t[2], Token::Percentage(n) if n.value == -3.5 && !n.is_integer));
    assert!(matches!(&t[4], Token::Number(n) if n.value == 4.0 && n.has_sign));
    assert!(matches!(&t[6], Token::Number(n) if n.value == 1000.0 && !n.is_integer));
    assert!(matches!(&t[8], Token::Dimension(n, u) if n.value == 0.5 && &**u == "em"));
}

#[test]
fn tokenizes_strings_urls_and_escapes() {
    assert_eq!(toks("'a\\62 c'"), vec![Token::String("abc".into())]);
    assert_eq!(
        toks("\"a\nb"),
        vec![Token::BadString, Token::Whitespace, ident("b")]
    );
    assert_eq!(toks("url( x.png )"), vec![Token::Url("x.png".into())]);
    assert_eq!(toks("url(a b)"), vec![Token::BadUrl]);
    assert_eq!(
        toks("url('x')"),
        vec![
            Token::Function("url".into()),
            Token::String("x".into()),
            Token::CloseParen
        ]
    );
    assert_eq!(toks("\\31 0"), vec![ident("10")]);
    assert_eq!(toks("\\0"), vec![ident("\u{FFFD}")]);
}

#[test]
fn preprocessing_and_locations() {
    assert_eq!(preprocess("a\r\nb\rc\x0Cd\0"), "a\nb\nc\nd\u{FFFD}");
    let t = tokenize("a\n  bb");
    assert_eq!(
        t[2].1,
        SourceLocation {
            offset: 4,
            line: 2,
            column: 3
        }
    );
}

#[test]
fn parses_stylesheet_rules() {
    let p = parse_stylesheet("<!-- a { color: red } --> @import 'x.css'; b{}");
    assert_eq!(p.output.len(), 3);
    match &p.output[0] {
        Ok(Rule::Qualified(q)) => {
            assert_eq!(q.prelude[0].ident(), Some("a"));
            let items = parse_block_contents_from(q.block.clone());
            assert!(matches!(&items[0], BlockItem::Declaration(d) if &*d.name == "color"));
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(&p.output[1], Ok(Rule::At(a)) if &*a.name == "import" && a.block.is_none()));
}

#[test]
fn declarations_and_important() {
    let p = parse_block_contents("color: red !IMPORTANT; margin : 0 ;; --x: { a } ; bad; w: 1");
    let decls: Vec<_> = p
        .output
        .iter()
        .filter_map(|i| match i {
            BlockItem::Declaration(d) => Some(d),
            _ => None,
        })
        .collect();
    assert_eq!(decls.len(), 4);
    assert!(decls[0].important);
    assert_eq!(decls[0].value.len(), 1);
    assert!(!decls[1].important);
    assert_eq!(&*decls[2].name, "--x");
    assert!(
        p.output
            .iter()
            .any(|i| matches!(i, BlockItem::Error(e) if e.kind == ErrorKind::InvalidRule))
    );
}

#[test]
fn nested_rules_in_blocks() {
    let p = parse_block_contents("color: red; & .b { color: blue } .c { x: y } font: 1px x");
    let kinds: Vec<&str> = p
        .output
        .iter()
        .map(|i| match i {
            BlockItem::Declaration(_) => "d",
            BlockItem::Rule(_) => "r",
            BlockItem::Error(_) => "e",
        })
        .collect();
    assert_eq!(kinds, ["d", "r", "r", "d"]);
    // A custom-property-looking rule is dropped.
    let p = parse_block_contents("--a:b{c}");
    assert!(
        p.output
            .iter()
            .all(|i| matches!(i, BlockItem::Declaration(_)))
    );
}

#[test]
fn single_entry_points() {
    assert!(parse_one_rule("").output.is_err());
    assert_eq!(
        parse_one_rule("a{} b{}").output.unwrap_err().kind,
        ErrorKind::ExtraInput
    );
    assert!(parse_one_declaration("a: b").output.is_ok());
    assert!(parse_one_declaration(": b").output.is_err());
    assert!(parse_one_component_value(" x ").output.is_ok());
    assert_eq!(
        parse_one_component_value("x y").output.unwrap_err().kind,
        ErrorKind::ExtraInput
    );
}

#[test]
fn an_plus_b() {
    let anb = |s: &str| parse_an_plus_b(&parse_component_values(s).output);
    assert_eq!(anb("odd"), Some((2, 1)));
    assert_eq!(anb("EVEN"), Some((2, 0)));
    assert_eq!(anb("3"), Some((0, 3)));
    assert_eq!(anb("-n+3"), Some((-1, 3)));
    assert_eq!(anb("2n - 1"), Some((2, -1)));
    assert_eq!(anb("+n"), Some((1, 0)));
    assert_eq!(anb("+ n"), None);
    assert_eq!(anb("n-1"), Some((1, -1)));
    assert_eq!(anb("3n -1"), Some((3, -1)));
    assert_eq!(anb("3.5n"), None);
}

#[test]
fn urange() {
    let ur = |s: &str| parse_urange(&parse_component_values(s).output);
    assert_eq!(ur("U+26"), Some((0x26, 0x26)));
    assert_eq!(ur("u+0-7F"), Some((0, 0x7F)));
    assert_eq!(ur("U+0025-00FF"), Some((0x25, 0xFF)));
    assert_eq!(ur("u+4??"), Some((0x400, 0x4FF)));
    assert_eq!(ur("U+??????"), None);
    assert_eq!(ur("u+110000"), None);
    assert_eq!(ur("u+10-1"), None);
}

#[test]
fn serialization_round_trips() {
    for s in [
        "a b",
        "1px solid red",
        "calc(1px + 2%)",
        "'str\"ing'",
        "#abc",
        "-moz-x",
        "a/**/b",
        "1e3",
        "url(a.png)",
        "[x]{y}",
    ] {
        let v = parse_component_values(s).output;
        let text = serialize_component_values(&v);
        let again = parse_component_values(&text).output;
        let strip = |v: &[ComponentValue]| -> Vec<String> {
            v.iter()
                .map(|c| match c {
                    ComponentValue::Token(t, _) => format!("{t:?}"),
                    ComponentValue::Function(f) => format!("f{}{}", f.name, f.arguments.len()),
                    ComponentValue::Block(b) => format!("b{:?}{}", b.kind, b.contents.len()),
                })
                .collect()
        };
        assert_eq!(strip(&v), strip(&again), "{s} -> {text}");
    }
}

#[test]
fn encodings() {
    let (s, e) = decode_stylesheet_bytes(b"\xEF\xBB\xBFa", Some("iso-8859-2"), None);
    assert_eq!((s.as_str(), e), ("a", Encoding::Utf8));
    let (s, e) = decode_stylesheet_bytes(b"@charset \"ISO-8859-5\"; @\xE9", None, None);
    assert_eq!(e, Encoding::Iso8859_5);
    assert!(s.ends_with('щ'));
    let (_, e) = decode_stylesheet_bytes(b"x", Some("kamoulox"), Some("latin1"));
    assert_eq!(e, Encoding::Windows1252);
}

#[test]
fn never_panics_on_odd_input() {
    let inputs = [
        "",
        "\\",
        "url(",
        "'",
        "/*",
        "((((((((((",
        "}}}]]])))",
        "@",
        "#",
        "u+",
        "\u{FFFF}\u{10FFFF}",
        "a{b{c{d{",
        "1e99999 -1e99999",
        "\\110000",
    ];
    for s in inputs {
        let _ = parse_stylesheet(s);
        let _ = parse_block_contents(s);
        let _ = parse_declaration_list(s);
        let _ = parse_one_rule(s);
        let _ = parse_one_declaration(s);
        let _ = parse_an_plus_b(&parse_component_values(s).output);
        let _ = parse_urange(&parse_component_values(s).output);
        let _ = serialize_component_values(&parse_component_values(s).output);
    }
    let deep = "(".repeat(200_000);
    assert_eq!(parse_component_values(&deep).output.len(), 1);
}
