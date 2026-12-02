//! Inline caches of named property access with DOM objects as receivers:
//! WebIDL attributes and operations found on the interface prototypes
//! (dictionary-mode objects several levels up), expandos, brand checks,
//! legacy platform objects with named getters, and changes of the world
//! after the access sites are warm. Every script runs in the interpreter
//! and with the JIT compiling everything, with the engine's cross-check of
//! cache answers on (`OXJS_IC_VERIFY`); it logs differences from the
//! values the platform semantics give.

use oxide_js::Runtime;
use rustomium_dom::{Dom, ParseOptions, parse_document};

const HTML: &str = "<!doctype html><body><div id=box class=a data-x=hello><span id=sp>t</span><span>u</span></div>\
    <form id=frm name=theform action=/go><input name=field value=1><input name=submit value=2></form>\
    <img name=pic><ul id=list><li>1<li>2<li>3</ul><p id=para style='color: red'>text</p>";

const PRELUDE: &str = r#"
const eq = (label, got, want) => {
  if (!Object.is(got, want)) console.log(label + ": got " + String(got) + ", want " + String(want));
};
const thrown = (f) => { try { f(); return "no"; } catch (e) { return e instanceof TypeError ? "TypeError" : "other " + e; } };
function nodeType(o) { return o.nodeType; }
function firstChild(o) { return o.firstChild; }
function className(o) { return o.className; }
function setClassName(o, v) { o.className = v; }
function getAttr(o, n) { return o.getAttribute(n); }
function id(o) { return o.id; }
function expando(o) { return o.expando; }
function setExpando(o, v) { o.expando = v; }
function len(o) { return o.length; }
function item(o, i) { return o.item(i); }
function tagName(o) { return o.tagName; }
const $ = (i) => document.getElementById(i);
"#;

fn run_with(jit: Option<u32>, js: &str) -> Vec<String> {
    oxide_js::vm::icstats::set_verify(true);
    let mut b = Runtime::builder().print(false);
    b = match jit {
        Some(t) => b.jit(true).jit_threshold(t),
        None => b.jit(false),
    };
    let mut rt = b.build();
    let mut dom = Dom::new();
    let doc = parse_document(&mut dom, HTML, ParseOptions::default());
    let env = rustomium_bindings::install(rt.vm_mut(), dom, "https://example.test/");
    rustomium_bindings::set_document(rt.vm_mut(), &env, doc);
    rt.set_step_limit(Some(200_000_000));
    if let Err(e) = rt.eval_script(&format!("{PRELUDE}{js}"), "test.js") {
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

/// Runs `js` in every configuration; it must log nothing.
fn ok(js: &str) {
    for jit in [None, Some(0), Some(3)] {
        let out = run_with(jit, js);
        assert!(
            out.is_empty(),
            "jit {jit:?}:\n{}\nscript:\n{js}",
            out.join("\n")
        );
    }
}

#[test]
fn attributes_and_operations_of_the_interface_prototypes() {
    ok(r#"
const box = $("box"), sp = $("sp"), para = $("para"), text = sp.firstChild;
for (let i = 0; i < 60; i++) {
  eq("nodeType", nodeType(box), 1); eq("text nodeType", nodeType(text), 3); eq("document nodeType", nodeType(document), 9);
  eq("firstChild", firstChild(box), sp); eq("className", className(box), i == 0 || !(i & 1) ? "a" : "b"); eq("id", id(sp), "sp");
  eq("getAttribute", getAttr(box, "data-x"), "hello"); eq("tagName", tagName(para), "P");
  setClassName(box, i & 1 ? "a" : "b"); eq("className set", box.getAttribute("class"), i & 1 ? "a" : "b");
  eq("missing", expando(box), undefined);
}
setClassName(box, "a");
// Members inherited by every node kind through the same site.
const frag = document.createDocumentFragment(), comment = document.createComment("c");
for (let i = 0; i < 20; i++) {
  eq("fragment", nodeType(frag), 11); eq("comment", nodeType(comment), 8);
  eq("detached firstChild", firstChild(frag), null);
}
"#);
}

#[test]
fn expandos_shadow_and_unshadow_interface_members() {
    ok(r#"
const box = $("box"), sp = $("sp");
for (let i = 0; i < 60; i++) { eq("warm", nodeType(box), 1); eq("warm missing", expando(sp), undefined); }
setExpando(sp, 5);
for (let i = 0; i < 3; i++) { eq("expando", expando(sp), 5); eq("other wrapper", expando(box), undefined); }
for (let i = 0; i < 60; i++) { setExpando(sp, i); eq("expando store", expando(sp), i); }
delete sp.expando; eq("expando deleted", expando(sp), undefined);
for (let i = 0; i < 60; i++) { const li = document.createElement("li"); setExpando(li, i); eq("fresh wrappers", li.expando, i); }
// An own property shadows the attribute of the prototype (it is configurable there).
Object.defineProperty(box, "nodeType", { value: "mine", configurable: true });
for (let i = 0; i < 3; i++) { eq("own shadows nodeType", nodeType(box), "mine"); eq("others keep it", nodeType(sp), 1); }
delete box.nodeType; eq("unshadowed", nodeType(box), 1);
// A setter-only store must not create an own property.
setClassName(box, "z"); eq("no own className", Object.keys(box).length, 0); eq("attribute", box.getAttribute("class"), "z");
// The wrapper is the same object after its node moves or leaves the document.
sp.expando = "kept"; sp.remove(); eq("detached wrapper", expando(sp), "kept"); eq("detached nodeType", nodeType(sp), 1);
const other = document.implementation.createHTMLDocument("x");
other.body.appendChild(sp);
for (let i = 0; i < 3; i++) { eq("adopted expando", expando(sp), "kept"); eq("adopted member", nodeType(sp), 1); eq("adopted id", id(sp), "sp"); }
eq("adopted owner", sp.ownerDocument === other, true);
"#);
}

#[test]
fn prototype_members_are_redefined_and_prototypes_replaced() {
    ok(r#"
const box = $("box"), sp = $("sp"), para = $("para");
for (let i = 0; i < 60; i++) { eq("warm", nodeType(box), 1); eq("warm p", nodeType(para), 1); eq("warm tag", tagName(box), "DIV"); }
const original = Object.getOwnPropertyDescriptor(Node.prototype, "nodeType");
Object.defineProperty(Node.prototype, "nodeType", { get() { return "patched " + this.nodeName; }, configurable: true });
for (let i = 0; i < 3; i++) { eq("getter replaced", nodeType(box), "patched DIV"); eq("getter replaced p", nodeType(para), "patched P"); }
Object.defineProperty(Node.prototype, "nodeType", original);
for (let i = 0; i < 3; i++) eq("getter restored", nodeType(box), 1);
// A nearer prototype shadows.
Object.defineProperty(HTMLElement.prototype, "nodeType", { value: 42, configurable: true });
for (let i = 0; i < 3; i++) { eq("shadowed on HTMLElement.prototype", nodeType(box), 42); eq("text unaffected", nodeType(sp.firstChild), 3); }
delete HTMLElement.prototype.nodeType;
for (let i = 0; i < 3; i++) eq("unshadowed", nodeType(box), 1);
Element.prototype.expando = "inherited";
for (let i = 0; i < 3; i++) eq("missing member appears", expando(box), "inherited");
delete Element.prototype.expando;
for (let i = 0; i < 3; i++) eq("and disappears", expando(box), undefined);
// The wrapper's prototype is replaced.
const proto = Object.getPrototypeOf(para);
Object.setPrototypeOf(para, { get nodeType() { return "custom"; }, tagName: "fake" });
for (let i = 0; i < 3; i++) { eq("replaced prototype", nodeType(para), "custom"); eq("replaced prototype data", tagName(para), "fake"); }
Object.setPrototypeOf(para, proto);
for (let i = 0; i < 3; i++) { eq("prototype back", nodeType(para), 1); eq("prototype back tag", tagName(para), "P"); }
Object.setPrototypeOf(para, null);
eq("no prototype", nodeType(para), undefined);
Object.setPrototypeOf(para, proto);
// Operations are data properties of the prototypes.
const ga = Element.prototype.getAttribute;
Element.prototype.getAttribute = function (n) { return "wrapped " + ga.call(this, n); };
eq("operation replaced", getAttr(box, "data-x"), "wrapped hello");
Element.prototype.getAttribute = ga;
eq("operation restored", getAttr(box, "data-x"), "hello");
// A setter replaced and removed.
const cn = Object.getOwnPropertyDescriptor(Element.prototype, "className");
for (let i = 0; i < 60; i++) setClassName(box, "c" + (i & 3));
Object.defineProperty(Element.prototype, "className", { get: cn.get, set(v) { cn.set.call(this, "x-" + v); }, configurable: true });
setClassName(box, "q"); eq("setter replaced", className(box), "x-q");
Object.defineProperty(Element.prototype, "className", { get: cn.get, set: undefined, configurable: true });
setClassName(box, "r"); eq("setter removed", className(box), "x-q");
eq("setter removed: strict", thrown(() => { "use strict"; box.className = "s"; }), "TypeError");
Object.defineProperty(Element.prototype, "className", cn);
setClassName(box, "t"); eq("setter restored", className(box), "t");
"#);
}

#[test]
fn brand_checks_survive_the_caches() {
    ok(r#"
const box = $("box"), text = $("sp").firstChild;
for (let i = 0; i < 60; i++) { eq("warm", nodeType(box), 1); eq("warm class", className(box), "a"); setClassName(box, "a"); }
// Plain objects and objects of other interfaces with the same prototype chain and shape.
const fake = Object.create(HTMLDivElement.prototype);
for (let i = 0; i < 3; i++) {
  eq("plain object getter", thrown(() => nodeType(fake)), "TypeError");
  eq("plain object setter", thrown(() => setClassName(fake, "x")), "TypeError");
  eq("plain object operation", thrown(() => getAttr(fake, "id")), "TypeError");
}
const fake2 = {}; Object.setPrototypeOf(fake2, Object.getPrototypeOf(box));
eq("plain object, prototype set later", thrown(() => nodeType(fake2)), "TypeError");
// A text node given an element's prototype is still not an element.
const tproto = Object.getPrototypeOf(text);
Object.setPrototypeOf(text, HTMLDivElement.prototype);
for (let i = 0; i < 3; i++) {
  eq("node getter works on any node", nodeType(text), 3);
  eq("element getter on a text node", thrown(() => className(text)), "TypeError");
  eq("element setter on a text node", thrown(() => setClassName(text, "x")), "TypeError");
}
Object.setPrototypeOf(text, tproto);
// The getter itself called on wrong receivers.
const get = Object.getOwnPropertyDescriptor(Element.prototype, "className").get;
eq("undefined receiver", thrown(() => get.call(undefined)), "TypeError");
eq("event target receiver", thrown(() => get.call(window)), "TypeError");
eq("right receiver", get.call(box), "a");
// A Proxy around an element is not an element.
const p = new Proxy(box, {});
eq("proxy getter", thrown(() => nodeType(p)), "TypeError");
for (let i = 0; i < 3; i++) eq("element again", nodeType(box), 1);
"#);
}

#[test]
fn legacy_platform_objects() {
    ok(r#"
const list = $("list"), frm = $("frm");
const items = list.children, nodes = list.childNodes, cls = $("box").classList;
function named(o) { return o.field; }
function namedItem(o) { return o.namedItem; }
function action(o) { return o.action; }
function setAction(o, v) { o.action = v; }
function submit(o) { return o.submit; }
function create(o) { return o.createElement; }
function images(o) { return o.images; }
function body(o) { return o.body; }
function contains(o) { return o.contains("a"); }
for (let i = 0; i < 60; i++) {
  eq("collection length", len(items), 3); eq("collection item", item(items, 1), list.children[1]);
  eq("node list length", len(nodes), 3); eq("node list item", item(nodes, 0), list.firstChild);
  eq("collection missing", expando(items), undefined);
  eq("token list", contains(cls), true); eq("token list length", len(cls), 1);
  // A named property of the form, and its own members.
  eq("form named", named(frm), frm.elements[0]); eq("form member", typeof namedItem(frm), "undefined");
  eq("form attribute", action(frm).endsWith("/go"), true);
  // `submit` is both an operation and the name of a control: forms override built-ins.
  eq("form override", submit(frm), frm.elements[1]);
  // The document has a named getter too; its members are found on the prototypes.
  eq("document operation", typeof create(document), "function");
  eq("document member", body(document), document.body);
  eq("document collection", len(images(document)), 1);
  eq("document missing", expando(document), undefined);
}
// The named properties change under warm sites.
list.appendChild(list.firstChild.cloneNode(true));
eq("collection grew", len(items), 4); eq("node list grew", len(nodes), 4);
document.expando = "doc"; for (let i = 0; i < 3; i++) eq("document expando", expando(document), "doc");
delete document.expando; for (let i = 0; i < 3; i++) eq("document expando deleted", expando(document), undefined);
Document.prototype.expando = "proto"; eq("document prototype member", expando(document), "proto");
delete Document.prototype.expando; eq("document prototype member deleted", expando(document), undefined);
frm.elements[1].remove();
for (let i = 0; i < 3; i++) eq("form override gone", typeof submit(frm), "function");
const extra = document.createElement("input"); extra.name = "action"; frm.appendChild(extra);
for (let i = 0; i < 3; i++) eq("form attribute overridden", action(frm), extra);
extra.remove();
for (let i = 0; i < 3; i++) eq("form attribute back", action(frm).endsWith("/go"), true);
// Stores: a setter of the prototype, an expando, a named property that is read-only.
for (let i = 0; i < 60; i++) { setAction(frm, "/a" + (i & 1)); eq("form setter", frm.getAttribute("action"), "/a" + (i & 1)); }
for (let i = 0; i < 60; i++) { setExpando(items, i); eq("collection expando", expando(items), i); }
delete items.expando; eq("collection expando deleted", expando(items), undefined);
const tagged = document.createElement("li"); tagged.id = "expando"; list.appendChild(tagged);
for (let i = 0; i < 3; i++) eq("named item where the expando was", expando(items), tagged);
setExpando(items, 1);
eq("a named property is not overwritten", expando(items), tagged);
tagged.remove();
for (let i = 0; i < 3; i++) eq("named item gone", expando(items), undefined);
setExpando(items, 2); eq("expando again", expando(items), 2);
"#);
}

#[test]
fn getters_that_change_the_world() {
    ok(r#"
const box = $("box");
let n = 0;
const original = Object.getOwnPropertyDescriptor(Node.prototype, "firstChild");
Object.defineProperty(Node.prototype, "firstChild", { get() {
  if (++n == 70) Object.defineProperty(Node.prototype, "firstChild", original);
  return "counted";
}, configurable: true });
for (let i = 1; i <= 100; i++) eq("self-restoring getter " + i, firstChild(box), i < 70 ? "counted" : i == 70 ? "counted" : $("sp"));
// A native getter that creates wrappers while the site is used with many receivers.
const lis = [];
for (let i = 0; i < 200; i++) { const li = document.createElement("li"); li.appendChild(document.createTextNode("t" + i)); lis.push(li); }
let total = 0;
for (let i = 0; i < 200; i++) total += firstChild(lis[i]).data.length;
eq("wrappers created by getters", total, 2 * 10 + 3 * 90 + 4 * 100);
"#);
}
