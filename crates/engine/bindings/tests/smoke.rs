use oxide_js::Runtime;
use rustomium_dom::{Dom, ParseOptions, parse_document};

fn run(html: &str, js: &str) -> Vec<String> {
    let mut rt = Runtime::new_bare();
    let mut dom = Dom::new();
    let doc = parse_document(&mut dom, html, ParseOptions::default());
    let env = rustomium_bindings::install(rt.vm_mut(), dom, "http://example.test/a/b.html?q#h");
    rustomium_bindings::set_document(rt.vm_mut(), &env, doc);
    rt.set_step_limit(Some(10_000_000));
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
fn basics() {
    let out = run(
        "<!doctype html><title>T</title><div id=a class='x y'><p>hi</p></div>",
        r#"
        var d = document.getElementById('a');
        console.log(d.tagName, d.className, d.classList.length, d === document.querySelector('#a'));
        console.log(document.title, document.body.firstChild === d, d.innerHTML);
        d.innerHTML = '<b>x</b>y';
        console.log(d.childNodes.length, d.textContent, d.outerHTML);
        var t = document.createTextNode('z'); d.appendChild(t);
        console.log(d.lastChild === t, t instanceof Text, t instanceof Node, Object.prototype.toString.call(t));
        try { d.appendChild(document); } catch (e) { console.log(e.name, e instanceof DOMException, e.code); }
        var n = 0; d.addEventListener('foo', function(e) { n++; console.log(e.type, e.target === d, this === d); });
        d.dispatchEvent(new Event('foo'));
        console.log(n, location.hostname, typeof window.setTimeout, window === self, globalThis === window);
        var col = document.getElementsByTagName('b'); console.log(col.length, col[0].tagName, col.item(0) === col[0]);
        d.setAttribute('data-foo-bar', '1'); console.log(d.dataset.fooBar, d.getAttributeNode('id').value, d.attributes.length);
        console.log([...d.childNodes].length, Object.keys(col).join());
        "#,
    );
    assert_eq!(
        out,
        [
            "DIV x y 2 true",
            "T true <p>hi</p>",
            "2 xy <div id=\"a\" class=\"x y\"><b>x</b>y</div>",
            "true true true [object Text]",
            "HierarchyRequestError true 3",
            "foo true true",
            "1 example.test function true true",
            "1 B true",
            "1 a 3",
            "3 0",
        ]
    );
}

#[test]
fn html_element_autocorrect_spellcheck_draggable_translate() {
    // HTML §6.8.7 autocorrect, §6.8.6 spellcheck, §6.11.7 draggable,
    // §3.2.6.8 translate (ti.com sets `autocorrect` on its search box).
    let out = run(
        "<!doctype html><div id=d><input id=t><input id=p type=password></div>\
         <form id=f autocorrect=off><textarea id=ta></textarea></form>\
         <p translate=no spellcheck=false><span id=s></span></p><img id=i><a id=a href=x></a>",
        r#"
        const $ = (id) => document.getElementById(id);
        const d = $('d');
        console.log(d.autocorrect, $('t').autocorrect, $('p').autocorrect, $('ta').autocorrect);
        d.autocorrect = false;
        console.log(d.getAttribute('autocorrect'), d.autocorrect);
        $('p').autocorrect = true;
        console.log($('p').getAttribute('autocorrect'), $('p').autocorrect);
        console.log(d.spellcheck, $('s').spellcheck, d.translate, $('s').translate);
        $('s').translate = true; $('s').spellcheck = true;
        console.log($('s').getAttribute('translate'), $('s').translate, $('s').getAttribute('spellcheck'), $('s').spellcheck);
        console.log(d.draggable, $('i').draggable, $('a').draggable);
        d.draggable = true; $('i').draggable = false;
        console.log(d.getAttribute('draggable'), d.draggable, $('i').draggable);
        "#,
    );
    assert_eq!(
        out,
        [
            "true true false false",
            "off false",
            "on false",
            "true false true false",
            "yes true true true",
            "false true true",
            "true true false",
        ]
    );
}

#[test]
fn numeric_reflection_limits() {
    // HTML §2.6.1: unsigned long limited to only positive numbers with
    // fallback (textarea rows/cols, which www.amd.com's chat box sets),
    // long limited to only non-negative numbers (maxLength), clamped
    // ranges (colSpan/rowSpan) and doubles limited to only positive
    // numbers (progress max).
    let out = run(
        "<!doctype html><textarea id=t></textarea><input id=i>\
         <table><tr><td id=c></td></tr></table><progress id=p></progress>",
        r#"
        const $ = (id) => document.getElementById(id);
        const t = $('t');
        console.log(t.rows, t.cols);
        t.rows = 5; t.cols = 40;
        console.log(t.getAttribute('rows'), t.getAttribute('cols'), t.rows, t.cols);
        t.rows = 0; t.cols = 4294967295;
        console.log(t.getAttribute('rows'), t.getAttribute('cols'));
        t.setAttribute('rows', '0'); t.setAttribute('cols', '-3');
        console.log(t.rows, t.cols);
        t.setAttribute('rows', ' 7px');
        console.log(t.rows);
        const i = $('i');
        console.log(i.maxLength, t.minLength);
        try { i.maxLength = -1; } catch (e) { console.log(e.name); }
        i.maxLength = 5; t.minLength = 2;
        console.log(i.getAttribute('maxlength'), t.getAttribute('minlength'));
        const c = $('c');
        console.log(c.colSpan, c.rowSpan);
        c.setAttribute('colspan', '0'); c.setAttribute('rowspan', '70000');
        console.log(c.colSpan, c.rowSpan);
        c.setAttribute('colspan', '2000'); c.setAttribute('rowspan', '0');
        console.log(c.colSpan, c.rowSpan);
        const p = $('p');
        p.max = -1; p.max = 0;
        console.log(p.max, p.hasAttribute('max'));
        p.max = 2.5; console.log(p.max, p.getAttribute('max'));
        "#,
    );
    assert_eq!(
        out,
        [
            "2 20",
            "5 40 5 40",
            "2 20",
            "2 20",
            "7",
            "-1 -1",
            "IndexSizeError",
            "5 2",
            "1 1",
            "1 65534",
            "1000 0",
            "1 false",
            "2.5 2.5",
        ]
    );
}

#[test]
fn enumerated_reflection_limited_to_known_values() {
    // `loading` (img, iframe; www.amd.com sets it on its iframes),
    // `decoding`, `fetchPriority`, `referrerPolicy`, `scope`,
    // `shadowRootSlotAssignment`, `colorSpace`, and the other attributes
    // that used to answer with a default value and a warning.
    let out = run(
        "<!doctype html><img id=img><iframe id=f></iframe><a id=a href=x>link <b>text</b></a>\
         <table><tr><th id=th></th></tr></table><template id=tp></template><input id=in>\
         <marquee id=m></marquee><base id=base href='HTTP://h.test/p/../q'>\
         <datalist id=dl><option>1</option><div><option>2</option></div></datalist>\
         <map id=map><area><p><area></p></map>\
         <form id=form><fieldset><legend id=lg></legend></fieldset></form><legend id=lg2></legend>",
        r#"
        const $ = (id) => document.getElementById(id);
        const img = $('img'), f = $('f');
        console.log(img.loading, f.loading, img.decoding, img.fetchPriority, JSON.stringify(img.referrerPolicy));
        img.loading = 'LAZY'; f.loading = 'lazy';
        console.log(img.getAttribute('loading'), img.loading, f.loading);
        img.loading = 'bogus'; img.decoding = 'ASYNC'; img.fetchPriority = 'High';
        console.log(img.loading, img.decoding, img.fetchPriority);
        f.referrerPolicy = 'No-Referrer'; $('a').referrerPolicy = 'nope';
        console.log(f.referrerPolicy, f.getAttribute('referrerpolicy'), JSON.stringify($('a').referrerPolicy));
        const th = $('th');
        console.log(JSON.stringify(th.scope)); th.scope = 'ROW'; console.log(th.scope);
        console.log($('tp').shadowRootSlotAssignment, $('in').colorSpace);
        $('in').colorSpace = 'Display-P3'; console.log($('in').colorSpace);
        const m = $('m');
        console.log(m.loop); m.loop = 0; console.log(m.hasAttribute('loop')); m.loop = 3; console.log(m.loop);
        console.log($('a').text); $('a').text = 'plain'; console.log($('a').innerHTML);
        console.log($('base').href);
        const dl = $('dl');
        console.log(dl.options.length, dl.options === dl.options, $('map').areas.length);
        console.log($('lg').form === $('form'), $('lg2').form);
        "#,
    );
    assert_eq!(
        out,
        [
            "eager eager auto auto \"\"",
            "LAZY lazy lazy",
            "eager async high",
            "no-referrer No-Referrer \"\"",
            "\"\"",
            "row",
            "named limited-srgb",
            "display-p3",
            "-1",
            "false",
            "3",
            "link text",
            "plain",
            "http://h.test/q",
            "2 true 2",
            "true null",
        ]
    );
}

#[test]
fn autocomplete_on_hidden_input_and_bare_webauthn() {
    // A hidden input wears the autofill anchor mantle: "on"/"off" are not
    // valid there. "webauthn" alone is a valid value.
    let out = run(
        "<!doctype html><input id=h type=hidden autocomplete=on><input id=w autocomplete=webauthn>",
        r#"
        const h = document.getElementById('h');
        const seen = [h.autocomplete];
        h.setAttribute('autocomplete', 'off'); seen.push(h.autocomplete);
        h.setAttribute('autocomplete', 'email'); seen.push(h.autocomplete);
        h.type = 'text'; h.setAttribute('autocomplete', 'off'); seen.push(h.autocomplete);
        seen.push(document.getElementById('w').autocomplete);
        console.log(JSON.stringify(seen));
        "#,
    );
    assert_eq!(out, [r#"["","","email","off","webauthn"]"#]);
}

#[test]
fn autocomplete_exposes_valid_autofill_values() {
    let out = run(
        "<!doctype html><input id=a><input id=b autocomplete=ON><input id=c autocomplete=' Shipping  Email '>\
         <select id=d autocomplete=bogus></select><textarea id=e autocomplete='section-x billing work tel webauthn'></textarea>\
         <form id=f></form>",
        r#"
        const $ = (id) => document.getElementById(id);
        console.log(JSON.stringify(['a', 'b', 'c', 'd', 'e'].map((id) => $(id).autocomplete)));
        $('a').autocomplete = 'username';
        console.log($('a').getAttribute('autocomplete'), $('a').autocomplete);
        $('f').autocomplete = 'off';
        console.log($('f').getAttribute('autocomplete'), $('f').autocomplete);
        $('f').setAttribute('autocapitalize', 'off'); $('f').append($('a'));
        console.log(JSON.stringify([$('a').autocapitalize, $('b').autocapitalize, $('f').autocapitalize]));
        document.body.setAttribute('writingsuggestions', 'false');
        console.log($('b').writingSuggestions, document.documentElement.writingSuggestions);
        "#,
    );
    assert_eq!(
        out,
        [
            r#"["","on","shipping email","","section-x billing work tel webauthn"]"#,
            "username username",
            "off off",
            r#"["none","","none"]"#,
            "false true",
        ]
    );
}
