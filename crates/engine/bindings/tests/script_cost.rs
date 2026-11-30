//! Behaviour behind the script-cost fixes found profiling long tasks on
//! real sites: `getContext()` failing softly (null for unsupported context
//! types such as WebGL), CSSOM rule lists that are
//! not rebuilt on every access, and style writes that change nothing not
//! mutating the DOM.

use oxide_js::Runtime;
use rustomium_dom::{Dom, ParseOptions, parse_document};

fn run(js: &str) -> Vec<String> {
    let mut rt = Runtime::new_bare();
    let mut dom = Dom::new();
    let doc = parse_document(
        &mut dom,
        "<!doctype html><body><div id=d style='color: red'></div>\
         <style id=st>p { color: red } @media (min-width: 1px) { a { color: blue } b { color: green } }</style>",
        ParseOptions::default(),
    );
    let env = rustomium_bindings::install(rt.vm_mut(), dom, "https://example.test/");
    rustomium_bindings::set_document(rt.vm_mut(), &env, doc);
    rt.set_step_limit(Some(50_000_000));
    if let Err(e) = rt.eval_script(js, "test.js") {
        return vec![format!("ERROR: {e}")];
    }
    let _ = rt.run_jobs();
    env.state
        .borrow()
        .console
        .iter()
        .map(|m| m.text.clone())
        .collect()
}

const LOG: &str = "const log = (...a) => console.log(a.join(' '));\n";

#[test]
fn canvas_get_context_fails_softly_for_unsupported_contexts() {
    let out = run(&format!(
        "{LOG}
        const c = document.createElement('canvas');
        log(typeof c.getContext, String(c.getContext('webgl')), String(c.getContext('2d')));
        try {{ c.getContext(); }} catch (e) {{ log(e instanceof TypeError); }}
        "
    ));
    assert_eq!(
        out,
        ["function null [object CanvasRenderingContext2D]", "true"]
    );
}

/// The list is built once and then kept up to date (it is live, as in
/// CSSOM and browsers): the same object after `insertRule`.
#[test]
fn css_rule_lists_are_stable_and_live() {
    let out = run(&format!(
        "{LOG}
        const s = document.getElementById('st').sheet;
        const a = s.cssRules, b = s.cssRules;
        log(a === b, a.length, a[0].selectorText);
        const m = a[1];
        log(m.cssRules === m.cssRules, m.cssRules.length);
        s.insertRule('i {{ color: red }}', 0);
        log(s.cssRules === a, s.cssRules.length, s.cssRules[0].selectorText);
        s.deleteRule(0);
        log(s.cssRules.length, s.cssRules[0].selectorText);
        document.getElementById('st').textContent = 'q {{ color: red }}';
        log(s.cssRules.length, s.cssRules[0].selectorText);
        "
    ));
    assert_eq!(out, ["true 2 p", "true 2", "true 3 i", "2 p", "1 q",]);
}

#[test]
fn unchanged_style_writes_do_not_mutate() {
    let out = run(&format!(
        "{LOG}
        const d = document.getElementById('d');
        const records = [];
        const mo = new MutationObserver((r) => records.push(...r));
        mo.observe(d, {{ attributes: true }});
        d.style.color = 'red';
        d.style.setProperty('color', 'red');
        d.style.removeProperty('width');
        log(mo.takeRecords().length, d.getAttribute('style'));
        d.style.color = 'blue';
        log(mo.takeRecords().length, d.style.color);
        d.style.removeProperty('color');
        log(mo.takeRecords().length, d.style.color === '');
        "
    ));
    assert_eq!(out, ["0 color: red", "1 blue", "1 true"]);
}
