//! Inline caches of named property access across realms: one access site
//! sees DOM objects of two windows (the same interfaces, each realm's own
//! prototype objects), prototypes are changed in one realm only, and nodes
//! move between the documents. See `rustomium-bindings`'
//! `tests/inline_caches.rs` for the single-realm cases.

use rustomium_script::{FetchId, FetchResponse, Host, Page, PageOptions};

#[derive(Debug, Default)]
struct NoHost;

impl Host for NoHost {
    fn fetch(&mut self, _url: &str, _id: FetchId) -> FetchResponse {
        FetchResponse::Failed
    }

    fn fetch_sync(&mut self, _url: &str) -> Option<String> {
        None
    }
}

fn run(html: &str) -> Vec<String> {
    oxide_js::vm::icstats::set_verify(true);
    let mut p = Page::new(PageOptions {
        url: "https://a.test/".into(),
        host: Box::new(NoHost),
        ..PageOptions::default()
    });
    p.set_step_limit(Some(200_000_000));
    p.load(html, 1000.0);
    p.take_console()
        .into_iter()
        .filter(|m| m.level == "log" || m.level == "error")
        .map(|m| m.text)
        .collect()
}

#[test]
fn one_site_sees_the_objects_of_two_realms() {
    let out = run(r#"<!doctype html>
        <div id=mine class=outer></div>
        <iframe id=f srcdoc="<div id=theirs class=inner><span>x</span></div>"></iframe>
        <script>
          const eq = (label, got, want) => {
            if (!Object.is(got, want)) console.log(label + ": got " + String(got) + ", want " + String(want));
          };
          const thrown = (g) => { try { g(); return "no"; } catch (e) { return e.constructor.name; } };
          function nodeType(o) { return o.nodeType; }
          function className(o) { return o.className; }
          function setClassName(o, v) { o.className = v; }
          function firstChild(o) { return o.firstChild; }
          function expando(o) { return o.expando; }
          f.addEventListener("load", () => {
            const w = f.contentWindow, d = f.contentDocument;
            const mine = document.getElementById("mine"), theirs = d.getElementById("theirs");
            eq("distinct prototypes", Object.getPrototypeOf(mine) !== Object.getPrototypeOf(theirs), true);
            eq("same interface", Object.getPrototypeOf(theirs), w.HTMLDivElement.prototype);
            for (let i = 0; i < 60; i++) {
              eq("mine nodeType", nodeType(mine), 1); eq("theirs nodeType", nodeType(theirs), 1);
              eq("mine class", className(mine), "outer"); eq("theirs class", className(theirs), "inner");
              eq("documents", nodeType(document) + nodeType(d), 18);
              eq("mine missing", expando(mine), undefined); eq("theirs missing", expando(theirs), undefined);
            }
            // A change in one realm only.
            const original = Object.getOwnPropertyDescriptor(w.Node.prototype, "nodeType");
            Object.defineProperty(w.Node.prototype, "nodeType", { get() { return "theirs"; }, configurable: true });
            for (let i = 0; i < 3; i++) {
              eq("patched realm", nodeType(theirs), "theirs"); eq("other realm untouched", nodeType(mine), 1);
              eq("patched realm document", nodeType(d), "theirs"); eq("other realm document", nodeType(document), 9);
            }
            Object.defineProperty(w.Node.prototype, "nodeType", original);
            w.Element.prototype.expando = "inner only";
            for (let i = 0; i < 3; i++) { eq("theirs inherits", expando(theirs), "inner only"); eq("mine does not", expando(mine), undefined); }
            delete w.Element.prototype.expando;
            // A getter of one realm applied to a node of the other: the brand is the interface, not the realm.
            const get = Object.getOwnPropertyDescriptor(Element.prototype, "className").get;
            eq("cross-realm receiver", get.call(theirs), "inner");
            eq("cross-realm wrong receiver", thrown(() => get.call(d)), "TypeError");
            // A node adopted into the other document keeps its wrapper and its prototype.
            const span = theirs.firstChild, proto = Object.getPrototypeOf(span);
            span.expando = "travels";
            for (let i = 0; i < 60; i++) eq("before adoption", firstChild(theirs), span);
            mine.appendChild(span);
            for (let i = 0; i < 3; i++) {
              eq("adopted: gone from the old parent", firstChild(theirs), null);
              eq("adopted: same wrapper", firstChild(mine), span);
              eq("adopted: expando", expando(span), "travels");
              eq("adopted: prototype kept", Object.getPrototypeOf(span), proto);
              eq("adopted: members", nodeType(span), 1);
            }
            eq("adopted: owner", span.ownerDocument, document);
            // Setters through one site for both realms.
            for (let i = 0; i < 60; i++) {
              setClassName(mine, "m" + (i & 1)); setClassName(theirs, "t" + (i & 1));
              eq("mine set", mine.getAttribute("class"), "m" + (i & 1)); eq("theirs set", theirs.getAttribute("class"), "t" + (i & 1));
            }
            // The frame goes away: its objects keep working.
            f.remove();
            for (let i = 0; i < 3; i++) { eq("detached realm nodeType", nodeType(theirs), 1); eq("detached realm class", className(theirs), "t1"); }
            console.log("done");
          });
        </script>"#);
    assert_eq!(out, ["done"]);
}
