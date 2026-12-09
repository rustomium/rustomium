//! Members that used to exist but throw `NotSupportedError` (now either
//! implemented or left off the prototypes), the legacy document colour
//! members, `customElementRegistry` and `document.characterSet`.

use oxide_js::Runtime;
use rustomium_dom::{Dom, ParseOptions, parse_document};

fn run(js: &str) -> Vec<String> {
    run_with(
        "<!doctype html><body><div id=a><p id=p></p></div><div id=b></div>",
        None,
        js,
    )
}

fn run_with(html: &str, encoding: Option<&'static str>, js: &str) -> Vec<String> {
    run_at("https://example.test/", html, encoding, js)
}

fn run_at(url: &str, html: &str, encoding: Option<&'static str>, js: &str) -> Vec<String> {
    let mut rt = Runtime::new_bare();
    let mut dom = Dom::new();
    let doc = parse_document(&mut dom, html, ParseOptions::default());
    if let Some(d) = dom.document_data_mut(doc) {
        d.encoding = encoding;
    }
    let env = rustomium_bindings::install(rt.vm_mut(), dom, url);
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

const LOG: &str = "const log = (...a) => console.log(a.join(' '));
const err = (f) => { try { f(); return 'ok'; } catch (e) { return e.name; } };\n";

#[test]
fn unimplemented_operations_are_absent() {
    let out = run(&format!(
        "{LOG}
        log('setHTML' in Element.prototype, 'beforeHTML' in Element.prototype, 'parseHTML' in Document);
        log('start' in HTMLMarqueeElement.prototype, 'oscpu' in navigator);
        // Members defined by the preludes are still there.
        log(typeof HTMLTableElement.prototype.insertRow, typeof HTMLMediaElement.prototype.play,
            typeof HTMLDialogElement.prototype.showModal, typeof window.postMessage, typeof console.log);
        "
    ));
    assert_eq!(
        out,
        [
            "false false false",
            "false false",
            "function function function function function",
        ]
    );
}

#[test]
fn modifier_state_and_legacy_initializers() {
    let out = run(&format!(
        "{LOG}
        const k = new KeyboardEvent('keydown', {{ ctrlKey: true, modifierCapsLock: true }});
        log(k.getModifierState('Control'), k.getModifierState('CapsLock'), k.getModifierState('Shift'),
            k.getModifierState('control'), k.getModifierState('Accel'));
        const m = new MouseEvent('click', {{ shiftKey: true, metaKey: true, modifierAltGraph: true }});
        log(m.getModifierState('Shift'), m.getModifierState('Meta'), m.getModifierState('AltGraph'),
            m.getModifierState('Alt'));
        const w = new WheelEvent('wheel', {{ altKey: true }});
        log(w.getModifierState('Alt'));
        const e = document.createEvent('KeyboardEvent');
        e.initKeyboardEvent('keyup', true, true, window, 'a', 1, false, true, true, false);
        log(e.type, e.bubbles, e.cancelable, e.view === window, e.key, e.location, e.ctrlKey, e.altKey,
            e.shiftKey, e.metaKey, e.getModifierState('Shift'));
        const c = document.createEvent('CompositionEvent');
        c.initCompositionEvent('compositionstart', true, false, window, 'x');
        log(c.type, c.bubbles, c.data);
        const b = document.createEvent('BeforeUnloadEvent');
        log(JSON.stringify(b.returnValue));
        b.returnValue = 'stay';
        log(b.returnValue);
        "
    ));
    assert_eq!(
        out,
        [
            "true true false false false",
            "true true true false",
            "true",
            "keyup true true true a 1 false true true false true",
            "compositionstart true x",
            "\"\"",
            "stay",
        ]
    );
}

#[test]
fn ns_resolver_object_validity_and_parse_html_unsafe() {
    let out = run(&format!(
        "{LOG}
        log(document.createNSResolver(document.body) === document.body);
        const o = document.createElement('object');
        log(o.checkValidity(), o.reportValidity(), o.setCustomValidity('x'), o.willValidate);
        const d = Document.parseHTMLUnsafe('<title>t</title><p>x');
        log(d instanceof Document, d.title, d.body.textContent, d.URL, d.characterSet);
        "
    ));
    assert_eq!(
        out,
        ["true", "true true  false", "true t x about:blank UTF-8",]
    );
}

#[test]
fn move_before() {
    let out = run(&format!(
        "{LOG}
        const a = document.getElementById('a'), b = document.getElementById('b'), p = document.getElementById('p');
        const records = [];
        new MutationObserver((rs) => {{ for (const r of rs) records.push(r.target.id + ':' + r.addedNodes.length + '/' + r.removedNodes.length); }})
            .observe(document.body, {{ childList: true, subtree: true }});
        b.moveBefore(p, null);
        log(p.parentNode === b, a.childNodes.length);
        b.moveBefore(p, p);
        log(p.parentNode === b);
        log(err(() => b.moveBefore(document.createElement('i'), null)));
        log(err(() => b.moveBefore(p, a)));
        log(err(() => b.moveBefore(document.createDocumentFragment(), null)));
        log(err(() => b.moveBefore(b, null)));
        const other = document.implementation.createHTMLDocument('');
        log(err(() => other.body.moveBefore(p, null)));
        log(typeof document.moveBefore, typeof DocumentFragment.prototype.moveBefore);
        queueMicrotask(() => log(records.join(' ')));
        "
    ));
    assert_eq!(
        out,
        [
            "true 0",
            "true",
            "HierarchyRequestError",
            "NotFoundError",
            "HierarchyRequestError",
            "HierarchyRequestError",
            "HierarchyRequestError",
            "function function",
            "a:0/1 b:1/0 b:0/1 b:1/0",
        ]
    );
}

#[test]
fn protocol_handlers_validate_their_arguments() {
    let out = run(&format!(
        "{LOG}
        log(navigator.registerProtocolHandler('mailto', 'https://example.test/?to=%s'));
        log(navigator.registerProtocolHandler('web+Burger', 'https://example.test/order?b=%s'));
        log(err(() => navigator.registerProtocolHandler('http', 'https://example.test/?%s')));
        log(err(() => navigator.registerProtocolHandler('web+', 'https://example.test/?%s')));
        log(err(() => navigator.registerProtocolHandler('mailto', 'https://example.test/')));
        log(err(() => navigator.registerProtocolHandler('mailto', 'https://other.test/?%s')));
        log(err(() => navigator.unregisterProtocolHandler('mailto', 'https://example.test/?to=%s')));
        log(err(() => navigator.registerProtocolHandler('mailto')));
        "
    ));
    assert_eq!(
        out,
        [
            "",
            "",
            "SecurityError",
            "SecurityError",
            "SyntaxError",
            "SecurityError",
            "ok",
            "TypeError",
        ]
    );
}

#[test]
fn protocol_handlers_need_a_secure_context() {
    let out = run_at(
        "http://example.test/",
        "",
        None,
        "console.log('registerProtocolHandler' in navigator, 'unregisterProtocolHandler' in navigator)",
    );
    assert_eq!(out, ["false false"]);
}

#[test]
fn legacy_document_colours() {
    let out = run(&format!(
        "{LOG}
        document.body.setAttribute('text', 'red');
        log(document.fgColor, JSON.stringify(document.bgColor));
        document.bgColor = 'blue';
        document.linkColor = '#00f';
        document.vlinkColor = 'purple';
        document.alinkColor = null;
        const body = document.body;
        log(body.getAttribute('bgcolor'), body.getAttribute('link'), body.vLink, JSON.stringify(body.getAttribute('alink')));
        body.remove();
        document.fgColor = 'green';
        log(JSON.stringify(document.fgColor), body.getAttribute('text'));
        document.documentElement.appendChild(document.createElement('frameset'));
        document.bgColor = 'x';
        log(JSON.stringify(document.bgColor), document.body.hasAttribute('bgcolor'));
        "
    ));
    assert_eq!(
        out,
        [
            "red \"\"",
            "blue #00f purple \"\"",
            "\"\" red",
            "\"\" false",
        ]
    );
}

#[test]
fn custom_element_registry_is_the_window_registry() {
    let out = run(&format!(
        "{LOG}
        log(document.customElementRegistry === customElements, document.body.customElementRegistry === customElements);
        const d = new DOMParser().parseFromString('<p>', 'text/html');
        log(String(d.customElementRegistry), String(d.body.customElementRegistry));
        "
    ));
    assert_eq!(out, ["true true", "null null"]);
}

#[test]
fn character_set_is_the_document_encoding() {
    let js = format!(
        "{LOG}
        log(document.characterSet, document.charset, document.inputEncoding, document.cloneNode().characterSet);
        log(new DOMParser().parseFromString('', 'text/html').characterSet,
            document.implementation.createHTMLDocument('').characterSet);
        "
    );
    let out = run_with("<!doctype html>", Some("Shift_JIS"), &js);
    assert_eq!(
        out,
        ["Shift_JIS Shift_JIS Shift_JIS Shift_JIS", "UTF-8 UTF-8"]
    );
    let out = run_with("<!doctype html>", None, &js);
    assert_eq!(out, ["UTF-8 UTF-8 UTF-8 UTF-8", "UTF-8 UTF-8"]);
}
