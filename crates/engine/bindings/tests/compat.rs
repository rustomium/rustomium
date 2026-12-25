//! The web-compatibility layer (`compat.js`, `dom/svg.rs`): small Web APIs
//! real sites depend on during start-up.

use oxide_js::Runtime;
use rustomium_dom::{Dom, ParseOptions, parse_document};

fn run(js: &str) -> Vec<String> {
    run_at("https://example.test/", js)
}

fn run_at(url: &str, js: &str) -> Vec<String> {
    let mut rt = Runtime::new_bare();
    let mut dom = Dom::new();
    let doc = parse_document(
        &mut dom,
        "<!doctype html><body><svg id=s><g id=g><circle id=c r=4 /></g></svg><style id=st>p { color: red }</style>",
        ParseOptions::default(),
    );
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

const LOG: &str = "const log = (...a) => console.log(a.join(' '));\n";

#[test]
fn legacy_factories_and_aliases() {
    let out = run(&format!(
        "{LOG}
        const i = new Image(3, 4);
        log(i instanceof HTMLImageElement, i.localName, i.width, i.height, Image.prototype === HTMLImageElement.prototype);
        log(i.complete, i.naturalWidth, typeof i.decode);
        const a = new Audio('x.mp3');
        log(a instanceof HTMLAudioElement, a.getAttribute('src'));
        log(document instanceof HTMLDocument, typeof HTMLDocument);
        try {{ Image(); }} catch (e) {{ log(e instanceof TypeError); }}
        "
    ));
    assert_eq!(
        out,
        [
            "true img 3 4 true",
            "true 0 function",
            "true x.mp3",
            "true function",
            "true",
        ]
    );
}

#[test]
fn svg_path_geometry() {
    let out = run(&format!(
        "{LOG}
        const el = (n, a) => {{ const e = document.createElementNS('http://www.w3.org/2000/svg', n); for (const k in a) e.setAttribute(k, a[k]); return e; }};
        const at = (e, d) => {{ const p = e.getPointAtLength(d); return p.x.toFixed(1) + ',' + p.y.toFixed(1); }};
        const path = el('path', {{ d: 'M10 10H50V40' }});
        log(path.getTotalLength(), at(path, -5), at(path, 50), at(path, 1000));
        const rect = el('rect', {{ x: 50, y: 50, width: 200, height: 100, pathLength: 6 }});
        log(rect.getTotalLength(), at(rect, 210), rect.pathLength.baseVal);
        log(Math.round(el('circle', {{ r: 10 }}).getTotalLength()), el('line', {{ x2: 3, y2: 4 }}).getTotalLength());
        log(el('polygon', {{ points: '0,0 10,0 10,10 0,10' }}).getTotalLength());
        // A number may not end in a point: the path stops there.
        log(el('path', {{ d: 'M0 0L10 0L20. 0' }}).getTotalLength());
        try {{ el('path', {{}}).getPointAtLength(0); }} catch (e) {{ log(e.name); }}
        "
    ));
    assert_eq!(
        out,
        [
            "70 10.0,10.0 50.0,20.0 50.0,40.0",
            "600 250.0,60.0 6",
            "63 5",
            "40",
            "10",
            "InvalidStateError",
        ]
    );
}

#[test]
fn svg_interfaces() {
    let out = run(&format!(
        "{LOG}
        const s = document.getElementById('s'), g = document.getElementById('g'), c = document.getElementById('c');
        log(s instanceof SVGSVGElement, s instanceof SVGGraphicsElement, s instanceof SVGElement, s instanceof Element);
        log(g instanceof SVGGElement, c instanceof SVGCircleElement, c instanceof SVGGeometryElement, s instanceof HTMLElement);
        log(c.ownerSVGElement === s, String(s.ownerSVGElement), String(Object.prototype.toString.call(c)));
        c.dataset.fooBar = 'x';
        log(c.getAttribute('data-foo-bar'), c.dataset.fooBar, 'fooBar' in c.dataset, c.tabIndex);
        const n = document.createElementNS('http://www.w3.org/2000/svg', 'path');
        log(n instanceof SVGPathElement, typeof n.getTotalLength, typeof s.createSVGPoint);
        try {{ new SVGElement(); }} catch (e) {{ log(e instanceof TypeError); }}
        "
    ));
    assert_eq!(
        out,
        [
            "true true true true",
            "true true true false",
            "true null [object SVGCircleElement]",
            "x x true -1",
            "true function function",
            "true",
        ]
    );
}

#[test]
fn navigator_and_performance() {
    let out = run(&format!(
        "{LOG}
        log(navigator.maxTouchPoints, navigator.webdriver, 'oscpu' in navigator, navigator.pdfViewerEnabled);
        log(/rustOmium\\/.* Chrome\\/\\d+/.test(navigator.userAgent), navigator.appVersion === navigator.userAgent.slice(8));
        log(typeof navigator.sendBeacon, navigator.sendBeacon('/b', 'x'));
        log(typeof performance.timing.navigationStart, performance.timing.navigationStart >= 0, performance.navigation.type);
        const nav = performance.getEntriesByType('navigation');
        log(nav.length, nav[0].entryType, nav[0] instanceof PerformanceEntry);
        const m = performance.mark('a');
        log(m.entryType, m.name, performance.getEntriesByName('a').length);
        const me = performance.measure('m', 'navigationStart', 'a');
        log(me.entryType, me.duration >= 0);
        performance.clearMarks(); log(performance.getEntriesByType('mark').length);
        navigator.permissions.query({{ name: 'notifications' }}).then((p) => log('perm', p.state));
        "
    ));
    assert_eq!(
        out,
        [
            "0 false false true",
            "true true",
            "function true",
            "number true 0",
            "1 navigation true",
            "mark a 1",
            "measure true",
            "0",
            // No embedder: every permission is denied.
            "perm denied",
        ]
    );
}

#[test]
fn blobs_messages_and_geometry() {
    let out = run(&format!(
        "{LOG}
        const b = new Blob(['ab', new Uint8Array([99])], {{ type: 'Text/Plain' }});
        log(b.size, b.type, b.slice(1).size, b instanceof Blob);
        b.text().then((t) => log('text', t));
        const f = new File(['x'], 'f.txt');
        log(f.name, f instanceof Blob, URL.createObjectURL(b));
        const ch = new MessageChannel();
        log(typeof ch.port1.postMessage, typeof BroadcastChannel);
        const mtx = new DOMMatrix('translate(10px, 5px) scale(2)');
        log(mtx.a, mtx.d, mtx.e, mtx.f, mtx.inverse().e);
        const p = new DOMPoint(1, 1).matrixTransform(mtx);
        log(p.x, p.y);
        log(typeof PointerEvent, new PointerEvent('pointerdown', {{ pointerType: 'mouse' }}).pointerType, typeof TouchEvent);
        log(typeof AnimationEvent, typeof visualViewport.width, document.body.checkVisibility());
        "
    ));
    assert_eq!(
        out,
        [
            "3 text/plain 2 true",
            "f.txt true data:text/plain;base64,YWJj",
            "function function",
            "2 2 10 5 -5",
            "12 7",
            "function mouse function",
            "function number true",
            "text abc",
        ]
    );
}

#[test]
fn web_animations_finish_and_fill() {
    let out = run(&format!(
        "{LOG}
        const el = document.createElement('div');
        document.body.appendChild(el);
        el.style.opacity = '0';
        const a = el.animate([{{ opacity: 0 }}, {{ opacity: 1 }}], {{ duration: 10, fill: 'forwards' }});
        log(a instanceof Animation, a.playState, el.getAnimations().length);
        a.finish();
        // The fill runs on the engine's timeline: the inline style is untouched.
        log(a.playState, el.style.opacity, el.getAnimations().length);
        a.finished.then(() => log('finished'));
        const b = el.animate({{ transform: ['none', 'translateX(5px)'] }}, 5);
        b.cancel();
        log(b.playState, el.style.transform === '');
        b.finished.catch(() => log('never: replaced promise'));
        "
    ));
    assert_eq!(
        out,
        ["true running 1", "finished 0 1", "idle true", "finished",]
    );
}

#[test]
fn cssom_element_sheets() {
    let out = run(&format!(
        "{LOG}
        const st = document.getElementById('st');
        const sheet = st.sheet;
        log(sheet instanceof CSSStyleSheet, sheet === st.sheet, sheet.ownerNode === st, sheet.cssRules.length);
        log(sheet.cssRules[0] instanceof CSSStyleRule, sheet.cssRules[0].selectorText);
        sheet.insertRule('@media (min-width: 1px) {{ p {{ color: blue }} }}', 1);
        log(sheet.cssRules.length, sheet.cssRules[1].type, sheet.cssRules[1].cssRules.length);
        sheet.deleteRule(0);
        log(sheet.cssRules.length, document.styleSheets.length, document.styleSheets[0] === sheet);
        try {{ sheet.insertRule('a {{}} b {{}}'); }} catch (e) {{ log(e.name); }}
        st.textContent = 'a {{}} b {{}}';
        log(sheet.cssRules.length);
        log(String(document.createElement('style').sheet));
        "
    ));
    assert_eq!(
        out,
        [
            "true true true 1",
            "true p",
            "2 4 1",
            "1 1 true",
            "SyntaxError",
            "2",
            "null",
        ]
    );
}

#[test]
fn cssom_rule_style_drops_invalid_declarations() {
    let out = run(&format!(
        "{LOG}
        const st = document.getElementById('st');
        st.textContent = 'p {{ block-size: 1; page-orientation: upright; color: red; & .x {{ color: blue }} margin-top: 2px }}';
        const r = st.sheet.cssRules[0];
        log(r.style.cssText, r.style.length);
        r.style = 'inline-size: 1; width: 3px';
        log(r.style.cssText);
        "
    ));
    assert_eq!(out, ["color: red; margin-top: 2px; 2", "width: 3px;"]);
}

#[test]
fn cssom_page_rules() {
    let out = run(&format!(
        "{LOG}
        const st = document.getElementById('st');
        st.textContent = '@page :visited {{ color: red }} @page A,b:LEFT {{ margin-top: 5cm; size: landscape jis-b4; page-orientation: inherit; @top-center {{ color: blue }} @herring {{}} }} @page {{ size: portrait a4 }} @page x {{ size: 10cm letter }}';
        const rules = st.sheet.cssRules;
        log(rules.length, rules[0].type, rules[0].selectorText);
        log(rules[0].style.cssText, rules[0].style.length, rules[0].style.getPropertyValue('size'));
        log(rules[0].cssRules.length, rules[0].cssRules[0].type, rules[0].cssRules[0].name, rules[0].cssRules[0].style.cssText);
        log(JSON.stringify(rules[1].selectorText), rules[1].style.cssText, JSON.stringify(rules[2].style.cssText));
        rules[0].style.setProperty('page-orientation', 'ROTATE-LEFT');
        rules[0].insertRule('@bottom-left {{}}', 1);
        try {{ rules[0].insertRule('p {{}}'); }} catch (e) {{ log(e.name); }}
        log(rules[0].cssText);
        rules[0].selectorText = '1';
        log(rules[0].selectorText);
        "
    ));
    assert_eq!(
        out,
        [
            "3 6 A, b:left",
            "margin-top: 5cm; size: jis-b4 landscape; 2 jis-b4 landscape",
            "1 9 top-center color: blue;",
            "\"\" size: a4; \"\"",
            "SyntaxError",
            "@page A, b:left { margin-top: 5cm; size: jis-b4 landscape; page-orientation: rotate-left; @top-center { color: blue; } @bottom-left { } }",
            "A, b:left",
        ]
    );
}

#[test]
fn reflected_members() {
    let out = run(&format!(
        "{LOG}
        const d = document.createElement('div');
        d.dir = 'RTL'; log(d.dir, d.getAttribute('dir'));
        d.setAttribute('dir', 'bogus'); log(JSON.stringify(d.dir));
        d.nonce = 'abc'; log(d.nonce);
        const s = document.createElement('script');
        s.async = true; log(s.hasAttribute('async'), s.async, HTMLScriptElement.supports('module'), HTMLScriptElement.supports('x'));
        const c = document.createElement('canvas'); log(c.width, c.height);
        "
    ));
    assert_eq!(
        out,
        ["rtl RTL", "\"\"", "abc", "true true true false", "300 150"]
    );
}

#[test]
fn interfaces_defined_in_javascript_have_enumerable_members() {
    // WebIDL attributes and operations are enumerable: gigya.js copies a
    // MessageEvent with for-in and reads `data` from the copy.
    let out = run(&format!(
        "{LOG}
        const e = new MessageEvent('message', {{ data: 'x', origin: 'https://a.test' }});
        const copy = {{}};
        for (const k in e) copy[k] = e[k];
        log(copy.data, copy.origin, 'type' in copy, Object.keys(copy).includes('constructor'));
        const d = Object.getOwnPropertyDescriptor(MessageEvent.prototype, 'data');
        log(d.enumerable, d.configurable, typeof d.get);
        log(Object.getOwnPropertyDescriptor(MessageEvent.prototype, 'constructor').enumerable);
        log(Object.getOwnPropertyDescriptor(URLSearchParams.prototype, 'append').enumerable,
            Object.getOwnPropertyDescriptor(Headers.prototype, 'get').enumerable,
            Object.getOwnPropertyDescriptor(DOMRectReadOnly.prototype, 'width').enumerable);
        "
    ));
    assert_eq!(
        out,
        [
            "x https://a.test true false",
            "true true function",
            "false",
            "true true true",
        ]
    );
}

/// `stack` behaves as in Chrome: an own accessor of errors and of
/// exceptions the platform throws that keeps any value assigned (Kasada's
/// bot protection assigns objects), none on `Error.prototype` or on a
/// constructed `DOMException`.
#[test]
fn error_stack_accepts_any_value() {
    let out = run(&format!(
        "{LOG}
        const e = new Error('m');
        const o = {{ k: 1 }};
        e.stack = o;
        log(e.stack === o, 'stack' in Error.prototype, typeof Object.getOwnPropertyDescriptor(e, 'stack').get);
        let x;
        try {{ document.querySelector('##'); }} catch (err) {{ x = err; }}
        const d = Object.getOwnPropertyDescriptor(x, 'stack');
        log(x.name, x.stack.split('\\n')[0].startsWith('SyntaxError: '), d.get === Object.getOwnPropertyDescriptor(e, 'stack').get);
        x.stack = 5;
        log(x.stack, String(new DOMException('a', 'AbortError').stack));
        const c = {{}};
        Error.captureStackTrace(c);
        c.stack = [1, 2];
        log(Array.isArray(c.stack), c.stack.length);
        "
    ));
    assert_eq!(
        out,
        [
            "true false function",
            "SyntaxError true true",
            "5 undefined",
            "true 2",
        ]
    );
}

/// Platform functions written in JavaScript read as built-ins, as in
/// Chrome, and the navigator and screen members bot-protection scripts
/// probe answer as Chrome's do.
#[test]
fn platform_functions_read_as_native_code() {
    let out = run(&format!(
        "{LOG}
        const ts = (f) => Function.prototype.toString.call(f);
        log(ts(navigator.permissions.query), /native code/.test(ts(Object.getOwnPropertyDescriptor(Navigator.prototype, 'storage').get)));
        log(ts(Permissions), /native code/.test(ts(document.createElement('canvas').getContext)));
        log(ts(function mine() {{ return 1; }}));
        log(navigator.hardwareConcurrency >= 1, Number.isInteger(innerHeight), Number.isInteger(outerWidth), screen.isExtended);
        new FontFace('NoSuchFamily', 'local(\"No Such Font 123\")').load().then(null, (e) => log('font', e.name));
        "
    ));
    assert_eq!(
        out,
        [
            "function query() { [native code] } true",
            "function Permissions() { [native code] } true",
            "function mine() { return 1; }",
            "true true true false",
            "font NetworkError",
        ]
    );
}

/// `navigator.userAgentData` (User-Agent Client Hints) follows the
/// user-agent string with Chrome's GREASE brand list, and
/// `navigator.connection` answers as Chrome's on a desktop.
#[test]
fn client_hints_and_network_information() {
    let out = run(&format!(
        "{LOG}
        const u = navigator.userAgentData;
        log(Object.prototype.toString.call(u), u.mobile, u.platform, Object.isFrozen(u.brands), u.brands === u.brands);
        log(u.brands.map((b) => b.brand + '/' + b.version).join(','));
        log(JSON.stringify(u) === JSON.stringify({{ brands: u.brands, mobile: false, platform: u.platform }}));
        u.getHighEntropyValues(['platformVersion', 'fullVersionList', 'architecture', 'nonsense']).then((v) =>
          log(Object.keys(v).join(','), v.architecture, v.fullVersionList.map((b) => b.version).join(',')));
        u.getHighEntropyValues().then(null, (e) => log('rejected', e.name));
        const c = navigator.connection;
        log(Object.prototype.toString.call(c), c.effectiveType, c.rtt, c.downlink, c.saveData, c instanceof EventTarget, c.type, c.onchange);
        "
    ));
    let platform = rustomium_base::client_hints::platform();
    let v = rustomium_base::COMPAT_CHROME_VERSION;
    let ours = rustomium_base::VERSION.split('-').next().unwrap();
    let major = ours.split('.').next().unwrap();
    assert_eq!(
        out,
        [
            format!("[object NavigatorUAData] false {platform} true true"),
            format!("Chromium/{v},rustOmium/{major},Not_A Brand/99"),
            "true".into(),
            // (`type` is undefined on desktops, `onchange` null.)
            "[object NetworkInformation] 4g 50 10 false true  ".into(),
            format!(
                "architecture,brands,fullVersionList,mobile,platform,platformVersion {} {v}.0.0.0,{ours},99.0.0.0",
                rustomium_base::client_hints::architecture()
            ),
            "rejected TypeError".into(),
        ]
    );
}

/// The Keyboard API and the Battery Status API without an embedder: no
/// layout map (it comes from the browser), the battery of a desktop, and
/// Chrome's argument checks of `lock()`.
#[test]
fn keyboard_and_battery_without_an_embedder() {
    let out = run(&format!(
        "{LOG}
        const k = navigator.keyboard;
        log(Object.prototype.toString.call(k), k === navigator.keyboard, Object.getPrototypeOf(Keyboard.prototype) === Object.prototype);
        log(Object.getOwnPropertyNames(KeyboardLayoutMap.prototype).sort().join(','));
        log(Object.getOwnPropertyDescriptor(Navigator.prototype, 'keyboard').get.name);
        try {{ new Keyboard(); }} catch (e) {{ log('ctor', e.name); }}
        k.getLayoutMap().then(null, (e) => log('map', e.name));
        k.lock().then((v) => log('lock', String(v)));
        k.lock(['KeyW', 'Bogus']).then((v) => log('lock2', String(v)));
        k.lock(['Bogus']).then(null, (e) => log('lock3', e.name, e.message));
        k.lock('KeyW').then(null, (e) => log('lock4', e.name));
        log('unlock', String(k.unlock()));
        const p = navigator.getBattery();
        log(p === navigator.getBattery());
        p.then((b) => log(Object.prototype.toString.call(b), b instanceof EventTarget, b.charging, b.chargingTime, b.dischargingTime, b.level, String(b.onlevelchange), Object.keys(b).length));
        "
    ));
    assert_eq!(
        out,
        [
            "[object Keyboard] true true",
            "constructor,entries,forEach,get,has,keys,size,values",
            "get keyboard",
            "ctor TypeError",
            "unlock undefined",
            "true",
            "map InvalidStateError",
            "lock undefined",
            "lock2 undefined",
            "lock3 InvalidAccessError No valid key codes passed into lock().",
            "lock4 TypeError",
            "[object BatteryManager] true true 0 Infinity 1 null 0",
        ]
    );
}

/// `[SecureContext]`: insecure documents have neither API.
#[test]
fn keyboard_and_battery_need_a_secure_context() {
    let out = run_at(
        "http://example.test/",
        &format!(
            "{LOG}
            log(isSecureContext, 'keyboard' in navigator, 'getBattery' in navigator, typeof Keyboard, typeof KeyboardLayoutMap, typeof BatteryManager);
            "
        ),
    );
    assert_eq!(out, ["false false false undefined undefined undefined"]);
}

/// `PermissionStatus` keeps its state in internal slots, not in own
/// properties scripts can enumerate (Chrome's has none).
#[test]
fn permission_status_has_no_own_properties() {
    let out = run(&format!(
        "{LOG}
        navigator.permissions.query({{ name: 'notifications' }}).then((p) =>
          log(Object.getOwnPropertyNames(p).length, p.name, p.state));
        "
    ));
    assert_eq!(out, ["0 notifications denied"]);
}

/// A view host that grants camera and microphone (like the WPT host).
#[derive(Debug)]
struct CaptureGrantedHost;

impl rustomium_bindings::ViewHost for CaptureGrantedHost {
    fn permission_state(
        &self,
        _origin: &str,
        name: &str,
    ) -> rustomium_bindings::browser::PermissionState {
        if name == "camera" || name == "microphone" {
            rustomium_bindings::browser::PermissionState::Granted
        } else {
            rustomium_bindings::browser::PermissionState::Denied
        }
    }
}

/// `permissions.query()` reports "denied" for a feature the document's
/// permissions policy disables, whatever the permission store says.
#[test]
fn permission_query_follows_the_permissions_policy() {
    let mut rt = Runtime::new_bare();
    let mut dom = Dom::new();
    let doc = parse_document(&mut dom, "<!doctype html><body>", ParseOptions::default());
    let env = rustomium_bindings::install(rt.vm_mut(), dom, "https://example.test/");
    rustomium_bindings::set_document(rt.vm_mut(), &env, doc);
    rustomium_bindings::view::set_view_host(&env, Some(std::rc::Rc::new(CaptureGrantedHost)));
    let js = r#"
        const frame = (allow) => {
          const f = document.createElement('iframe');
          if (allow !== undefined) f.allow = allow;
          f.srcdoc = 'x';
          document.body.appendChild(f);
          const p = f.contentWindow.navigator.permissions;
          Promise.all([p.query({ name: 'camera' }), p.query({ name: 'microphone' })])
            .then(([c, m]) => console.log(String(allow), c.state, m.state));
        };
        navigator.permissions.query({ name: 'camera' }).then((c) => console.log('top', c.state));
        frame(undefined);
        frame("camera 'none'");
        frame("camera 'none'; microphone 'none'");
    "#;
    if let Err(e) = rt.eval_script(js, "test.js") {
        panic!("{e}");
    }
    let _ = rt.run_jobs();
    let mut out: Vec<String> = env
        .state
        .borrow()
        .console
        .iter()
        .map(|m| m.text.clone())
        .collect();
    out.sort();
    assert_eq!(
        out,
        [
            "camera 'none' denied granted",
            "camera 'none'; microphone 'none' denied denied",
            "top granted",
            "undefined granted granted",
        ]
    );
}

/// `structuredClone` carries the `stack` of errors and of thrown
/// `DOMException`s (as an own accessor, like the originals'), also for a
/// `DOMException` of another realm.
#[test]
fn structured_clone_keeps_error_stacks() {
    let out = run(&format!(
        "{LOG}
        const e = new TypeError('bad');
        const ec = structuredClone(e);
        log(typeof e.stack, ec.stack === e.stack, typeof Object.getOwnPropertyDescriptor(ec, 'stack').get);
        let d;
        try {{ document.createElement(''); }} catch (x) {{ d = x; }}
        const dc = structuredClone(d);
        log(typeof d.stack, dc.stack === d.stack, dc.name, dc instanceof DOMException);
        log(structuredClone(new DOMException('m', 'AbortError')).stack);
        const f = document.createElement('iframe');
        f.srcdoc = 'x';
        document.body.appendChild(f);
        let fd;
        try {{ f.contentDocument.createElement(''); }} catch (x) {{ fd = x; }}
        const fc = structuredClone(fd);
        log(fd instanceof DOMException, fc instanceof DOMException, fc.stack === fd.stack);
        "
    ));
    assert_eq!(
        out,
        [
            "string true function",
            "string true InvalidCharacterError true",
            "",
            "false true true",
        ]
    );
}

/// `viewBox` and `preserveAspectRatio` are [SameObject] animated values
/// that reflect their attribute both ways.
#[test]
fn svg_view_box_and_preserve_aspect_ratio_reflect() {
    let out = run(&format!(
        "{LOG}
        const s = document.getElementById('s');
        const vb = s.viewBox;
        log(vb === s.viewBox, vb.baseVal === vb.baseVal, vb.baseVal instanceof SVGRect, vb.baseVal.width);
        s.setAttribute('viewBox', '1 2 3 4');
        log(vb.baseVal.x, vb.baseVal.y, vb.animVal.width, vb.animVal.height);
        vb.baseVal.width = 30;
        log(s.getAttribute('viewBox'), vb.animVal.width);
        try {{ vb.animVal.x = 5; }} catch (e) {{ log(e.name); }}
        const par = s.preserveAspectRatio;
        log(par === s.preserveAspectRatio, par.baseVal.align === SVGPreserveAspectRatio.SVG_PRESERVEASPECTRATIO_XMIDYMID, par.baseVal.meetOrSlice);
        par.baseVal.align = SVGPreserveAspectRatio.SVG_PRESERVEASPECTRATIO_XMAXYMIN;
        par.baseVal.meetOrSlice = SVGPreserveAspectRatio.SVG_MEETORSLICE_SLICE;
        log(s.getAttribute('preserveAspectRatio'), par.animVal.align);
        const r = s.createSVGRect();
        r.x = -1;
        log(r.x, r.width);
        "
    ));
    assert_eq!(
        out,
        [
            "true true true 0",
            "1 2 3 4",
            "1 2 30 4 30",
            "NoModificationAllowedError",
            "true true 1",
            "xMaxYMin slice 4",
            "-1 0",
        ]
    );
}

/// The SVG animated attributes load on first use, defining their
/// properties where the stubs were: the same keys in the same order, and
/// the stubs gone.
#[test]
fn svg_animated_attributes_load_in_place() {
    let out = run(&format!(
        "{LOG}
        const ifaces = Object.getOwnPropertyNames(globalThis).filter((n) => /^SVG.*Element$/.test(n));
        const snap = () => JSON.stringify([Reflect.ownKeys(globalThis).filter((k) => typeof k === 'string'),
          ...ifaces.flatMap((n) => [Reflect.ownKeys(globalThis[n]), Reflect.ownKeys(globalThis[n].prototype)])]);
        // (Enumerating an element, and the SVG interfaces, load these, which
        // define their names anew.)
        void [ScrollTimeline, CSSStyleValue, Observable, DOMPoint];
        const before = snap();
        log('x' in SVGRectElement.prototype, 'SVGLength' in globalThis);
        const keys = [];
        for (const k in SVGFEBlendElement.prototype) if (k === 'mode' || k === 'SVG_FEBLEND_MODE_SCREEN') keys.push(k);
        log(keys.join());
        const r = document.getElementById('c');
        log(r.r.baseVal.value, r.r === r.r, typeof SVGLength, SVGLength.SVG_LENGTHTYPE_PX);
        log(before === snap());
        const d = Object.getOwnPropertyDescriptor(SVGCircleElement.prototype, 'r');
        // (The getter itself, not a stub named `r`.)
        log(typeof d.get, d.enumerable, d.configurable, d.get.name);
        const c = Object.getOwnPropertyDescriptor(SVGFEBlendElement, 'SVG_FEBLEND_MODE_SCREEN');
        log(c.value, c.enumerable, c.writable, c.configurable);
        log(Object.keys(SVGAnimatedLength.prototype).join());
        "
    ));
    assert_eq!(
        out,
        [
            "true true",
            "SVG_FEBLEND_MODE_SCREEN,mode",
            "4 true function 5",
            "true",
            "function true true get r",
            "3 true false false",
            "baseVal,animVal",
        ]
    );
}

#[test]
fn parameters_and_form_data_are_iterated_live() {
    // core-js tests URLSearchParams this way, and replaces URL with its own
    // (which took a third of the script time of www.microsoft.com) if the
    // deleted pair is still visited.
    let out = run(&format!(
        "{LOG}
        const u = new URL('b?a=1&b=2&c=3', 'http://a');
        let seen = '';
        u.searchParams.forEach((v, k) => {{ u.searchParams.delete('b'); seen += k + v; }});
        log(seen, u.href);
        const p = new URLSearchParams('a=1&b=2&c=3');
        seen = '';
        for (const [k, v] of p) {{ if (k === 'a') {{ p.delete('b'); p.append('d', '4'); }} seen += k + v; }}
        log(seen);
        const f = new FormData();
        f.append('a', '1'); f.append('b', '2'); f.append('c', '3');
        seen = '';
        f.forEach((v, k) => {{ f.delete('b'); seen += k + v; }});
        for (const k of f.keys()) {{ if (k === 'a') f.append('d', '4'); seen += k; }}
        log(seen);
        try {{ p.forEach(); }} catch (e) {{ log(e instanceof TypeError); }}
        "
    ));
    assert_eq!(
        out,
        ["a1c3 http://a/b?a=1&c=3", "a1c3d4", "a1c3acd", "true"]
    );
}
