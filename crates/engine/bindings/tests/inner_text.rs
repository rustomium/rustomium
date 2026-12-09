//! `innerText` / `outerText` setters (the rendered text fragment) and the
//! getters' text content fallback when nothing is rendered (no view host).

use oxide_js::Runtime;
use rustomium_dom::{Dom, ParseOptions, parse_document};

fn run(js: &str) -> Vec<String> {
    let mut rt = Runtime::new_bare();
    let mut dom = Dom::new();
    let doc = parse_document(
        &mut dom,
        "<!doctype html><body><div id=a>A <span id=s>B</span> C</div><div id=b></div>",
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

#[test]
fn inner_text_setter_turns_line_breaks_into_br() {
    let out = run("
        const b = document.getElementById('b');
        b.innerText = 'abc\\r\\ndef\\rghi\\n\\njkl\\n';
        console.log(b.innerHTML, b.childNodes.length);
        b.innerText = '';
        console.log(JSON.stringify(b.innerHTML), b.childNodes.length);
        b.innerText = null;
        console.log(JSON.stringify(b.innerHTML));
        const s = document.createElement('script');
        s.innerText = 'x\\ny';
        console.log(s.innerHTML);
        ");
    assert_eq!(
        out,
        [
            "abc<br>def<br>ghi<br><br>jkl<br> 9",
            "\"\" 0",
            "\"\"",
            "x<br>y",
        ]
    );
}

#[test]
fn outer_text_setter_replaces_the_element_and_merges_text() {
    let out = run("
        const a = document.getElementById('a');
        document.getElementById('s').outerText = 'X';
        console.log(a.innerHTML, a.childNodes.length);
        a.textContent = '';
        a.append('1', '2', document.createElement('i'), '3', '4');
        a.childNodes[2].outerText = '';
        console.log(a.childNodes.length, [...a.childNodes].map(n => n.data).join('|'));
        a.textContent = '';
        const e = a.appendChild(document.createElement('i'));
        e.outerText = '\\n\\r\\n\\r';
        console.log(a.innerHTML);
        try { document.createElement('span').outerText = ''; } catch (err) { console.log(err.name); }
        ");
    assert_eq!(
        out,
        [
            "A X C 1",
            "3 1|23|4",
            "<br><br><br>",
            "NoModificationAllowedError",
        ]
    );
}

#[test]
fn getters_fall_back_to_text_content_without_rendering() {
    let out = run("
        const a = document.getElementById('a');
        console.log(JSON.stringify(a.innerText), JSON.stringify(a.outerText));
        ");
    assert_eq!(out, ["\"A B C\" \"A B C\""]);
}
