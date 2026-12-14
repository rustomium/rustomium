//! Parser unit tests for tricky grammar corners.

use crate::ast::{ExprKind, ForHead, PatKind, StmtKind};
use crate::{Program, parse_module, parse_script};

fn ok(src: &str) -> Program {
    match parse_script(src) {
        Ok(p) => p,
        Err(e) => panic!("expected {src:?} to parse, got {}", e.describe(src)),
    }
}

fn ok_module(src: &str) -> Program {
    match parse_module(src) {
        Ok(p) => p,
        Err(e) => panic!("expected module {src:?} to parse, got {}", e.describe(src)),
    }
}

fn bad(src: &str) {
    assert!(
        parse_script(src).is_err(),
        "expected {src:?} to be a SyntaxError"
    );
}

fn bad_module(src: &str) {
    assert!(
        parse_module(src).is_err(),
        "expected module {src:?} to be a SyntaxError"
    );
}

fn first_expr(p: &Program) -> &ExprKind {
    match &p.ast[p.body[0]].kind {
        StmtKind::Expr(e) => &p.ast[*e].kind,
        k => panic!("not an expression statement: {k:?}"),
    }
}

#[test]
fn smoke() {
    let p = ok("var a = 1; function f(x, y) { return x + y * 2; }");
    assert_eq!(p.body.len(), 2);
    assert!(!p.strict);
}

#[test]
fn asi() {
    ok("a\n++b");
    ok("return_ = 1\nx");
    ok("function f() { return\n1 }");
    ok("do x; while (0) y");
    ok("var a = 1\nvar b = 2");
    bad("a b");
    bad("throw\n1");
    ok("x\n/foo/g.test(y)");
    // `a \n (b)` is a call, not two statements.
    let p = ok("a\n(b)");
    assert!(matches!(first_expr(&p), ExprKind::Call { .. }));
    bad("for (a; b\n) {}");
    ok("let x = () => {}\n/re/");
}

#[test]
fn regex_vs_division() {
    let p = ok("a / b / c");
    assert!(matches!(first_expr(&p), ExprKind::Binary { .. }));
    let p = ok("/a/g");
    assert!(matches!(first_expr(&p), ExprKind::RegExp { .. }));
    ok("x = /[/]/.source");
    ok("if (/a/.test(b)) {}");
    ok("a = b\n/c/d");
    ok("(a) / 2");
    ok("a++ / 2");
    ok("+/x/");
    ok("`${/x/}`");
    ok("x = {} / 1");
    ok("{} /foo/");
    bad("/a/gg");
    bad("/(/");
    bad("/a/uv");
    ok("/(?<n>a)\\k<n>/u");
}

#[test]
fn cover_grammars() {
    ok("(a, b) => a");
    ok("([a, {b}], ...c) => 0");
    ok("({a = 1} = {})");
    ok("[{a = 1}] = [{}]");
    bad("({a = 1})");
    bad("({a = 1}).b");
    bad("[{a = 1}]");
    ok("({a: b.c} = d)");
    bad("({a: b.c}) => 0");
    bad("((a)) => 0");
    ok("[(a)] = b");
    bad("[({a})] = b");
    ok("(a, b);");
    bad("(...a)");
    bad("(a,)");
    ok("(a,) => 0");
    bad("[...a,] = b");
    ok("[...a] = b");
    ok("({__proto__: a, __proto__: b} = c)");
    bad("({__proto__: a, __proto__: b})");
    ok("async (a, b) => a");
    ok("async(a, b)");
    bad("async (a = await 1) => a");
    bad("function* g() { (a = yield) => 0 }");
    ok("function* g() { (a = function* () { yield }) => 0 }");
    bad("x => {} + 1");
    bad("() => {}()");
}

#[test]
fn let_as_identifier() {
    ok("var let = 1; let + 1;");
    ok("let\nx = 1");
    ok("if (a) let\nx = 1");
    bad("if (a) let [x] = y");
    bad("let let = 1");
    bad("'use strict'; var let = 1");
    ok("for (let in o) {}");
    bad("for (let of o) {}");
    ok("for (let.x in o) {}");
    bad("for (let.x of o) {}");
    ok("l\\u0065t = 1");
}

#[test]
fn async_arrow_line_terminators() {
    ok("async x => x");
    ok("async (x) => x");
    // A line break after `async` makes it an identifier.
    ok("async\nfunction f() {}");
    bad("async (x)\n=> x");
    bad("x\n=> x");
    let p = ok("async\n(x)");
    assert!(matches!(first_expr(&p), ExprKind::Call { .. }));
    ok("for (async of => {}; ;) break;");
    bad("for (async of []) ;");
    ok("async function f() { for await (async of []) ; }");
}

#[test]
fn strict_mode() {
    let p = ok("'use strict'; x = 1");
    assert!(p.strict);
    bad("'use strict'; with (a) {}");
    bad("'use strict'; 010");
    bad("'use strict'; '\\07'");
    bad("'\\07'; 'use strict';");
    ok("'\\07'; x");
    bad("'use strict'; eval = 1");
    bad("'use strict'; arguments++");
    bad("'use strict'; delete x");
    bad("function f(a, a) { 'use strict' }");
    ok("function f(a, a) {}");
    bad("function f(a = 1) { 'use strict' }");
    bad("function eval() { 'use strict' }");
    bad("function f(static) { 'use strict' }");
    bad("'use strict'; implements");
    ok("var implements");
}

#[test]
fn early_errors() {
    bad("let a; let a;");
    bad("let a; var a;");
    bad("var a; let a;");
    ok("var a; var a;");
    ok("function f() {} var f;");
    bad("let f; function f() {}");
    ok("{ function f() {} function f() {} }");
    bad("'use strict'; { function f() {} function f() {} }");
    bad("{ function* f() {} function f() {} }");
    bad("try {} catch (e) { let e; }");
    ok("try {} catch (e) { var e; }");
    bad("try {} catch ([e]) { var e; }");
    bad("function f(a) { let a; }");
    bad("label: label: ;");
    bad("break;");
    bad("x: while (1) { (() => { break x; }); }");
    bad("x: { continue x; }");
    ok("x: while (1) { continue x; }");
    ok("a: b: while (1) { continue a; }");
    bad("super.x");
    bad("function f() { super.x }");
    ok("({ f() { super.x } })");
    bad("class A { constructor() { super(); } }");
    ok("class A extends B { constructor() { super(); } }");
    bad("new.target");
    ok("function f() { new.target }");
    ok("function f() { () => new.target }");
    bad("a ?? b || c");
    ok("(a ?? b) || c");
    bad("-a ** 2");
    ok("(-a) ** 2");
    bad("({}) = 1");
    bad("a?.b = 1");
    bad("new a?.b()");
    bad("a?.b`c`");
    bad("class A { #x; m() { delete this.#x } }");
    bad("class A { m() { this.#y } }");
    ok("class A { #x; static m(o) { return #x in o } }");
    bad("class A { constructor() {} constructor() {} }");
    bad("class A { x = arguments }");
    ok("class A { x = () => this }");
    bad("class A { static prototype() {} }");
    ok("class A { static { var await2; } }");
    bad("class A { static { await } }");
    bad("function* g() { function* yield() {} }");
    bad("0_1");
    bad("1__0");
    bad("08n");
}

#[test]
fn modules() {
    let p = ok_module(
        "import a, { b as c, 'd e' as f } from 'm' with { type: 'json' }; export { a as default, c };",
    );
    assert!(p.strict);
    ok_module("export * as ns from 'm'; export * from 'n';");
    ok_module("export default function () {}");
    ok_module("export default class {}");
    ok_module("export default async function f() {}");
    ok_module("await 1;");
    ok_module("import.meta.url");
    bad("import.meta");
    bad_module("export { x }");
    bad_module("let a; export { a, a };");
    bad_module("export { 'a' }");
    bad_module("var await;");
    bad_module("<!-- x");
    bad_module("import { a, a } from 'm';");
    ok("import('m')");
    bad("import x from 'm'");
}

#[test]
fn ast_shapes() {
    let p = ok("for (const [a, b] of c) ;");
    let StmtKind::ForOf {
        left: ForHead::Var(d),
        ..
    } = &p.ast[p.body[0]].kind
    else {
        panic!("expected for-of");
    };
    assert!(matches!(
        p.ast[d.declarations[0].target].kind,
        PatKind::Array { .. }
    ));
    let p = ok("x = 'a\\u{1F600}'");
    let ExprKind::Assign { value, .. } = first_expr(&p) else {
        panic!()
    };
    let ExprKind::String(s) = p.ast[*value].kind else {
        panic!()
    };
    assert_eq!(p.atoms.to_string_lossy(s), "a\u{1F600}");
    let src = "a +\n  b";
    let p = ok(src);
    let ExprKind::Binary { right, .. } = first_expr(&p) else {
        panic!()
    };
    let span = p.ast[*right].span;
    assert_eq!(&src[span.start as usize..span.end as usize], "b");
    let lc = crate::LineIndex::new(src).line_col(src, span.start);
    assert_eq!((lc.line, lc.column), (2, 3));
}

#[test]
fn error_positions() {
    let src = "var x = 1;\nvar y = ;";
    let e = parse_script(src).unwrap_err();
    let lc = e.line_col(src);
    assert_eq!((lc.line, lc.column), (2, 9));
}

/// Runs `f` on a thread with a 1 MiB stack (the Windows main-thread size).
fn on_small_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(f)
        .expect("spawn")
        .join()
        .expect("no stack overflow or panic");
}

#[test]
fn deep_nesting_is_an_error_not_a_crash() {
    on_small_stack(|| {
        let n = 100_000;
        let cases = [
            "(".repeat(n),
            "[".repeat(n),
            "{".repeat(n),
            "a=".repeat(n),
            "!".repeat(n),
            "-".repeat(n),
            "new ".repeat(n),
            "a**".repeat(n),
            "`${".repeat(n),
            "x=>".repeat(n),
            "function f(){".repeat(n),
            "if(a)".repeat(n),
            "a?".repeat(n),
            "f(".repeat(n),
            format!("x={}", "{a:".repeat(n)),
            format!("var {}", "[".repeat(n)),
            "class A extends (".repeat(n),
            "async x=>".repeat(n),
            "++".repeat(n),
            "typeof ".repeat(n),
            "x/(".repeat(n),
            format!("/{}/", "(".repeat(n)),
        ];
        for src in &cases {
            let e = parse_script(src).expect_err("deeply nested input must fail");
            assert!(
                e.message.contains("nesting") || e.message.contains("regular expression"),
                "{}: {}",
                &src[..10],
                e.message
            );
        }
    });
}

#[test]
fn moderate_nesting_parses_on_one_mib() {
    on_small_stack(|| {
        let n = 50;
        let cases = [
            format!("{}a{}", "(".repeat(n), ")".repeat(n)),
            format!("{}a{}", "[".repeat(n), "]".repeat(n)),
            format!("{}{}", "{".repeat(n), "}".repeat(n)),
            format!("{}a", "!".repeat(n)),
            format!("x={}0{}", "{a:".repeat(n), "}".repeat(n)),
            format!("{}0{}", "f(".repeat(n), ")".repeat(n)),
            format!("{}{}", "function f(){".repeat(n), "}".repeat(n)),
            format!("{}0", "x=>".repeat(n)),
            format!("{}0{}", "`${".repeat(n), "}`".repeat(n)),
            format!("{}a", "a?b:".repeat(n)),
        ];
        for src in &cases {
            if let Err(e) = parse_script(src) {
                panic!("{}: {}", &src[..12], e.message);
            }
        }
    });
}

#[test]
fn never_panics_on_truncations() {
    let src = r#"
        'use strict';
        class A extends B { #x = 1; static { this.#x; } get y() { return `a${1}b`; } }
        async function* f(a = 1, {b, c: [d]} = {}, ...e) { for await (const x of y) yield* x; }
        label: for (let i = 0; i < 10; i++) { if (i) continue label; else break; }
        const re = /(?<n>a|b)[^\d-z]\k<n>/giu, n = 0x1_0n, s = '\u{1F600}';
        x ??= y?.z?.[0]?.(1) ** 2;
    "#;
    for i in 0..src.len() {
        if src.is_char_boundary(i) {
            let _ = parse_script(&src[..i]);
            let _ = parse_module(&src[..i]);
            let _ = parse_script(&src[i..]);
        }
    }
}

#[test]
fn release_some_frees_the_tree_in_slices() {
    let mut src = String::new();
    for i in 0..200 {
        src.push_str(&format!(
            "function f{i}(a, b) {{ var o = {{x: a, y: [b, 'k{i}']}}; return g(o.x, o.y, `t${{a}}`); }}\n"
        ));
    }
    src.push_str("class C { m() { return [1, 2, 3].map((x) => x * 2); } }\n");
    let mut p = parse_script(&src).expect("parses");
    assert!(p.ast.exprs.len() > 2000 && p.ast.classes.len() == 1);
    let mut slices = 0;
    while !p.release_some(64) {
        slices += 1;
        assert!(slices < 10_000);
    }
    // Several slices, and everything (buffers included) is gone.
    assert!(slices > 40);
    assert_eq!(p.ast.heap_bytes(), 0);
    assert_eq!(p.atoms.heap_bytes(), 0);
    assert!(p.release_some(0) && p.release_some(1));
}
