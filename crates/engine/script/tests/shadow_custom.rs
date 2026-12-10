//! Custom elements, shadow DOM and `Error.stack` through the script runtime.

use rustomium_script::{FetchId, FetchResponse, Host, Page, PageOptions};

#[derive(Debug, Default)]
struct NoHost;

impl Host for NoHost {
    fn fetch(&mut self, _url: &str, _id: FetchId) -> FetchResponse {
        FetchResponse::Failed
    }
}

fn run(html: &str) -> Vec<String> {
    let mut p = Page::new(PageOptions {
        url: "http://test/page.html".into(),
        host: Box::new(NoHost),
        ..PageOptions::default()
    });
    p.set_step_limit(Some(50_000_000));
    p.load(html, 1000.0);
    p.take_console()
        .into_iter()
        .filter(|m| m.level == "log" || m.level == "error")
        .map(|m| m.text)
        .collect()
}

#[test]
fn custom_element_lifecycle() {
    let out = run(r#"<x-a id=early foo=1></x-a><script>
        class XA extends HTMLElement {
          static observedAttributes = ['foo'];
          constructor() { super(); console.log('ctor ' + this.localName); }
          connectedCallback() { console.log('connected ' + this.id); }
          disconnectedCallback() { console.log('disconnected ' + this.id); }
          attributeChangedCallback(n, o, v) { console.log('attr ' + n + ' ' + o + ' ' + v); }
        }
        customElements.define('x-a', XA);
        console.log('early upgraded ' + (document.getElementById('early') instanceof XA));
        const e = document.createElement('x-a');
        e.id = 'made';
        document.body.appendChild(e);
        e.setAttribute('foo', '2');
        e.remove();
        console.log('get ' + (customElements.get('x-a') === XA) + ' ' + customElements.getName(XA));
        console.log(':defined ' + document.querySelectorAll(':defined').length + ' ' + document.querySelectorAll('x-a:not(:defined)').length);
        </script>"#);
    let expect = [
        "ctor x-a",
        "attr foo null 1",
        "connected early",
        "early upgraded true",
        "ctor x-a",
        "connected made",
        "attr foo null 2",
        "disconnected made",
        "get true x-a",
    ];
    for (i, e) in expect.iter().enumerate() {
        assert_eq!(out.get(i).map(String::as_str), Some(*e), "{out:?}");
    }
    assert_eq!(
        out.get(9).map(String::as_str),
        Some(":defined 5 0"),
        "{out:?}"
    );
}

#[test]
fn shadow_root_slots_and_events() {
    let out = run(
        r#"<div id=host><span id=a slot=s>A</span><b id=b>B</b></div><script>
        const host = document.getElementById('host');
        const root = host.attachShadow({mode: 'open'});
        root.innerHTML = '<p><slot name=s></slot></p><slot id=def></slot>';
        console.log(host.shadowRoot === root, root.host === host, root.mode, String(root));
        const s = root.querySelector('slot');
        console.log(s.assignedNodes().map(n => n.id).join(','), root.getElementById('def').assignedElements().map(n => n.id).join(','));
        console.log(document.getElementById('a').assignedSlot === s);
        console.log(s.getRootNode() === root, s.getRootNode({composed: true}) === document);
        const inner = root.querySelector('p');
        let seen = [];
        host.addEventListener('click', e => seen.push('host:' + e.target.id + ':' + e.composedPath().length));
        inner.addEventListener('click', e => seen.push('inner:' + e.target.localName));
        inner.dispatchEvent(new MouseEvent('click', {bubbles: true, composed: true}));
        console.log(seen.join(' '));
        try { host.attachShadow({mode: 'open'}); } catch (e) { console.log(e.name); }
        </script>"#,
    );
    assert_eq!(out[0], "true true open [object ShadowRoot]", "{out:?}");
    assert_eq!(out[1], "a b", "{out:?}");
    assert_eq!(out[2], "true", "{out:?}");
    assert_eq!(out[3], "true true", "{out:?}");
    assert_eq!(out[4], "inner:p host:host:7", "{out:?}");
    assert_eq!(out[5], "NotSupportedError", "{out:?}");
}

#[test]
fn declarative_shadow_dom() {
    let out = run(
        r#"<div id=h><template shadowrootmode=open><i>shadow</i><slot></slot></template>light</div><script>
        const h = document.getElementById('h');
        console.log(h.shadowRoot && h.shadowRoot.innerHTML, h.innerHTML);
        </script>"#,
    );
    assert_eq!(out[0], "<i>shadow</i><slot></slot> light", "{out:?}");
}

#[test]
fn uncaught_errors_have_stacks() {
    let out = run(r#"<script>
        function inner() { null.x; }
        function outer() { inner(); }
        try { outer(); } catch (e) { console.log(e.stack.split('\n').slice(0, 3).join('|')); }
        </script>"#);
    assert_eq!(
        out[0],
        "TypeError: Cannot read properties of null (reading 'x')|    at inner (http://test/page.html:2:28)|    at outer (http://test/page.html:3:28)",
        "{out:?}"
    );
}

#[test]
fn constructable_stylesheets() {
    let out = run(r#"<div id=h></div><script>
        const s = new CSSStyleSheet();
        s.replaceSync('p { color: red } @media print { p { color: blue } }');
        const r = document.getElementById('h').attachShadow({mode: 'open'});
        r.adoptedStyleSheets = [s];
        s.insertRule('b { color: green }', 0);
        console.log(s.cssRules.length, r.adoptedStyleSheets.length, s.cssRules[0].cssText);
        </script>"#);
    assert_eq!(out[0], "3 1 b { color: green; }", "{out:?}");
}

#[test]
fn inserted_rules_are_parsed_on_their_own() {
    // Each insertRule() rule is parsed alone: the end of its text closes
    // what it left open (`(`, `[`, a string, a comment), so the rule stays
    // self-contained when the sheet's rules are joined for the style
    // system (see the renderer's `inserted_rules_stay_separate`).
    let out = run(r#"<style id=s>.base { color: black }</style>
        <script>
        const sheet = document.getElementById('s').sheet;
        const open = ['.x1{width:calc(1px}', '.x2{a:[}', '.x3{content:"a}', '.x4{color:red/*}', '.x5{background:url(a}'];
        open.forEach((r, i) => {
          sheet.insertRule(r, sheet.cssRules.length);
          sheet.insertRule('#t' + (i + 1) + '{color:rgb(0, 128, 0)}', sheet.cssRules.length);
        });
        console.log(sheet.cssRules.length, sheet.cssRules[1].cssText, sheet.cssRules[5].cssText);
        let err = '';
        try { sheet.insertRule('.y{color:red}}'); } catch (e) { err = e.name; }
        try { sheet.insertRule('.y'); } catch (e) { err += ' ' + e.name; }
        console.log(err, sheet.cssRules.length);
        </script>"#);
    assert_eq!(
        out,
        [
            r#"11 .x1 { width: calc(1px}); } .x3 { content: "a}"; }"#,
            "SyntaxError SyntaxError 11",
        ],
        "{out:?}"
    );
}

#[test]
fn srcdoc_iframe_loads() {
    let out = run(r#"<body><script>
        const f = document.createElement('iframe');
        f.srcdoc = '<p id=x>hi</p>';
        f.onload = () => console.log('loaded', f.contentDocument.getElementById('x').textContent,
            typeof f.contentWindow.customElements.define);
        document.body.appendChild(f);
        </script>"#);
    assert_eq!(
        out.first().map(String::as_str),
        Some("loaded hi function"),
        "{out:?}"
    );
}

#[test]
fn related_target_retargeting() {
    let out = run(r#"<script>
        const host = document.createElement("div");
        host.appendChild(document.createElement("p"));
        const shadow = host.attachShadow({ mode: "closed" });
        const r = [];
        for (const target of [new XMLHttpRequest(), self, host]) {
          const event = new FocusEvent("demo", { relatedTarget: shadow });
          target.dispatchEvent(event);
          r.push(String(event.target === target) + ':' + (event.relatedTarget === host));
        }
        console.log(r.join(' '));
        </script>"#);
    assert_eq!(out[0], "true:true true:true false:false", "{out:?}");
}

#[test]
fn set_html_unsafe_and_get_html() {
    let out = run(r#"<div id=w></div><script>
        const w = document.getElementById('w');
        w.setHTMLUnsafe('<div><span>light</span><template shadowrootmode=open shadowrootserializable><slot></slot></template></div>');
        const root = w.firstElementChild.attachShadow({mode: 'open', serializable: true});
        root.appendChild(document.createElement('slot'));
        console.log(w.getHTML({serializableShadowRoots: true}));
        console.log(w.getHTML() === w.innerHTML);
        </script>"#);
    assert_eq!(
        out[0],
        "<div><template shadowrootmode=\"open\" shadowrootserializable=\"\"><slot></slot></template><span>light</span></div>",
        "{out:?}"
    );
    assert_eq!(out[1], "true", "{out:?}");
}
