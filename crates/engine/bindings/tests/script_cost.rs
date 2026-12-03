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

/// What realm setup defines in bulk: the attributes of
/// `CSSStyleDeclaration` (camel-cased, webkit-cased and dashed names, all
/// accessors) and the enumerable members of the interfaces the preludes
/// write as classes (`constructor` stays non-enumerable).
#[test]
fn style_attributes_and_enumerable_prelude_members() {
    let out = run(&format!(
        "{LOG}
        const P = CSSStyleDeclaration.prototype;
        const d = (o, k) => {{
            const x = Object.getOwnPropertyDescriptor(o, k);
            return x ? [typeof x.get, typeof x.set, x.enumerable, x.configurable].join(',') : 'none';
        }};
        log(d(P, 'backgroundColor'), d(P, 'background-color'), d(P, 'color'));
        log(d(P, 'WebkitBoxAlign'), d(P, 'webkitBoxAlign'), d(P, '-webkit-box-align'), d(P, 'cssFloat'));
        const s = document.createElement('div').style;
        s.backgroundColor = 'red';
        log(s['background-color'], s.getPropertyValue('background-color'), s.backgroundColor);
        const e = new MessageEvent('message', {{ data: 1 }});
        const seen = [];
        for (const k in e) if (k === 'data' || k === 'origin' || k === 'constructor') seen.push(k);
        log(seen.sort().join(' '));
        const M = MessageEvent.prototype;
        log(d(M, 'data'), Object.getOwnPropertyDescriptor(M, 'constructor').enumerable);
        "
    ));
    assert_eq!(
        out,
        [
            "function,function,true,true function,function,true,true function,function,true,true",
            "function,function,true,true function,function,true,true function,function,true,true function,function,true,true",
            "red red red",
            "data origin",
            "function,undefined,true,true false",
        ]
    );
}

/// Globals defined on first use (`CSSStyleDeclaration`, the lazily loaded
/// preludes' interfaces) look like the data properties they stand for:
/// their descriptors, `in`, own keys, assignment and redefinition.
#[test]
fn globals_defined_on_first_use_look_like_data_properties() {
    let out = run(&format!(
        "{LOG}
        const d = (o, k) => {{
            const x = Object.getOwnPropertyDescriptor(o, k);
            return x ? ['value' in x, typeof x.value, x.writable, x.enumerable, x.configurable].join(',') : 'none';
        }};
        log('CSS2Properties' in window, Object.getOwnPropertyNames(window).includes('CSSStyleDeclaration'));
        log(d(window, 'CSSStyleDeclaration'), CSSStyleDeclaration === CSS2Properties);
        log(typeof Object.getOwnPropertyDescriptor(CSSStyleDeclaration.prototype, 'backgroundColor').get);
        log(d(window, 'Worker'), d(window, 'MessageChannel'), d(window, 'WebSocket'));
        log(typeof Object.getOwnPropertyDescriptor(Navigator.prototype, 'serviceWorker').get);
        CSS2Properties = 5;
        log(d(window, 'CSS2Properties'), window.CSS2Properties);
        Object.defineProperty(window, 'AudioContext', {{ value: 1, writable: false }});
        log(d(window, 'AudioContext'));
        "
    ));
    assert_eq!(
        out,
        [
            "true true",
            "true,function,true,false,true true",
            "function",
            "true,function,true,false,true true,function,true,false,true true,function,true,false,true",
            "function",
            "true,number,true,false,true 5",
            "true,number,false,false,true",
        ]
    );
}
