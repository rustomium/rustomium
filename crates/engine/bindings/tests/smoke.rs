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
