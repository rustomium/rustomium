//! Interfaces of the geometry, SVG, XPath, ARIA, CSSOM and font loading
//! preludes: behaviour the web platform tests here do not cover.

use oxide_js::Runtime;
use rustomium_dom::{Dom, ParseOptions, parse_document};

/// Runs `js` in a document of `body`; `log(…)` lines and errors come back.
fn run(body: &str, js: &str) -> Vec<String> {
    let mut rt = Runtime::new_bare();
    let mut dom = Dom::new();
    let html = format!("<!doctype html><body>{body}");
    let doc = parse_document(&mut dom, &html, ParseOptions::default());
    let env = rustomium_bindings::install(rt.vm_mut(), dom, "https://example.test/");
    rustomium_bindings::set_document(rt.vm_mut(), &env, doc);
    rt.set_step_limit(Some(50_000_000));
    let js = format!(
        "const log = (...a) => console.log(a.join(' '));
         const thrown = (f) => {{ try {{ f(); return 'nothing'; }} catch (e) {{ return e.name; }} }};
         {js}"
    );
    let failed = rt.eval_script(&js, "test.js").err();
    let _ = rt.run_jobs();
    let mut out: Vec<String> = env
        .state
        .borrow()
        .console
        .iter()
        .map(|m| m.text.clone())
        .collect();
    out.extend(failed.map(|e| format!("ERROR: {e}")));
    out
}

#[test]
fn preludes_run_without_errors() {
    // (Each global loads its prelude.)
    let out = run(
        "<svg id=s></svg>",
        "void DOMMatrix; void SVGLength; void XPathResult; void document.body.ariaLabel; void document.fonts;
         log(typeof fetch, typeof getComputedStyle);",
    );
    assert_eq!(out, ["function function"]);
}

#[test]
fn matrices_points_and_quads_compute() {
    let out = run(
        "",
        "const m = new DOMMatrix('translate(10px, 20px) scale(2)');
         const p = new DOMPoint(3, 4).matrixTransform(m);
         log(m.a, m.e, m.f, m.is2D, p.x, p.y);
         const i = m.inverse().transformPoint(p);
         log(i.x, i.y, String(DOMMatrix.fromMatrix({ a: 2 })));
         log(new DOMMatrix([1, 0, 0, 1, 5, 6]).multiply(new DOMMatrix().rotate(90)).transformPoint({ x: 1 }).y.toFixed(3));
         const q = DOMQuad.fromRect({ x: 1, y: 2, width: 3, height: 4 });
         q.p1.x = -5;
         const b = q.getBounds();
         log(b.x, b.y, b.width, b.height, q.p3.x);
         log(thrown(() => new DOMMatrix('rotate(1em)')), thrown(() => new DOMMatrix([1, 2])), new DOMMatrix([0, 0, 0, 0, 0, 0]).inverse().a);
         const c = structuredClone({ m, q: new DOMPointReadOnly(1, 2, 3, 4) });
         log(c.m instanceof DOMMatrix, c.m.e, c.q.w, JSON.stringify(new DOMRect(1, 2, 3, 4)));",
    );
    assert_eq!(
        out,
        [
            "2 10 20 true 16 28",
            "3 4 matrix(2, 0, 0, 1, 0, 0)",
            "7.000",
            "-5 2 9 4 4",
            "SyntaxError TypeError NaN",
            "true 10 4 {\"x\":1,\"y\":2,\"width\":3,\"height\":4,\"top\":2,\"right\":4,\"bottom\":6,\"left\":1}",
        ]
    );
}

#[test]
fn svg_attributes_reflect_as_objects() {
    let out = run(
        "<svg id=s viewBox='0 0 10 20'><rect id=r x=5 width='2in' transform='translate(3 4) rotate(90)'/>\
         <polyline id=p points='1,2 3,4'/><path id=d d='M0 0L3 4'/></svg>",
        "const $ = (i) => document.getElementById(i);
         const r = $('r');
         log(r.x.baseVal.value, r.width.baseVal.unitType === SVGLength.SVG_LENGTHTYPE_IN, r.width.baseVal.value, r.width.animVal.valueAsString);
         r.x.baseVal.value = 7; r.width.baseVal.convertToSpecifiedUnits(SVGLength.SVG_LENGTHTYPE_PX);
         log(r.getAttribute('x'), r.getAttribute('width'), r.x === r.x);
         const t = r.transform.baseVal;
         log(t.numberOfItems, t[1].type === SVGTransform.SVG_TRANSFORM_ROTATE, t[1].angle);
         t.getItem(0).setTranslate(8, 9);
         log(r.getAttribute('transform'), t.consolidate().matrix.e, t.length);
         const s = $('s');
         log(s.viewBox.baseVal.height); s.viewBox.baseVal.width = 50; log(s.getAttribute('viewBox'));
         const pts = $('p').points;
         const q = s.createSVGPoint(); q.x = 5; q.y = 6;
         pts.appendItem(q); pts[0].x = 9;
         log($('p').getAttribute('points'), pts.length, [...pts].length);
         q.x = 1; log(pts[2].x, thrown(() => pts.getItem(3)), thrown(() => { r.x.animVal.value = 1; }));
         $('p').setAttribute('points', ''); log(pts.length);
         log($('d').getTotalLength(), $('d').getPointAtLength(2.5).x, $('d').isPointInFill !== undefined);
         log(Object.prototype.toString.call(r.transform), r.ownerSVGElement === s, s.ownerSVGElement);",
    );
    assert_eq!(
        out,
        [
            "5 true 192 2in",
            "7 192px true",
            "2 true 90",
            "translate(8 9) rotate(90) 8 1",
            "20",
            "0 0 50 20",
            "9 2 3 4 5 6 3 3",
            "1 IndexSizeError NoModificationAllowedError",
            "0",
            "5 1.5 true",
            "[object SVGAnimatedTransformList] true ",
        ]
    );
}

/// Every member the SVG prelude is loaded for exists once it is loaded (a
/// stub that stays would call itself), and none of its globals is missing.
#[test]
fn the_svg_prelude_replaces_its_stubs() {
    let out = run(
        "",
        "const names = Object.getOwnPropertyNames(window).filter((n) => /^SVG/.test(n));
         void SVGLength.prototype;
         // (Event handler attributes and `nonce` are natives of another kind.)
         const native = /^on|^nonce$|^sheet$/;
         let members = 0;
         for (const n of names) {
           const P = window[n].prototype;
           if (typeof window[n] !== 'function') { log(n); continue; }
           for (const [k, d] of Object.entries(Object.getOwnPropertyDescriptors(P))) {
             members++;
             if (d.get && !native.test(k) && d.get.name !== `get ${k}`) log(n, k, d.get.name);
           }
         }
         log(names.length > 80, members > 300);",
    );
    assert_eq!(out, ["true true"]);
}

#[test]
fn xpath_expressions_are_evaluated() {
    let out = run(
        "<ul id=u class='a b'><li>one</li><li class=x>two</li><li>3</li></ul><p>text <b>bold</b></p>",
        "const all = (e, t = 7, c = document) => document.evaluate(e, c, null, t, null);
         const s = all('//li');
         log(s.snapshotLength, s.snapshotItem(1).textContent, s.snapshotItem(9));
         log(all('//li[contains(concat(\" \", @class, \" \"), \" x \")]', 9).singleNodeValue.textContent);
         log(all('count(//li)', 1).numberValue, all('string(//b)', 2).stringValue, all('//li = \"two\"', 3).booleanValue);
         log(all('sum(//li[3]) * 2 - 1', 0).numberValue, all('//li[last()]/preceding-sibling::li[1]', 9).singleNodeValue.className);
         const i = all('.//li', 4, document.getElementById('u'));
         log(i.iterateNext().textContent, i.invalidIteratorState);
         document.getElementById('u').append('x');
         log(i.invalidIteratorState, thrown(() => i.iterateNext()), thrown(() => i.snapshotLength));
         log(thrown(() => all('//li[')), thrown(() => all('//x:li')), thrown(() => all('1', 8)));
         const e = new XPathEvaluator().createExpression('../@id');
         log(e.evaluate(document.querySelector('li'), 2).stringValue, all('id(\"u\")/@class', 2).stringValue);
         log(all('//text()[normalize-space()=\"text\"]/..', 9).singleNodeValue.localName);",
    );
    assert_eq!(
        out,
        [
            "3 two ",
            "two",
            "3 bold true",
            "5 x",
            "one false",
            "true InvalidStateError TypeError",
            "SyntaxError NamespaceError TypeError",
            "u a b",
            "p",
        ]
    );
}

#[test]
fn aria_attributes_reflect() {
    let out = run(
        "<div id=d aria-label=x></div><span id=l></span>",
        "const d = document.getElementById('d'), l = document.getElementById('l');
         log(d.ariaLabel, d.role, d.ariaChecked);
         d.ariaChecked = 'mixed'; d.role = 'checkbox'; d.ariaLabel = null;
         log(d.getAttribute('aria-checked'), d.getAttribute('role'), d.hasAttribute('aria-label'));
         d.setAttribute('aria-labelledby', 'l nope');
         log(d.ariaLabelledByElements.length, d.ariaLabelledByElements[0] === l);
         d.ariaActiveDescendantElement = l;
         log(d.getAttribute('aria-activedescendant') === '', d.ariaActiveDescendantElement === l);
         d.setAttribute('aria-activedescendant', 'nope');
         log(d.ariaActiveDescendantElement, thrown(() => { d.ariaControlsElements = [1]; }));",
    );
    assert_eq!(
        out,
        [
            "x  ",
            "mixed checkbox false",
            "1 true",
            "true true",
            " TypeError"
        ]
    );
}

#[test]
fn style_rules_of_every_kind_are_objects() {
    let out = run(
        "<style id=st>@keyframes k { from { top: 1px } 50%, to { top: 2px !important; left: 3px } bad { } }
         @font-face { font-family: 'F'; src: url(a.woff2) format(woff2), junk; font-weight: 1 2 3; font-width: condensed }
         @container n (min-width: 1px) { p { color: red } } @layer a.b { p { color: red } }</style>",
        "const [k, f, c, l] = document.getElementById('st').sheet.cssRules;
         log(k.name, k.length, k[1].keyText, k[1].style.left, k[1].style.top === '');
         k.appendRule('75% { top: 9px }'); k.findRule('0%').style.top = '5px'; k.deleteRule('100%, 50%');
         log(k.length, k[2].cssText, k[0].cssText, k[3], k[2].parentRule === k);
         k.name = 'none'; log(k.cssText.split('{')[0]);
         log(thrown(() => { k[0].keyText = '101%'; }));
         log(f.style.fontFamily, f.style.src, f.style.fontWeight === '', f.style.getPropertyValue('font-stretch'), 'unicode-range' in f.style);
         f.style.fontDisplay = 'swap'; f.style.fontDisplay = 'bad'; log(f.cssText);
         log(c.containerName, c.containerQuery, c.conditions.length, c.cssRules[0].style.color);
         log(l.name, l.cssRules.length, l instanceof CSSLayerBlockRule, String(f));
         const s = new CSSStyleSheet(); s.replaceSync('@layer x, y;');
         log(s.cssRules[0].nameList.join('+'));",
    );
    assert_eq!(
        out,
        [
            "k 2 50%, 100% 3px true",
            "3 75% { top: 9px; } 0% { top: 5px; }  true",
            "@keyframes \"none\" ",
            "SyntaxError",
            "F url(\"a.woff2\") format(\"woff2\") true condensed true",
            "@font-face { font-family: F; src: url(\"a.woff2\") format(\"woff2\"); font-stretch: condensed; font-display: swap; }",
            "n (min-width: 1px) 1 red",
            "a.b 1 true [object CSSFontFaceRule]",
            "x+y",
        ]
    );
}

#[test]
fn font_faces_check_their_descriptors() {
    let out = run(
        "",
        "const f = new FontFace('A, B', 'url(a)', { width: 'expanded', stretch: 'condensed', featureSettings: \"'liga'\" });
         log(f.family, f.stretch, f.width, f.featureSettings, f.status);
         f.unicodeRange = 'U+0020-007F, u+4??';
         log(f.unicodeRange, thrown(() => { f.weight = '2000'; }), f.weight);
         const bad = new FontFace('x', 'url(a)', { ascentOverride: '-1%' });
         bad.loaded.catch((e) => log(bad.status, e.name));
         document.fonts.load('inherit').catch((e) => log('load', e.name));
         const heavy = new FontFace('Set', 'url(a)', { weight: '700' }), light = new FontFace('Set', 'url(a)');
         document.fonts.add(heavy).add(light);
         log(document.fonts.size, document.fonts.check('16px Set'), document.fonts.check('16px Nothing'));
         log(new FontFaceSetLoadEvent('loadingdone', { fontfaces: [heavy] }).fontfaces.length, thrown(() => document.fonts.add({})));",
    );
    assert_eq!(
        out,
        [
            "\"A, B\" expanded expanded \"liga\" unloaded",
            "U+20-7F, U+400-4FF SyntaxError normal",
            "2 false true",
            "1 TypeError",
            "error SyntaxError",
            "load SyntaxError",
        ]
    );
}

#[test]
fn form_associated_custom_elements_take_part_in_forms() {
    let out = run(
        "<form id=f><fieldset id=fs><label for=x>l</label><x-field id=x name=a></x-field></fieldset></form><form id=g></form>",
        "const calls = [];
         class XField extends HTMLElement {
           static formAssociated = true;
           constructor() { super(); this.i = this.attachInternals(); }
           connectedCallback() { calls.push('connected'); }
           formAssociatedCallback(f) { calls.push('form ' + (f && f.id)); }
           formDisabledCallback(d) { calls.push('disabled ' + d); }
           formResetCallback() { calls.push('reset'); this.i.setFormValue('0'); }
         }
         customElements.define('x-field', XField);
         const flush = () => log(calls.splice(0).join(', '));
         flush();
         const entries = () => JSON.stringify([...new FormData(f)]);
         log(entries(), f.elements.length, x.i.form === f, x.i.labels.length, fs.elements[0] === x);
         x.i.setFormValue('1'); log(entries());
         const d = new FormData(); d.append('p', 'q'); d.append('r', new File(['abc'], 'n.txt'));
         x.i.setFormValue(d);
         log([...new FormData(f)].map(([k, v]) => k + '=' + (v.name ? v.name + ':' + v.size : v)).join('&'));
         x.i.setFormValue(null); log(entries());
         f.reset(); flush(); log(entries());
         x.i.setValidity({ valueMissing: true }, 'Say something', x);
         log(f.checkValidity(), x.i.validity.valueMissing, x.i.validity.valid, x.i.validationMessage, x.matches(':invalid'));
         log(thrown(() => x.i.setValidity({ badInput: true })), thrown(() => x.i.setValidity({ badInput: true }, 'm', f)));
         fs.disabled = true; flush();
         log(x.i.willValidate, x.matches(':disabled'), f.checkValidity(), entries());
         fs.disabled = false; x.i.setValidity({}); log(f.checkValidity()); calls.length = 0;
         x.setAttribute('form', 'g'); flush();
         x.remove(); flush();
         class XPlain extends HTMLElement { constructor() { super(); this.i = this.attachInternals(); } }
         customElements.define('x-plain', XPlain);
         log(thrown(() => new XPlain().i.setFormValue('')), thrown(() => new XPlain().i.validity));",
    );
    assert_eq!(
        out,
        [
            "connected, form f",
            "[] 2 true 1 true",
            "[[\"a\",\"1\"]]",
            "p=q&r=n.txt:3",
            "[]",
            "reset",
            "[[\"a\",\"0\"]]",
            "false true false Say something true",
            "TypeError NotFoundError",
            "disabled true",
            "false true true []",
            "true",
            "form g",
            "form null",
            "NotSupportedError NotSupportedError",
        ]
    );
}

#[test]
fn form_associated_custom_elements_follow_changes_around_them() {
    let out = run(
        "<form id=f><fieldset id=fs disabled><legend id=l1><x-field id=a></x-field></legend>\
         <p id=p><x-field id=b></x-field></p></fieldset></form><div id=out><x-field id=c form=late></x-field></div>",
        "const calls = [];
         customElements.define('x-field', class extends HTMLElement {
           static formAssociated = true;
           formAssociatedCallback(f) { calls.push(this.id + ' form ' + (f && f.id)); }
           formDisabledCallback(d) { calls.push(this.id + ' disabled ' + d); }
         });
         const flush = (what) => log(what + ': ' + calls.splice(0).sort().join(', '));
         const $ = (i) => document.getElementById(i);
         const [a, b, c, p, l1, fs, f] = ['a', 'b', 'c', 'p', 'l1', 'fs', 'f'].map($);
         flush('defined');
         out.append(p); flush('subtree out');
         fs.append(p); flush('subtree in');
         const l0 = document.createElement('legend'); fs.prepend(l0); flush('legend in');
         l0.remove(); flush('legend out');
         const l2 = document.createElement('legend'); out.append(l2); l2.append(p); flush('other legend');
         fs.disabled = false; flush('enabled');
         const wrap = document.createElement('div'); wrap.innerHTML = '<form id=late></form>';
         out.append(wrap); flush('named form in');
         wrap.remove(); flush('named form out');
         out.append(wrap); wrap.firstChild.id = 'other'; flush('in, id changed');
         wrap.firstChild.id = 'late'; flush('id back');
         c.setAttribute('form', 'other'); flush('names another');
         wrap.firstChild.id = 'other'; flush('its id');
         out.replaceChildren(); flush('all out');
         f.replaceChild(c, fs); c.removeAttribute('form'); flush('replaced');
         c.toggleAttribute('disabled'); flush('itself');
         for (let i = 0; i < 9; i++) document.body.append(document.createElement('legend'), 'x');
         document.body.lastChild.remove(); flush('elsewhere');",
    );
    assert_eq!(
        out,
        [
            "defined: a form f, b disabled true, b form f",
            "subtree out: b disabled false, b form null",
            "subtree in: b disabled true, b form f",
            "legend in: a disabled true",
            "legend out: a disabled false",
            "other legend: b disabled false, b form null",
            "enabled: ",
            "named form in: c form late",
            "named form out: c form null",
            "in, id changed: c form late, c form null",
            "id back: c form late",
            "names another: c form null",
            "its id: c form other",
            "all out: c form null",
            "replaced: a form null, c form f",
            "itself: c disabled true",
            "elsewhere: ",
        ]
    );
}

#[test]
fn window_and_element_views() {
    let out = run(
        "",
        "log(document.createElement('p').currentCSSZoom, thrown(() => moveTo(1)), moveTo(1, 2));
         log(String(screen), String(visualViewport), String(matchMedia('all')), typeof NodeFilter, NodeFilter.SHOW_TEXT);
         const e = new TransitionEvent('t', { propertyName: 'x', elapsedTime: 2 });
         log(e.propertyName, e.elapsedTime, Object.keys(e).join(), thrown(() => TransitionEvent.prototype.propertyName));
         let n = 0; const l = { handleEvent() { n++; } };
         matchMedia('all').addListener(l); log(n);",
    );
    assert_eq!(
        out,
        [
            "1 TypeError ",
            "[object Screen] [object VisualViewport] [object MediaQueryList] function 4",
            "x 2 isTrusted TypeError",
            "0",
        ]
    );
}

#[test]
fn import_rules_keep_the_modifiers_of_their_url() {
    let out = run(
        "",
        r#"const s = document.createElement('style');
        s.textContent = '@import url("a.css" referrer-policy(no-referrer) cross-origin(anonymous)) layer(x) print;';
        document.head.append(s);
        const r = s.sheet.cssRules[0];
        log(r.href, r.layerName, r.media.mediaText);
        log(r.cssText);"#,
    );
    assert_eq!(
        out,
        [
            "a.css x print",
            r#"@import url("a.css" cross-origin(anonymous) referrer-policy(no-referrer)) layer(x) print;"#
        ]
    );
}

#[test]
fn only_an_integer_tabindex_makes_elements_focusable() {
    let out = run(
        "<svg><a id=a tabindex=x></a><text id=b tabindex=' -1x'></text></svg><p id=c tabindex=no></p><p id=d tabindex=0></p>",
        "for (const id of ['a', 'b', 'c', 'd']) {
            const e = document.getElementById(id);
            e.focus();
            log(id, document.activeElement === e);
        }",
    );
    assert_eq!(out, ["a false", "b true", "c false", "d true"]);
}
