//! Code images kept for the next VM (`oxide_js_vm::imagestore`). One test,
//! in a process of its own: the store is the process's.

use std::time::{Duration, Instant};

use oxide_js::Runtime;
use oxide_js::raw::vm::imagestore;

const SCRIPT: &str = r#"
    var log = [];
    function outer(a, b = 2) {
        let n = a;
        class C { #p = n; get p() { return this.#p + b; } static make() { return new C(); } }
        return () => [C.make().p, n++, arguments.length];
    }
    const g = outer(5);
    log.push(g().join(), g().join());
    function where() { try { null.x; } catch (e) { return e.stack; } }
    log.push(where());
    log.push(outer.toString());
    log.push(/a(b)+/gi.exec("xABB")[0], [...function* () { yield* [1, 2]; }()].join());
    log.join("|");
"#;

const MODULE: &str = r#"
    export let n = 1;
    export function up() { return hoisted() + ++n; }
    function hoisted() { return 40; }
    export { n as again };
    export default class { m() { return n; } }
"#;

/// What a new runtime makes of the two sources.
fn run(script: &str, module: &str) -> (String, String) {
    let mut rt = Runtime::new();
    let a = rt.eval_to_string(script, "a.js").unwrap();
    let m = rt.load_module("m.mjs", module).unwrap();
    rt.set_global("m", m).unwrap();
    let b = rt
        .eval_to_string(
            "String([m.up(), m.n, m.again, new m.default().m(), Object.keys(m)])",
            "b.js",
        )
        .unwrap();
    (a, b)
}

#[test]
fn another_runtime_runs_from_images() {
    let pad = " ".repeat(4096);
    let (script, module) = (format!("{SCRIPT}{pad}"), format!("{MODULE}{pad}"));
    // Each evaluation has template objects of its own; each site keeps one.
    let tagged = format!(
        "var all = globalThis.all || []; var tag = (s) => s; function t() {{ return tag`a`; }}
         all.push(t(), t()); all[0] === all[1] && all[0] !== all[2] && all.length;{pad}"
    );
    let templates = || {
        let mut rt = Runtime::new();
        let first = rt.eval_to_string(&tagged, "t.js").unwrap();
        (first, rt.eval_to_string(&tagged, "t.js").unwrap())
    };
    let compiled = run(&script, &module);
    assert_eq!(imagestore::used(), 0, "not asked for");

    imagestore::enable();
    assert_eq!(run(&script, &module), compiled);
    assert_eq!(templates(), ("2".into(), "4".into()));
    // Made in the background, once nothing else is compiled.
    let start = Instant::now();
    while imagestore::used() < 2 {
        assert!(start.elapsed() < Duration::from_secs(60), "no images");
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(run(&script, &module), compiled);
    }
    let before = imagestore::used();
    assert_eq!(run(&script, &module), compiled);
    assert_eq!(imagestore::used(), before + 2);
    assert_eq!(templates(), ("2".into(), "4".into()));
    assert_eq!(imagestore::used(), before + 4);
}
