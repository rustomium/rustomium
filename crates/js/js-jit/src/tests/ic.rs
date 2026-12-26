//! Inline caches for prototype-chain, dictionary-mode and accessor
//! properties: every script warms its access sites and then changes the
//! world (shadowing properties, redefinitions, prototype changes,
//! dictionary mode, proxies, freezing, accessors with side effects) and
//! compares each access with the value JavaScript semantics give. A script
//! evaluates to `ok` or to the list of differences. Each runs in the
//! interpreter, the baseline JIT and the optimizing tier (`check`), with
//! the VM's own cross-check of every cache answer switched on
//! (`OXJS_IC_VERIFY`).

use super::check;

const PRELUDE: &str = r#"
var log = [];
function eq(label, got, want) {
  if (!Object.is(got, want)) log.push(label + ": got " + String(got) + ", want " + String(want));
}
function thrown(f) {
  try { f(); return "no"; } catch (e) { return e instanceof TypeError ? "TypeError" : "other " + e; }
}
function getx(o) { return o.x; }
function gety(o) { return o.y; }
function setx(o, v) { o.x = v; }
function setxs(o, v) { "use strict"; o.x = v; }
function callm(o) { return o.m(); }
function miss(o) { return o.nope; }
function len(o) { return o.length; }
// An object in dictionary mode with `n` properties besides those added later.
function dict(n) {
  var p = { gone: 0 };
  for (var i = 0; i < n; i++) p["k" + i] = i;
  delete p.gone;
  return p;
}
"#;

fn ok(src: &str) {
    oxide_js_vm::icstats::set_verify(true);
    let (r, _) = check(&format!(
        "{PRELUDE}{src}\nlog.length ? log.join('\\n') : 'ok'"
    ));
    assert_eq!(r, "string ok", "script:\n{src}");
}

#[test]
fn receiver_shadows_and_unshadows_a_prototype_property() {
    ok(r#"
function P() {} P.prototype.x = 1; P.prototype.m = function () { return 7; };
var a = new P(), b = new P();
for (var i = 0; i < 40; i++) { eq("warm x", getx(a), 1); eq("warm m", callm(b), 7); }
b.x = 2;
eq("own shadows", getx(b), 2); eq("other receiver", getx(a), 1);
delete b.x;
for (var i = 0; i < 3; i++) eq("after delete", getx(b), 1);
Object.defineProperty(a, "x", { get() { return 9; }, configurable: true });
for (var i = 0; i < 3; i++) eq("own accessor shadows", getx(a), 9);
P.prototype.x = 5; eq("prototype value written", getx(b), 5);
P.prototype.m = function () { return 8; }; eq("method replaced", callm(b), 8);
b.m = function () { return 9; }; eq("method shadowed", callm(b), 9);
delete P.prototype.x;
for (var i = 0; i < 3; i++) { eq("deleted from prototype", getx(b), undefined); eq("own accessor stays", getx(a), 9); }
Object.prototype.x = "op"; eq("found further up", getx(b), "op"); delete Object.prototype.x;
eq("gone again", getx(b), undefined);
"#);
}

#[test]
fn holder_property_is_redefined() {
    ok(r#"
function P() {} P.prototype.x = 1;
var a = new P();
for (var i = 0; i < 40; i++) eq("warm", getx(a), 1);
Object.defineProperty(P.prototype, "x", { get() { return 2; }, configurable: true });
for (var i = 0; i < 40; i++) eq("data to accessor", getx(a), 2);
Object.defineProperty(P.prototype, "x", { get() { return 3; }, configurable: true });
for (var i = 0; i < 40; i++) eq("getter replaced", getx(a), 3);
Object.defineProperty(P.prototype, "x", { get: undefined, set(v) {}, configurable: true });
for (var i = 0; i < 3; i++) eq("no getter", getx(a), undefined);
Object.defineProperty(P.prototype, "x", { value: 4, writable: false, configurable: false });
for (var i = 0; i < 40; i++) eq("accessor to read-only data", getx(a), 4);
setx(a, 5); eq("read-only inherited: sloppy store ignored", getx(a), 4);
eq("read-only inherited: strict store throws", thrown(function () { setxs(a, 5); }), "TypeError");
eq("no own property", Object.prototype.hasOwnProperty.call(a, "x"), false);
// The same on a dictionary-mode prototype.
var D = dict(70); D.x = 1; var d = Object.create(D);
for (var i = 0; i < 40; i++) eq("dict warm", getx(d), 1);
Object.defineProperty(D, "x", { get() { return this.k1 + 1; }, configurable: true });
for (var i = 0; i < 40; i++) eq("dict data to accessor", getx(d), 2);
Object.defineProperty(D, "x", { get() { return 3; }, configurable: true });
for (var i = 0; i < 40; i++) eq("dict getter replaced", getx(d), 3);
Object.defineProperty(D, "x", { value: 4, writable: true, configurable: true, enumerable: false });
for (var i = 0; i < 40; i++) eq("dict accessor to data", getx(d), 4);
D.x = 6; eq("dict value written", getx(d), 6);
Object.defineProperty(D, "x", { writable: false });
setx(d, 7); eq("dict read-only inherited", getx(d), 6);
eq("dict strict", thrown(function () { setxs(d, 7); }), "TypeError");
"#);
}

#[test]
fn prototypes_are_replaced_at_every_level() {
    ok(r#"
var A = { x: "A" }, B = Object.create(A), C = Object.create(B), o = Object.create(C);
for (var i = 0; i < 40; i++) { eq("warm x", getx(o), "A"); eq("warm y", gety(o), undefined); }
var A2 = { x: "A2", y: "y2" };
Object.setPrototypeOf(B, A2);
for (var i = 0; i < 3; i++) { eq("level 3 replaced", getx(o), "A2"); eq("level 3 y", gety(o), "y2"); }
Object.setPrototypeOf(C, { x: "C2" });
for (var i = 0; i < 3; i++) { eq("level 2 replaced", getx(o), "C2"); eq("level 2 y", gety(o), undefined); }
Object.setPrototypeOf(o, null);
for (var i = 0; i < 3; i++) { eq("null prototype", getx(o), undefined); eq("null y", gety(o), undefined); }
Object.setPrototypeOf(o, B);
for (var i = 0; i < 3; i++) { eq("back", getx(o), "A2"); eq("back y", gety(o), "y2"); }
o.__proto__ = A;
for (var i = 0; i < 3; i++) eq("__proto__ assignment", getx(o), "A");
B.x = "B"; Object.setPrototypeOf(o, B);
for (var i = 0; i < 3; i++) eq("intermediate has it now", getx(o), "B");
// A chain that ended at null gets a continuation.
var N = Object.create(null), n = Object.create(N);
for (var i = 0; i < 40; i++) eq("warm missing", gety(n), undefined);
Object.setPrototypeOf(N, { y: 1 });
for (var i = 0; i < 3; i++) eq("chain extended", gety(n), 1);
// A store that added a property now meets a setter further up.
function K() {} var seen = 0;
function init(o, v) { o.y = v; }
for (var i = 0; i < 40; i++) { var k = new K(); init(k, i); eq("warm add", k.y, i); }
Object.setPrototypeOf(K.prototype, { set y(v) { seen = v; } });
var k = new K(); init(k, 77);
eq("setter on new prototype", seen, 77); eq("nothing added", Object.keys(k).length, 0);
"#);
}

#[test]
fn dictionary_mode_prototypes_and_receivers() {
    ok(r#"
var D = dict(100); D.x = "D"; D.m = function () { return this.t; };
var M = Object.create(D), o = Object.create(M); o.t = "t";
function getk(o) { return o.k5; }
for (var i = 0; i < 40; i++) {
  eq("warm x", getx(o), "D"); eq("warm m", callm(o), "t"); eq("warm k", getk(o), 5);
  eq("warm missing", miss(o), undefined);
}
M.x = "M"; for (var i = 0; i < 3; i++) eq("shaped intermediate shadows", getx(o), "M");
delete M.x; for (var i = 0; i < 3; i++) eq("intermediate now a dictionary", getx(o), "D");
M.x = "M2"; for (var i = 0; i < 3; i++) eq("dictionary intermediate shadows", getx(o), "M2");
delete M.x; for (var i = 0; i < 3; i++) eq("unshadowed", getx(o), "D");
D.x = "D2"; eq("value written", getx(o), "D2");
delete D.k5; for (var i = 0; i < 3; i++) eq("key deleted from holder", getk(o), undefined);
D.k5 = 55; for (var i = 0; i < 3; i++) eq("key added again", getk(o), 55);
D.nope = 1; for (var i = 0; i < 3; i++) eq("missing key appears", miss(o), 1);
delete D.nope; for (var i = 0; i < 3; i++) eq("and disappears", miss(o), undefined);
M.nope = 2; for (var i = 0; i < 3; i++) eq("appears on the intermediate", miss(o), 2);
delete M.nope;
// Compaction moves the entries.
for (var i = 0; i < 90; i++) delete D["k" + i];
for (var i = 0; i < 3; i++) {
  eq("after compaction x", getx(o), "D2"); eq("after compaction m", callm(o), "t");
  eq("after compaction k", getk(o), undefined);
}
for (var i = 0; i < 40; i++) D["n" + i] = i;
eq("after growth", getx(o), "D2");
// A dictionary-mode receiver.
var r = dict(70); r.x = 1;
for (var i = 0; i < 40; i++) { eq("receiver warm", getx(r), 1); eq("receiver missing", miss(r), undefined); }
for (var i = 0; i < 40; i++) { setx(r, i); eq("receiver store", getx(r), i); }
delete r.k1; eq("other key deleted", getx(r), 39);
r.nope = 3; eq("key added", miss(r), 3); delete r.nope; eq("key removed", miss(r), undefined);
Object.defineProperty(r, "x", { value: 3, writable: false, configurable: true, enumerable: true });
setx(r, 4); eq("read-only now", getx(r), 3);
eq("strict", thrown(function () { setxs(r, 4); }), "TypeError");
Object.defineProperty(r, "x", { get() { return "acc"; }, set(v) { this.s = v; }, configurable: true });
for (var i = 0; i < 40; i++) { eq("own accessor", getx(r), "acc"); setx(r, i); eq("own setter", r.s, i); }
delete r.x; eq("deleted", getx(r), undefined);
setx(r, 8); eq("created again", getx(r), 8);
// Many objects with distinct dictionaries at one site.
var rs = []; for (var i = 0; i < 8; i++) { var q = dict(3 + i); q.x = i; rs.push(q); }
for (var n = 0; n < 20; n++) for (var i = 0; i < 8; i++) { eq("many", getx(rs[i]), i + n); setx(rs[i], i + n + 1); }
// A receiver that becomes a dictionary between hits.
var s = { a: 1, x: 2 };
for (var i = 0; i < 40; i++) eq("shaped", getx(s), 2);
delete s.a; for (var i = 0; i < 40; i++) eq("dictionary", getx(s), 2);
s.x = 3; eq("store", getx(s), 3);
"#);
}

#[test]
fn deep_prototype_chains() {
    ok(r#"
function chain(n, top) { var o = top; for (var i = 0; i < n; i++) o = Object.create(o); return o; }
var depths = [1, 3, 4, 5, 6, 8, 14, 15, 16, 17, 30];
for (var di = 0; di < depths.length; di++) {
  var d = depths[di];
  // Sites of their own for this depth, and the shared ones of the prelude.
  var gx = new Function("o", "return o.x"), gm = new Function("o", "return o.nope");
  var ss = new Function("o", "v", "o.s = v"), gg = new Function("o", "return o.g");
  var top = { x: d, set s(v) { this._s = v; }, get g() { return this._s; } };
  var o = chain(d, top);
  for (var i = 0; i < 40; i++) {
    eq(d + " x", gx(o), d); eq(d + " shared x", getx(o), d); eq(d + " missing", gm(o), undefined);
    ss(o, i); eq(d + " accessors", gg(o), i);
  }
  var mid = o; for (var i = 0; i < (d >> 1) + 1; i++) mid = Object.getPrototypeOf(mid);
  if (mid !== top) {
    mid.x = "mid"; eq(d + " middle shadows", gx(o), "mid"); eq(d + " shared", getx(o), "mid");
    delete mid.x;
  }
  for (var i = 0; i < 3; i++) eq(d + " unshadowed", gx(o), d);
  top.nope = 1; eq(d + " appears", gm(o), 1); delete top.nope;
  for (var i = 0; i < 3; i++) eq(d + " disappears", gm(o), undefined);
  Object.setPrototypeOf(top, { nope: "end", x: "end" });
  for (var i = 0; i < 3; i++) { eq(d + " chain extended", gm(o), "end"); eq(d + " x unchanged", gx(o), d); }
  Object.defineProperty(mid, "s", { set(v) { this._s = "mid" + v; }, configurable: true });
  ss(o, 1); eq(d + " setter shadowed", gg(o), "mid1");
  delete mid.s; if (mid !== top) { ss(o, 2); eq(d + " setter unshadowed", gg(o), 2); }
  // A store that adds a property through the whole chain.
  var add = new Function("o", "v", "o.fresh = v");
  for (var i = 0; i < 40; i++) { var c = Object.create(o); add(c, i); eq(d + " add", c.fresh, i); }
  Object.defineProperty(top, "fresh", { value: "ro", writable: false, configurable: true });
  var c = Object.create(o); add(c, 1);
  eq(d + " add blocked by a read-only property", c.fresh, "ro");
  eq(d + " nothing added", Object.keys(c).length, 0);
}
"#);
}

#[test]
fn proxies_and_exotic_objects_in_the_chain() {
    ok(r#"
var hits = 0, T = { x: 1 }, o = Object.create(T);
for (var i = 0; i < 40; i++) eq("warm", getx(o), 1);
var px = new Proxy(T, { get(t, k, r) { hits++; return k === "x" ? "proxied" : Reflect.get(t, k, r); },
                        set(t, k, v, r) { hits += 100; return Reflect.set(t, k, v, r); } });
Object.setPrototypeOf(o, px);
for (var i = 0; i < 3; i++) eq("proxy in the chain", getx(o), "proxied");
eq("trap ran", hits, 3);
setx(o, 5); eq("set trap ran", hits, 103); eq("store through proxy", Object.getOwnPropertyDescriptor(o, "x").value, 5);
for (var i = 0; i < 3; i++) eq("proxy receiver", getx(new Proxy({ x: 5 }, {})), 5);
Object.setPrototypeOf(o, T); delete o.x; eq("back to plain", getx(o), 1);
// An Array as a prototype: `length` is not an ordinary property.
var ap = [1, 2, 3], oa = Object.create(ap);
for (var i = 0; i < 40; i++) eq("array proto length", len(oa), 3);
ap.push(4); eq("array grew", len(oa), 4);
var arr = [1, 2]; for (var i = 0; i < 40; i++) eq("array", len(arr), 2);
// A String object as a prototype and as a receiver.
var so = Object.create(new String("abc"));
for (var i = 0; i < 40; i++) { eq("string proto length", len(so), 3); eq("string length", len("abcd"), 4); }
// A typed array in the chain.
var ta = Object.create(new Uint8Array(4));
for (var i = 0; i < 40; i++) eq("typed array missing", miss(ta), undefined);
Uint8Array.prototype.nope = 1; eq("typed array proto gains it", miss(ta), 1); delete Uint8Array.prototype.nope;
// An arguments object.
function args() { return arguments; }
var ar = args(1, 2);
for (var i = 0; i < 40; i++) eq("arguments length", len(ar), 2);
ar.length = 9; eq("arguments length written", len(ar), 9);
// Functions: own, lazily created and inherited properties.
function F() {} var fs = [F, function () {}, () => 1, class {}, Math.max, F.bind(null)];
function proto(f) { return f.prototype; }
function name(f) { return f.name; }
function call(f) { return f.call; }
for (var n = 0; n < 20; n++) for (var i = 0; i < fs.length; i++) {
  eq("prototype " + i, typeof proto(fs[i]), i < 2 || i == 3 ? "object" : "undefined");
  eq("call " + i, call(fs[i]), Function.prototype.call);
  eq("name " + i, name(fs[i]), ["F", "", "", "", "max", "bound F"][i]);
}
"#);
}

#[test]
fn frozen_sealed_and_non_extensible_objects() {
    ok(r#"
function P() {} var a = new P(); a.x = 1;
for (var i = 0; i < 40; i++) { setxs(a, i); eq("warm store", a.x, i); }
Object.freeze(a);
eq("frozen receiver: strict", thrown(function () { setxs(a, 5); }), "TypeError");
setx(a, 5); eq("frozen receiver: value", a.x, 39);
function init(o, v) { "use strict"; o.y = v; }
function C() {}
for (var i = 0; i < 40; i++) { var c = new C(); init(c, i); eq("warm add", c.y, i); }
var c = new C(); Object.preventExtensions(c);
eq("non-extensible receiver", thrown(function () { init(c, 1); }), "TypeError");
eq("nothing added", "y" in c, false);
var e = Object.seal(new C());
eq("sealed receiver", thrown(function () { init(e, 1); }), "TypeError");
function Q() {}
for (var i = 0; i < 40; i++) init(new Q(), i);
Object.defineProperty(Q.prototype, "y", { value: 0, writable: false, configurable: true });
eq("read-only on the prototype", thrown(function () { init(new Q(), 1); }), "TypeError");
Object.defineProperty(Q.prototype, "y", { value: 0, writable: true });
var q = new Q(); init(q, 3); eq("writable again", q.y, 3); eq("own", Object.keys(q).join(), "y");
Object.freeze(Q.prototype);
eq("frozen prototype", thrown(function () { init(new Q(), 1); }), "TypeError");
var seen;
function R() {}
for (var i = 0; i < 40; i++) init(new R(), i);
Object.defineProperty(R.prototype, "y", { set(v) { seen = v; }, configurable: true });
var r = new R(); init(r, 42); eq("setter appeared", seen, 42); eq("no own property", Object.keys(r).length, 0);
function S() {}
for (var i = 0; i < 40; i++) init(new S(), i);
Object.defineProperty(Object.prototype, "y", { set(v) { seen = "op" + v; }, configurable: true });
init(new S(), 3); eq("setter at the end of the chain", seen, "op3");
delete Object.prototype.y;
var s = new S(); init(s, 4); eq("setter gone", s.y, 4);
// A frozen dictionary-mode prototype keeps answering loads.
var D = dict(70); D.x = 1; var d = Object.create(D);
for (var i = 0; i < 40; i++) eq("warm", getx(d), 1);
Object.freeze(D);
for (var i = 0; i < 3; i++) eq("frozen prototype load", getx(d), 1);
eq("frozen prototype store", thrown(function () { setxs(d, 2); }), "TypeError");
"#);
}

#[test]
fn accessors_with_side_effects() {
    ok(r#"
// A getter that replaces itself by a data property.
var P = { get x() { delete P.x; P.x = "data"; return "first"; } };
var o = Object.create(P);
eq("first", getx(o), "first");
for (var i = 0; i < 40; i++) eq("then data", getx(o), "data");
// Getters that change the receiver's prototype.
var A = { get v() { Object.setPrototypeOf(this, B); return "A"; } };
var B = { get v() { Object.setPrototypeOf(this, A); return "B"; } };
var t = Object.create(A), s = "";
function getv(o) { return o.v; }
for (var i = 0; i < 50; i++) s += getv(t);
eq("alternating prototypes", s, "AB".repeat(25));
// A getter that throws after the site is warm.
var n = 0, Th = { get z() { if (++n > 45) throw new TypeError("boom"); return n; } };
var u = Object.create(Th);
function getz(o) { return o.z; }
for (var i = 1; i <= 45; i++) eq("counting", getz(u), i);
eq("throws", thrown(function () { getz(u); }), "TypeError");
eq("and again", thrown(function () { getz(u); }), "TypeError");
// A getter that defines the property on the receiver (lazy initialization).
var L = { get lazy() {
  Object.defineProperty(this, "lazy", { value: "own", writable: true, configurable: true, enumerable: true });
  return "computed"; } };
function getl(o) { return o.lazy; }
for (var i = 0; i < 30; i++) { var q = Object.create(L); eq("computed", getl(q), "computed"); eq("own", getl(q), "own"); }
// A setter that defines the property on the receiver.
var St = { set w(v) {
  Object.defineProperty(this, "w", { value: v, writable: true, configurable: true, enumerable: true }); } };
function setw(o, v) { o.w = v; }
for (var i = 0; i < 30; i++) {
  var q = Object.create(St); setw(q, 1); eq("defined by setter", q.w, 1);
  setw(q, 2); eq("plain store", q.w, 2); eq("one key", Object.keys(q).join(), "w");
}
// A setter that removes itself, one that throws, and the value of the assignment.
var calls = 0, Rm = { set r(v) { calls++; delete Rm.r; } }, rm = Object.create(Rm);
function setr(o, v) { return (o.r = v); }
eq("assignment value", setr(rm, 5), 5); eq("setter ran", calls, 1);
eq("assignment value 2", setr(rm, 6), 6); eq("created", rm.r, 6); eq("setter ran once", calls, 1);
var Tw = { set e(v) { if (v > 40) throw new TypeError("no"); this._e = v; } }, tw = Object.create(Tw);
function sete(o, v) { o.e = v; }
for (var i = 0; i <= 40; i++) { sete(tw, i); eq("set", tw._e, i); }
eq("setter throws", thrown(function () { sete(tw, 41); }), "TypeError"); eq("kept", tw._e, 40);
// A getter that puts the holder into dictionary mode and back out of the chain.
var H = { extra: 1, get h() { delete H.extra; H.extra = 1; return "h"; } }, ho = Object.create(H);
function geth(o) { return o.h; }
for (var i = 0; i < 40; i++) eq("self-modifying holder", geth(ho), "h");
// A getter running a collection-heavy loop keeps its receiver and itself.
var G = { get big() { var a = []; for (var i = 0; i < 2000; i++) a.push({ i: i }); delete G.big; return a.length + this.id; } };
var go = Object.create(G); go.id = 5;
function getbig(o) { return o.big; }
eq("allocating getter", getbig(go), 2005); eq("removed itself", getbig(go), undefined);
"#);
}

#[test]
fn setters_from_the_cache() {
    ok(r#"
class A { set v(x) { this._v = x; } get v() { return this._v; } }
class B extends A {}
var b = new B();
function setv(o, x) { o.v = x; }
function setvs(o, x) { "use strict"; o.v = x; }
function getv(o) { return o.v; }
function asg(o, x) { return (o.v = x); }
for (var i = 0; i < 40; i++) { setv(b, i); eq("warm", getv(b), i); eq("assignment value", asg(b, -i), -i); }
Object.defineProperty(A.prototype, "v", { set(x) { this._v = -x; return "ignored"; }, get() { return this._v; }, configurable: true });
for (var i = 0; i < 3; i++) { setv(b, 5); eq("setter replaced", getv(b), -5); eq("value of the assignment", asg(b, 7), 7); }
Object.defineProperty(A.prototype, "v", { get() { return "ro"; }, set: undefined, configurable: true });
setv(b, 6); eq("no setter: sloppy", getv(b), "ro");
eq("no setter: strict", thrown(function () { setvs(b, 1); }), "TypeError");
Object.defineProperty(A.prototype, "v", { value: "d", writable: true, configurable: true });
setv(b, 7); eq("data now: own property created", Object.prototype.hasOwnProperty.call(b, "v"), true); eq("value", getv(b), 7);
var b2 = new B();
Object.defineProperty(B.prototype, "v", { set(x) { this._v = "B" + x; }, configurable: true });
for (var i = 0; i < 3; i++) { setv(b2, i); eq("nearer setter", b2._v, "B" + i); }
delete B.prototype.v; delete A.prototype.v; setv(b2, 9); eq("no accessor left", b2.v, 9);
// Primitive receivers.
Object.defineProperty(Number.prototype, "v", { set(x) { "use strict"; seenThis = typeof this; }, configurable: true });
var seenThis; setv(5, 1); eq("primitive receiver", seenThis, "number"); delete Number.prototype.v;
// `__proto__`: a native setter on Object.prototype.
function setp(o, p) { o.__proto__ = p; }
var p1 = { tag: 1 }, p2 = { tag: 2 }, c = {};
for (var i = 0; i < 40; i++) { setp(c, i & 1 ? p1 : p2); eq("__proto__ setter", Object.getPrototypeOf(c), i & 1 ? p1 : p2); }
setp(c, 5); eq("non-object ignored", Object.getPrototypeOf(c), p1);
var bare = Object.create(null); setp(bare, p1);
eq("own data property without the setter", Object.getPrototypeOf(bare), null); eq("stored", bare.__proto__, p1);
var frozen = Object.preventExtensions({});
eq("non-extensible", thrown(function () { setp(frozen, p1); }), "TypeError");
// Own accessors, shaped and many shapes.
var objs = [];
for (var i = 0; i < 12; i++) {
  var q = {}; for (var j = 0; j < i; j++) q["p" + j] = j;
  Object.defineProperty(q, "v", { set(x) { this.w = x; }, get() { return this.w; }, configurable: true, enumerable: true });
  q.w = 0; objs.push(q);
}
for (var n = 0; n < 20; n++) for (var i = 0; i < objs.length; i++) { setv(objs[i], n + i); eq("own setter " + i, getv(objs[i]), n + i); }
"#);
}

#[test]
fn native_accessors_and_brand_checks() {
    ok(r#"
function size(o) { return o.size; }
var m = new Map([[1, 2]]);
for (var i = 0; i < 40; i++) eq("map size", size(m), 1);
m.set(3, 4); eq("map grew", size(m), 2);
var fake = Object.create(Map.prototype);
for (var i = 0; i < 3; i++) eq("wrong receiver", thrown(function () { size(fake); }), "TypeError");
var same = {}; Object.setPrototypeOf(same, Map.prototype);
eq("plain object with the prototype", thrown(function () { size(same); }), "TypeError");
var st = new Set([1, 2, 3]);
for (var i = 0; i < 40; i++) { eq("set size", size(st), 3); eq("map size", size(m), 2); }
eq("set with the map getter", thrown(function () {
  Object.getOwnPropertyDescriptor(Map.prototype, "size").get.call(st); }), "TypeError");
function bl(o) { return o.byteLength; }
var ab = new ArrayBuffer(8);
for (var i = 0; i < 40; i++) eq("byteLength", bl(ab), 8);
eq("wrong receiver", thrown(function () { bl(Object.create(ab)); }), "TypeError");
function flags(o) { return o.global; }
var re = /a/g;
for (var i = 0; i < 40; i++) eq("regexp flag", flags(re), true);
eq("another regexp", flags(/a/), false);
Object.defineProperty(RegExp.prototype, "global", { get() { return "patched"; }, configurable: true });
eq("getter replaced by script", flags(re), "patched");
function desc(o) { return o.description; }
var sy = Symbol("d");
for (var i = 0; i < 40; i++) eq("symbol description", desc(sy), "d");
// A native getter replaced while it is the cached one.
var orig = Object.getOwnPropertyDescriptor(Map.prototype, "size");
Object.defineProperty(Map.prototype, "size", { get() { return "mine"; }, configurable: true });
eq("replaced", size(m), "mine");
Object.defineProperty(Map.prototype, "size", orig);
eq("restored", size(m), 2);
Object.defineProperty(m, "size", { value: "own", configurable: true });
eq("shadowed on the receiver", size(m), "own");
delete m.size; eq("unshadowed", size(m), 2);
"#);
}

#[test]
fn megamorphic_sites_and_chain_table_turnover() {
    ok(r#"
var kinds = [];
for (var i = 0; i < 24; i++) {
  var proto = i % 3 == 0 ? dict(3) : {};
  Object.defineProperty(proto, "x", i % 2 ? { get: new Function("return " + i), configurable: true }
                                           : { value: i, writable: true, configurable: true });
  proto.m = new Function("return this.x + 1");
  var o = Object.create(i % 4 == 0 ? Object.create(proto) : proto);
  for (var j = 0; j < i % 5; j++) o["own" + j] = j;
  kinds.push(o);
}
for (var n = 0; n < 12; n++) for (var i = 0; i < kinds.length; i++) {
  eq("x " + i, getx(kinds[i]), i); eq("m " + i, callm(kinds[i]), i + 1); eq("missing " + i, miss(kinds[i]), undefined);
}
Object.prototype.nope = "there";
for (var i = 0; i < kinds.length; i++) eq("appears " + i, miss(kinds[i]), "there");
delete Object.prototype.nope;
for (var i = 0; i < kinds.length; i++) eq("gone " + i, miss(kinds[i]), undefined);
// More distinct dictionary-mode chains than the chain table holds.
function fresh(i) { var p = { z: 0, x: i }; delete p.z; return p; }
var keep = Object.create(fresh(-1));
for (var i = 0; i < 17000; i++) {
  var o = Object.create(fresh(i));
  if (getx(o) !== i) { eq("fresh chain " + i, getx(o), i); break; }
  if ((i & 1023) == 0) eq("kept chain " + i, getx(keep), -1);
}
eq("kept chain", getx(keep), -1);
"#);
}

#[test]
fn hits_across_tier_changes() {
    ok(r#"
var P = { get v() { return this.k; } }, o = Object.create(P); o.k = 1;
function loop(o) {
  var s = 0;
  for (var i = 0; i < 300; i++) {
    if (i == 250) o.k = "s";
    if (i == 270) Object.defineProperty(P, "v", { value: 7, configurable: true });
    s = s + o.v;
  }
  return s;
}
eq("getter, type change and redefinition in a hot loop", loop(o), "250" + "s".repeat(20) + "7".repeat(30));
var D = dict(70); D.inc = function (n) { return n + this.step; };
var d = Object.create(D); d.step = 2;
function sum(o) { var s = 0; for (var i = 0; i < 400; i++) { if (i == 300) D.inc = function (n) { return n - 1; }; s = o.inc(s); } return s; }
eq("method of a dictionary prototype replaced in a hot loop", sum(d), 600 - 100);
var Sx = { set t(v) { this.total = (this.total || 0) + v; } }, sx = Object.create(Sx);
function fill(o) { for (var i = 0; i < 400; i++) { if (i == 200) Object.defineProperty(Sx, "t", { set(v) { this.total -= v; }, configurable: true }); o.t = 1; } return o.total; }
eq("setter replaced in a hot loop", fill(sx), 0);
function thrower(o) { var n = 0; try { for (var i = 0; i < 400; i++) { n = i; o.q; } } catch (e) { return "caught at " + n; } return "none"; }
var c = 0, Tq = { get q() { if (++c == 350) throw new Error("x"); return 1; } };
eq("getter throws in a hot loop", thrower(Object.create(Tq)), "caught at 349");
"#);
}

#[test]
fn arguments_objects_and_typed_arrays_as_receivers() {
    ok(r#"
function count() { return arguments.length; }
function sloppy(a, b) { arguments.length = 7; a = "changed"; return arguments.length + ":" + arguments[0] + ":" + len(arguments); }
function strict(a, b) { "use strict"; a = "changed"; return len(arguments) + ":" + arguments[0]; }
function tagged() { arguments.tag = "t"; arguments.x = 1; return getx(arguments) + arguments.tag; }
for (var i = 0; i < 60; i++) {
  eq("count", count(1, 2, 3), 3); eq("count 0", count(), 0);
  eq("sloppy", sloppy(1, 2), "7:changed:7"); eq("strict", strict(1, 2), "2:1");
  eq("expando", tagged(5), "1t");
}
function callee() { return arguments.callee === callee; }
for (var i = 0; i < 40; i++) eq("callee", callee(), true);
eq("strict callee", thrown(function () { "use strict"; return arguments.callee; }), "TypeError");
var ta = new Uint8Array([1, 2, 3]), fa = new Float64Array(2);
function nan(o) { return o.NaN; }
function frac(o) { return o["1.5"]; }
function inf(o) { return o.Infinity; }
function setnan(o, v) { o.NaN = v; }
for (var i = 0; i < 60; i++) {
  eq("typed length", len(ta), 3); eq("other typed length", len(fa), 2);
  eq("typed missing", miss(ta), undefined); eq("typed NaN", nan(ta), undefined);
  eq("typed 1.5", frac(ta), undefined); eq("typed Infinity", inf(ta), undefined);
  setx(ta, i); eq("typed expando", getx(ta), i);
  setnan(ta, 1); eq("numeric string keys are never properties", Object.keys(ta).join(), "0,1,2,x");
}
Object.prototype.NaN = "inherited";
eq("canonical numeric keys do not reach the prototype", nan(ta), undefined);
eq("ordinary objects do", nan({}), "inherited");
delete Object.prototype.NaN;
eq("typed array in the chain: length needs a typed array", thrown(function () { len(Object.create(ta)); }), "TypeError");
var sub = Object.create(ta); sub.own = 1;
for (var i = 0; i < 40; i++) { eq("through a typed array: expando", getx(sub), 59); eq("through a typed array: NaN", nan(sub), undefined); }
ta.x = "new"; eq("typed expando written", getx(sub), "new");
var big = new Uint8Array(8);
for (var i = 0; i < 40; i++) eq("byteLength", big.byteLength + big.byteOffset, 8);
"#);
}

#[test]
fn primitive_receivers() {
    ok(r#"
function up(o) { return o.toUpperCase; }
function nan(o) { return o.NaN; }
var prims = ["str", 5, true, "other"];
for (var n = 0; n < 40; n++) for (var i = 0; i < prims.length; i++) {
  eq("missing on a primitive", miss(prims[i]), undefined); eq("x on a primitive", getx(prims[i]), undefined);
  eq("method", typeof up(prims[i]), i == 0 || i == 3 ? "function" : "undefined");
  eq("length", len(prims[i]), i == 0 ? 3 : i == 3 ? 5 : undefined);
}
String.prototype.nope = "s";
eq("appears on String.prototype", miss("str"), "s"); eq("not for numbers", miss(5), undefined);
delete String.prototype.nope;
Object.prototype.nope = "o";
for (var i = 0; i < prims.length; i++) eq("appears on Object.prototype", miss(prims[i]), "o");
delete Object.prototype.nope;
for (var i = 0; i < prims.length; i++) eq("gone", miss(prims[i]), undefined);
Object.defineProperty(Number.prototype, "x", { get() { "use strict"; return typeof this; }, configurable: true });
for (var i = 0; i < 3; i++) { eq("getter on Number.prototype", getx(5), "number"); eq("strings unaffected", getx("s"), undefined); }
delete Number.prototype.x; eq("getter gone", getx(5), undefined);
// The chain of a primitive's prototype is extended and cut.
var extra = { x: "extra" }, saved = Object.getPrototypeOf(Boolean.prototype);
Object.setPrototypeOf(Boolean.prototype, extra);
for (var i = 0; i < 3; i++) { eq("longer chain", getx(true), "extra"); eq("still missing", miss(true), undefined); }
Object.setPrototypeOf(Boolean.prototype, null);
for (var i = 0; i < 3; i++) { eq("cut chain", getx(false), undefined); eq("cut chain method", typeof true.toString, "function"); }
Object.setPrototypeOf(Boolean.prototype, saved);
// A typed array in a primitive's chain answers canonical numeric keys itself.
Object.prototype.NaN = "inherited";
for (var i = 0; i < 40; i++) eq("numeric string key", nan(7), "inherited");
Object.setPrototypeOf(Number.prototype, new Uint8Array(1));
for (var i = 0; i < 3; i++) eq("typed array in the chain", nan(7), undefined);
Object.setPrototypeOf(Number.prototype, Object.prototype); delete Object.prototype.NaN;
// Index-like names never use the named caches.
function zero(o) { return o["0"]; }
for (var i = 0; i < 40; i++) { eq("string index", zero("ab"), "a"); eq("number index", zero(5), undefined); }
Number.prototype[0] = "zero"; eq("element on Number.prototype", zero(5), "zero"); delete Number.prototype[0];
"#);
}

#[test]
fn primitive_receivers_with_dictionary_mode_prototypes() {
    ok(r#"
function inc(o) { return o.includes; }
function ts(o) { return o.toString; }
function poly(o) { return o.poly; }
function use(o) { return o.includes("b") ? o.charCodeAt(0) : o.toString().length; }
// What pages do: methods of String.prototype redefined and deleted, which
// leaves it in dictionary mode.
var realIncludes = String.prototype.includes;
String.prototype.includes = realIncludes;
String.prototype.gone = 1; delete String.prototype.gone;
Number.prototype.gone = 1; delete Number.prototype.gone;
for (var i = 0; i < 60; i++) {
  eq("method", inc("abc"), realIncludes); eq("number has none", inc(5), undefined);
  eq("toString of a string", ts("s"), String.prototype.toString);
  eq("toString of a number", ts(5), Number.prototype.toString);
  eq("toString of a boolean", ts(true), Boolean.prototype.toString);
  eq("missing", miss("abc"), undefined); eq("missing on a number", miss(7), undefined);
  eq("used", use(i & 1 ? "abc" : "xyz"), i & 1 ? 97 : 3);
}
// The value is read from the holder at every hit.
var mine = function () { return true; };
String.prototype.includes = mine;
for (var i = 0; i < 3; i++) { eq("replaced", inc("abc"), mine); eq("replaced, used", use("xyz"), 120); }
// Deleted: the lookup goes on to Object.prototype.
delete String.prototype.includes;
for (var i = 0; i < 3; i++) eq("deleted", inc("abc"), undefined);
Object.prototype.includes = "object's";
for (var i = 0; i < 3; i++) { eq("found further up", inc("abc"), "object's"); eq("for numbers too", inc(5), "object's"); }
String.prototype.includes = realIncludes;
for (var i = 0; i < 3; i++) { eq("shadowed again", inc("abc"), realIncludes); eq("numbers keep the other", inc(5), "object's"); }
delete Object.prototype.includes;
for (var i = 0; i < 3; i++) eq("gone for numbers", inc(5), undefined);
// A missing property appears on each level, then becomes an accessor.
String.prototype.nope = "s";
for (var i = 0; i < 3; i++) { eq("appears", miss("abc"), "s"); eq("not for numbers", miss(7), undefined); }
delete String.prototype.nope;
Object.prototype.nope = "o";
for (var i = 0; i < 3; i++) { eq("on Object.prototype", miss("abc"), "o"); eq("for numbers", miss(7), "o"); }
delete Object.prototype.nope;
var calls = 0;
Object.defineProperty(String.prototype, "nope", { get() { "use strict"; calls++; return typeof this; }, configurable: true });
for (var i = 0; i < 3; i++) eq("getter", miss("abc"), "string");
eq("getter calls", calls, 3);
Object.defineProperty(String.prototype, "nope", { get() { throw new TypeError("no"); }, configurable: true });
for (var i = 0; i < 3; i++) eq("throwing getter", thrown(function () { return miss("abc"); }), "TypeError");
delete String.prototype.nope;
for (var i = 0; i < 3; i++) eq("getter gone", miss("abc"), undefined);
// The prototype's own prototype is replaced, cut and restored.
var extra = { poly: "extra" };
for (var i = 0; i < 40; i++) eq("warm", poly("abc"), undefined);
Object.setPrototypeOf(String.prototype, extra);
for (var i = 0; i < 3; i++) { eq("longer chain", poly("abc"), "extra"); eq("method survives", inc("abc"), realIncludes); }
extra.poly = "changed"; eq("value written", poly("abc"), "changed");
delete extra.poly; eq("deleted from the new level", poly("abc"), undefined);
Object.setPrototypeOf(String.prototype, null);
for (var i = 0; i < 3; i++) { eq("cut chain", poly("abc"), undefined); eq("cut chain, method", inc("abc"), realIncludes); }
Object.setPrototypeOf(String.prototype, Object.prototype);
// A proxy in the chain answers every key itself.
var seen = [];
Object.setPrototypeOf(Number.prototype, new Proxy({}, { get(t, k) { seen.push(k); return "trap"; } }));
for (var i = 0; i < 3; i++) eq("proxy in the chain", miss(7), "trap");
eq("trap calls", seen.join(), "nope,nope,nope");
eq("own methods come first", ts(5), Number.prototype.toString);
Object.setPrototypeOf(Number.prototype, Object.prototype);
for (var i = 0; i < 3; i++) eq("proxy gone", miss(7), undefined);
// Frozen prototypes still answer, and a dictionary-mode Object.prototype too.
Object.freeze(String.prototype);
for (var i = 0; i < 3; i++) { eq("frozen", inc("abc"), realIncludes); eq("frozen, missing", miss("abc"), undefined); }
Object.prototype.gone = 1; delete Object.prototype.gone;
for (var i = 0; i < 40; i++) { eq("all dictionaries", ts(true), Boolean.prototype.toString); eq("all dictionaries, missing", miss(true), undefined); }
Object.prototype.nope = 3;
for (var i = 0; i < 3; i++) { eq("added to a dictionary", miss(true), 3); eq("strings too", miss("abc"), 3); }
delete Object.prototype.nope;
for (var i = 0; i < 3; i++) eq("removed from a dictionary", miss(true), undefined);
"#);
}

#[test]
fn keyed_loads_of_string_units_sparse_elements_and_arguments() {
    ok(r#"
function at(o, i) { return o[i]; }
function args() { return arguments; }
function sloppy(a, b) { return arguments; }
// Units of primitive strings, inside and outside them.
var s = "ab\u00e9\u4e2d\ud83d\ude00", long = "x".repeat(40) + "yz";
for (var n = 0; n < 60; n++) {
  eq("unit 0", at(s, 0), "a"); eq("unit 2", at(s, 2), "\u00e9"); eq("unit 3", at(s, 3), "\u4e2d");
  eq("half of a pair", at(s, 4), "\ud83d"); eq("past the end", at(s, 6), undefined);
  eq("negative", at(s, -1), undefined); eq("fraction", at(s, 0.5), undefined);
  eq("string index", at(s, "1"), "b"); eq("rope", at(long + n, 41), "z"); eq("length", at(s, "length"), 6);
}
String.prototype[6] = "inherited"; String.prototype[-1] = "minus";
for (var n = 0; n < 3; n++) { eq("past the end, inherited", at(s, 6), "inherited"); eq("inside still own", at(s, 5), "\ude00"); eq("negative, inherited", at(s, -1), "minus"); }
delete String.prototype[6]; delete String.prototype[-1];
Object.defineProperty(String.prototype, 7, { get() { "use strict"; return typeof this; }, configurable: true });
for (var n = 0; n < 3; n++) eq("getter past the end", at(s, 7), "string");
delete String.prototype[7];
eq("gone", at(s, 7), undefined);
// Sparse arrays and objects: values, holes, accessors, inherited elements.
var sp = []; sp[5] = "five"; sp[100000] = "far";
var hits = 0;
Object.defineProperty(sp, 7, { get() { hits++; return "got"; }, configurable: true });
var ob = { 3: "three" }; Object.defineProperty(ob, 4, { value: "four", enumerable: false });
for (var n = 0; n < 60; n++) {
  eq("sparse value", at(sp, 5), "five"); eq("sparse far", at(sp, 100000), "far");
  eq("sparse hole", at(sp, 6), undefined); eq("sparse past", at(sp, 200000), undefined);
  eq("sparse getter", at(sp, 7), "got"); eq("object element", at(ob, 3), "three"); eq("hidden element", at(ob, 4), "four");
  eq("object hole", at(ob, 9), undefined);
}
eq("getter calls", hits, 60);
Array.prototype[6] = "proto";
for (var n = 0; n < 3; n++) { eq("hole, inherited", at(sp, 6), "proto"); eq("value still own", at(sp, 5), "five"); }
delete Array.prototype[6];
Object.prototype[9] = "object's";
for (var n = 0; n < 3; n++) { eq("object hole, inherited", at(ob, 9), "object's"); eq("array hole, inherited", at(sp, 9), "object's"); }
delete Object.prototype[9];
delete sp[5];
for (var n = 0; n < 3; n++) eq("deleted", at(sp, 5), undefined);
Object.freeze(sp);
for (var n = 0; n < 3; n++) eq("frozen", at(sp, 100000), "far");
var seen = 0, viaProxy = []; viaProxy[50000] = 1;
Object.setPrototypeOf(viaProxy, new Proxy([], { get(t, k) { seen++; return "trap"; } }));
for (var n = 0; n < 3; n++) { eq("proxy prototype", at(viaProxy, 3), "trap"); eq("own before the proxy", at(viaProxy, 50000), 1); }
eq("trap calls", seen, 3);
// Arguments objects that escaped: strict (unmapped) and sloppy (mapped).
var u = (function () { "use strict"; return args(10, 20, 30); })(), m = sloppy(1, 2, 3);
for (var n = 0; n < 60; n++) {
  eq("arguments 0", at(u, 0), 10); eq("arguments 2", at(u, 2), 30); eq("arguments past", at(u, 3), undefined);
  eq("mapped 0", at(m, 0), 1); eq("unmapped extra", at(m, 2), 3); eq("mapped past", at(m, 5), undefined);
}
u[1] = "written"; delete u[2]; Object.prototype[2] = "inherited";
for (var n = 0; n < 3; n++) { eq("arguments written", at(u, 1), "written"); eq("arguments deleted, inherited", at(u, 2), "inherited"); }
delete Object.prototype[2];
Object.defineProperty(u, 0, { get() { return "getter"; } });
for (var n = 0; n < 3; n++) eq("arguments getter", at(u, 0), "getter");
"#);
}

#[test]
fn in_operator_by_plain_lookups() {
    ok(r#"
function has(k, o) { return k in o; }
function P() {} P.prototype.inherited = 1; P.prototype[7] = "seven";
var o = new P(); o.own = undefined; o[3] = 0;
var a = [1, , 3]; a.named = 1;
var d = dict(5), sp = []; sp[90000] = 1;
for (var n = 0; n < 60; n++) {
  eq("own", has("own", o), true); eq("inherited", has("inherited", o), true); eq("absent", has("nope", o), false);
  eq("index", has(3, o), true); eq("index string", has("3", o), true); eq("inherited index", has(7, o), true);
  eq("absent index", has(4, o), false); eq("from Object.prototype", has("toString", o), true);
  eq("array element", has(0, a), true); eq("array hole", has(1, a), false); eq("array past", has(3, a), false);
  eq("array named", has("named", a), true); eq("array length", has("length", a), true); eq("array method", has("push", a), true);
  eq("dictionary", has("k2", d), true); eq("dictionary deleted", has("gone", d), false);
  eq("sparse", has(90000, sp), true); eq("sparse hole", has(5, sp), false);
  eq("negative zero", has(-0, a), true); eq("fraction", has(0.5, a), false); eq("negative", has(-1, a), false);
  eq("function own", has("prototype", P), true); eq("function name", has("name", P), true);
  eq("string object", has(1, new String("ab")), true); eq("typed array", has(1, new Uint8Array(2)), true);
  eq("typed array past", has(2, new Uint8Array(2)), false); eq("map", has("size", new Map()), true);
}
// The answers follow every change.
delete o.own; delete P.prototype.inherited; o.nope = 1; delete o[3]; a[1] = 0; a.length = 2; delete d.k2; d.gone = 1;
for (var n = 0; n < 3; n++) {
  eq("own deleted", has("own", o), false); eq("inherited deleted", has("inherited", o), false); eq("added", has("nope", o), true);
  eq("index deleted", has(3, o), false); eq("hole filled", has(1, a), true); eq("truncated", has(2, a), false);
  eq("dictionary delete", has("k2", d), false); eq("dictionary add", has("gone", d), true);
}
Object.prototype.late = 1; Object.prototype[4] = 1;
for (var n = 0; n < 3; n++) { eq("late on Object.prototype", has("late", o), true); eq("late index", has(4, a), true); }
delete Object.prototype.late; delete Object.prototype[4];
Object.freeze(o);
for (var n = 0; n < 3; n++) eq("frozen", has("nope", o), true);
// A proxy on the way answers for itself; a getter is not called.
var asked = [];
Object.setPrototypeOf(P.prototype, new Proxy({}, { has(t, k) { asked.push(String(k)); return k === "viaTrap"; } }));
for (var n = 0; n < 3; n++) { eq("trap true", has("viaTrap", o), true); eq("trap false", has("other", o), false); eq("own before the trap", has("nope", o), true); }
eq("trap calls", asked.join(), "viaTrap,other,viaTrap,other,viaTrap,other");
var got = 0, g = {}; Object.defineProperty(g, "x", { get() { got++; return 1; } });
for (var n = 0; n < 3; n++) eq("accessor", has("x", g), true);
eq("getter not called", got, 0);
// Errors stay the VM's.
eq("primitive on the right", thrown(function () { return has("a", "abc"); }), "TypeError");
eq("null on the right", thrown(function () { return has("a", null); }), "TypeError");
var order = [];
eq("key converted once", has({ toString() { order.push("key"); return "nope"; } }, o), true);
eq("conversions", order.join(), "key");
eq("symbol", has(Symbol.iterator, a), true);
"#);
}

#[test]
fn iteration_results_that_are_not_objects() {
    ok(r#"
function drain(it) { var out = []; for (var v of it) out.push(v); return out.join(); }
function* gen(n) { for (var i = 0; i < n; i++) yield i; }
function fake(results) { var i = 0; return { [Symbol.iterator]() { return { next() { return results[i++]; } }; } }; }
for (var n = 0; n < 60; n++) {
  eq("generator", drain(gen(3)), "0,1,2");
  eq("hand-made", drain(fake([{ value: 1, done: false }, { value: 2 }, { done: true }])), "1,2");
  eq("function result", drain(fake([Object.assign(function () {}, { value: "f" }), { done: 1 }])), "f");
}
var bad = [undefined, null, 1, "s", true, Symbol()];
for (var i = 0; i < bad.length; i++)
  eq("not an object " + i, thrown(function () { return drain(fake([{ value: 1 }, bad[i]])); }), "TypeError");
eq("still fine", drain(gen(2)), "0,1");
"#);
}

#[test]
fn array_length_stores() {
    ok(r#"
function setLen(o, n) { o.length = n; return o.length; }
function setLenStrict(o, n) { "use strict"; o.length = n; return o.length; }
var a = [1, 2, 3, 4, 5];
for (var n = 0; n < 60; n++) {
  a = [1, 2, 3, 4, 5];
  eq("truncate", setLen(a, 2), 2); eq("element gone", a[2], undefined); eq("kept", a[1], 2); eq("not own", 2 in a, false);
  eq("grow", setLen(a, 10), 10); eq("hole", a[5], undefined); eq("join", a.join(), "1,2,,,,,,,,");
  eq("zero", setLenStrict(a, 0), 0); eq("empty", a.join(), ""); a.push(7); eq("push after", a[0], 7);
}
// Values that need converting, and those that are not lengths.
eq("string", setLen(a, "3"), 3); eq("object", setLen(a, { valueOf() { return 1; } }), 1);
eq("true", setLen(a, true), 1); eq("null", setLen(a, null), 0);
eq("fraction", thrown(function () { setLen(a, 1.5); }), "other RangeError: Invalid array length");
eq("negative", thrown(function () { setLen(a, -1); }), "other RangeError: Invalid array length");
eq("too large", thrown(function () { setLen(a, 4294967296); }), "other RangeError: Invalid array length");
eq("largest", setLen(a, 4294967295), 4294967295); eq("back", setLen(a, 0), 0);
// Other receivers at the same site.
var plain = { length: 1 }; eq("plain object", setLen(plain, 5), 5); eq("plain kept", plain.length, 5);
var seen = []; var acc = { set length(v) { seen.push(v); }, get length() { return "g"; } };
eq("setter", setLen(acc, 4), "g"); eq("setter got", seen.join(), "4");
eq("typed array ignores it", setLen(new Uint8Array(3), 1), 3);
eq("array again", setLen(a, 2), 2);
// Arrays that refuse.
var frozen = Object.freeze([1, 2, 3]);
for (var n = 0; n < 3; n++) { eq("frozen", setLen(frozen, 0), 3); eq("frozen strict", thrown(function () { setLenStrict(frozen, 0); }), "TypeError"); }
var ro = [1, 2, 3]; Object.defineProperty(ro, "length", { writable: false });
for (var n = 0; n < 3; n++) { eq("read-only length", setLen(ro, 1), 3); eq("read-only strict", thrown(function () { setLenStrict(ro, 5); }), "TypeError"); }
var pinned = [1, 2, 3, 4]; Object.defineProperty(pinned, 1, { value: "stay", configurable: false });
for (var n = 0; n < 3; n++) eq("stops at a non-configurable element", setLen(pinned, 0), 2);
eq("strict stops and throws", thrown(function () { setLenStrict(pinned, 0); }), "TypeError");
var sparse = []; sparse[70000] = 1; sparse[3] = 2;
for (var n = 0; n < 3; n++) { eq("sparse", setLen(sparse, 10), 10); eq("sparse kept", sparse[3], 2); eq("sparse cut", sparse[70000], undefined); }
var sub = new (class extends Array {})(); sub.push(1, 2, 3);
for (var n = 0; n < 3; n++) eq("subclass", setLen(sub, 1), 1);
var viaProxy = new Proxy([1, 2, 3], {});
for (var n = 0; n < 3; n++) eq("proxy", setLen(viaProxy, 1), 1);
"#);
}

#[test]
fn array_iteration_follows_changes_to_its_methods() {
    ok(r#"
function sum(a) { var t = 0; for (var v of a) t += v; return t; }
function spread(a) { return [...a].join(); }
function first(a) { var [x, y] = a; return x + "/" + y; }
var a = [1, 2, 3];
for (var n = 0; n < 60; n++) { eq("for-of", sum(a), 6); eq("spread", spread(a), "1,2,3"); eq("destructuring", first(a), "1/2"); }
// Unrelated properties on the prototypes change their layouts, not the answer.
Array.prototype.extra = 1; delete Array.prototype.extra;
for (var n = 0; n < 3; n++) eq("after an unrelated change", sum(a), 6);
var AIP = Object.getPrototypeOf([][Symbol.iterator]());
AIP.extra = 1;
for (var n = 0; n < 3; n++) eq("after an unrelated change of the iterator prototype", spread(a), "1,2,3");
delete AIP.extra;
// A replaced `next`.
var realNext = AIP.next, calls = 0;
AIP.next = function () { calls++; return realNext.call(this); };
for (var n = 0; n < 3; n++) { eq("patched next", sum(a), 6); eq("patched next, spread", spread(a), "1,2,3"); }
eq("patched next was called", calls, 3 * 8);
AIP.next = realNext;
for (var n = 0; n < 3; n++) eq("restored next", sum(a), 6);
// A replaced `@@iterator`, as a value and as a getter.
var realIter = Array.prototype[Symbol.iterator];
Array.prototype[Symbol.iterator] = function* () { yield 10; yield 20; };
for (var n = 0; n < 3; n++) { eq("patched iterator", sum(a), 30); eq("patched iterator, destructuring", first(a), "10/20"); }
Array.prototype[Symbol.iterator] = realIter;
for (var n = 0; n < 3; n++) eq("restored iterator", sum(a), 6);
var gets = 0;
Object.defineProperty(Array.prototype, Symbol.iterator, { get() { gets++; return realIter; }, configurable: true });
for (var n = 0; n < 3; n++) eq("getter", sum(a), 6);
eq("getter was called", gets, 3);
Object.defineProperty(Array.prototype, Symbol.iterator, { value: realIter, writable: true, configurable: true });
for (var n = 0; n < 3; n++) eq("data again", sum(a), 6);
// An own `@@iterator`, another prototype, a subclass.
var own = [1, 2]; own[Symbol.iterator] = function* () { yield 5; };
var other = [1, 2]; Object.setPrototypeOf(other, { [Symbol.iterator]: function* () { yield 7; } });
class Sub extends Array { *[Symbol.iterator]() { yield 9; } }
for (var n = 0; n < 3; n++) { eq("own", sum(own), 5); eq("other prototype", sum(other), 7); eq("subclass", sum(Sub.of(1, 2)), 9); eq("plain still", sum(a), 6); }
delete Array.prototype[Symbol.iterator];
for (var n = 0; n < 3; n++) eq("deleted", thrown(function () { return sum(a); }), "TypeError");
Array.prototype[Symbol.iterator] = realIter;
eq("back", sum(a), 6);
"#);
}

#[test]
fn keyed_access_with_string_keys() {
    ok(r#"
function get(o, k) { return o[k]; }
function set(o, k, v) { o[k] = v; }
var base = { inherited: "base", get acc() { return "getter:" + this.own; } };
var o = Object.create(base); o.own = 1; o["with space"] = 2;
var keys = ["own", "inherited", "acc", "with space", "nope", "toString", "length", "0", "1.5", "NaN", "__proto__"];
var want = [1, "base", "getter:1", 2, undefined, Object.prototype.toString, undefined, undefined, undefined, undefined, base];
for (var n = 0; n < 30; n++) for (var i = 0; i < keys.length; i++) eq("key " + keys[i], get(o, keys[i]), want[i]);
// Built at run time (other string objects with the same text).
for (var i = 0; i < 30; i++) { eq("concatenated", get(o, "inher" + "ited".slice(0)), "base"); eq("from a number", get(o, String(i)), undefined); }
o[5] = "five"; eq("index-like string reaches the element", get(o, "5"), "five"); eq("and the number", get(o, 5), "five");
// Receivers and chains the fast path must leave alone.
function F() {} F.own = 1;
var arr = [1, 2, 3], ta = new Uint8Array(2), str = new String("ab"), args = (function () { return arguments; })(7, 8);
var px = new Proxy({ own: "p" }, { get(t, k) { return k === "own" ? "trapped" : undefined; } });
for (var i = 0; i < 30; i++) {
  eq("function own", get(F, "own"), 1); eq("function prototype", typeof get(F, "prototype"), "object");
  eq("function name", get(F, "name"), "F"); eq("function caller", get(F, "caller"), null);
  eq("array length", get(arr, "length"), 3); eq("array method", get(arr, "push"), Array.prototype.push);
  eq("typed array length", get(ta, "length"), 2); eq("typed array NaN", get(ta, "NaN"), undefined);
  eq("string object length", get(str, "length"), 2); eq("string object index", get(str, "1"), "b");
  eq("arguments length", get(args, "length"), 2); eq("arguments index", get(args, "1"), 8);
  eq("proxy", get(px, "own"), "trapped"); eq("through a proxy", get(Object.create(px), "own"), "trapped");
  eq("through a function", get(Object.create(F), "own"), 1); eq("primitive", get("abc", "length"), 3);
}
// The world changes between accesses: there is nothing to invalidate.
base.inherited = "changed"; eq("value changed", get(o, "inherited"), "changed");
o.inherited = "shadow"; eq("shadowed", get(o, "inherited"), "shadow");
delete o.inherited; eq("unshadowed", get(o, "inherited"), "changed");
Object.defineProperty(base, "acc", { value: "data", configurable: true }); eq("accessor to data", get(o, "acc"), "data");
Object.setPrototypeOf(o, { inherited: "other" }); eq("prototype replaced", get(o, "inherited"), "other");
Object.setPrototypeOf(o, null); eq("no prototype", get(o, "inherited"), undefined); eq("own stays", get(o, "own"), 1);
var thrower = { get boom() { throw new TypeError("boom"); } };
eq("getter throws", thrown(function () { get(Object.create(thrower), "boom"); }), "TypeError");
eq("nullish receiver", thrown(function () { get(null, "x"); }), "TypeError");
// Stores with string keys keep their semantics.
var m = {};
for (var i = 0; i < 80; i++) { set(m, "k" + i, i); eq("map store", get(m, "k" + i), i); }
eq("map size", Object.keys(m).length, 80);
var ro = Object.freeze({ a: 1 }); set(ro, "a", 2); eq("frozen", get(ro, "a"), 1);
var seen; var st = Object.create({ set s(v) { seen = v; } }); set(st, "s", 9); eq("setter", seen, 9); eq("no own", Object.keys(st).length, 0);
"#);
}

#[test]
fn object_literal_and_class_field_definitions() {
    // `DefineNamed` sites (literals, class fields) cache the transition
    // and compiled code adds the property through a fast helper: it must
    // step aside for objects that are not fresh ordinary objects of the
    // cached shape (a base constructor returning something else).
    ok(r#"
function lit(i) { return { a: i, b: i + 1, c: "s" + i, d: null, e: i, f: i, g: i, h: [i] }; }
var frozen = Object.freeze({ z: 1 });
var ret = null;
function Base() { if (ret) return ret; }
class D extends Base { x = 1; y = 2; }
for (var i = 0; i < 300; i++) {
  var o = lit(i);
  eq("lit a", o.a, i); eq("lit c", o.c, "s" + i); eq("lit h", o.h[0], i);
  eq("lit keys", Object.keys(o).join(), "a,b,c,d,e,f,g,h");
  var d = new D(); eq("field x", d.x, 1); eq("field y", d.y, 2);
}
ret = frozen; eq("frozen base", thrown(function () { new D(); }), "TypeError");
ret = new Proxy({}, {}); var p = new D(); eq("proxy base", p.x + p.y, 3);
ret = [7]; var a = new D(); eq("array base", a.x + a.y + a[0] + a.length, 11);
ret = function () {}; var f = new D(); eq("function base", f.y, 2);
ret = Object.defineProperty({}, "x", { value: 0, writable: false, configurable: true });
var r2 = new D(); eq("redefined", r2.x, 1);
ret = null; eq("fresh again", new D().y, 2);
"#);
}

#[test]
fn for_in_and_assign_follow_shape_changes() {
    // for-in and `Object.assign` read keys from the shape's enum cache:
    // deleting, adding or hiding properties during the walk, and
    // prototypes with enumerable properties, must give the generic order.
    ok(r#"
function keysOf(o) { var r = []; for (var k in o) r.push(k); return r.join(); }
for (var i = 0; i < 200; i++) {
  var o = { a: 1, b: 2, c: 3 };
  eq("plain", keysOf(o), "a,b,c");
  var seen = []; for (var k in o) { seen.push(k); if (k === "a") delete o.b; }
  eq("deleted", seen.join(), "a,c");
  var h = { a: 1, b: 2, c: 3 }; seen = [];
  for (var k in h) { seen.push(k); if (k === "a") Object.defineProperty(h, "c", { enumerable: false }); }
  eq("hidden", seen.join(), "a,b");
  var g = { x: 1 }; g[2] = 0; g[0] = 0; seen = [];
  for (var k in g) { seen.push(k); delete g[2]; }
  eq("indices", seen.join(), "0,x");
  var c = Object.create({ p: 1, x: 2 }); c.x = 3; c.y = 4;
  eq("proto", keysOf(c), "x,y,p");
  var s = { u: 1, get v() { delete this.w; return 2; }, w: 3, z: 4 };
  eq("assign getter", JSON.stringify(Object.assign({}, s)), '{"u":1,"v":2,"z":4}');
  var t = Object.create({ set b(v) { this.bb = v; } });
  eq("assign setter", JSON.stringify(Object.assign(t, { a: 1, b: 2 })), '{"a":1,"bb":2}');
  var ro = Object.create(Object.freeze({ k: 1 }));
  eq("assign read-only", thrown(function () { Object.assign(ro, { k: 2 }); }), "TypeError");
  var src = { k1: 10 }; Object.defineProperty(src, "k2", { value: 20, enumerable: false, configurable: true });
  var tg = { set k1(v) { Object.defineProperty(src, "k2", { value: 20, enumerable: true }); } };
  Object.assign(tg, src); eq("assign made enumerable", tg.k2, 20);
  var src2 = { k1: 10 }; Object.defineProperty(src2, "k2", { value: 20, enumerable: false, configurable: true });
  eq("assign skips hidden", Object.assign({}, src2).k2, undefined);
  var sym = Symbol("q"); var sy = { a: 1 }; sy[sym] = 2;
  eq("assign symbol", Object.assign({}, sy)[sym], 2);
  eq("keys", Object.keys({ m: 1, n: 2 }).join(), "m,n");
  var key = "fresh" + (i % 3); var n = {}; n[key] = i; eq("keyed add", n[key], i);
  var wp = Object.create({ w: 1 }); wp.w = 5; eq("shadowing add", Object.keys(wp).join() + wp.w, "w5");
}
"#);
}

#[test]
fn keyed_set_writes_and_adds_with_one_lookup() {
    // `[[Set]]` through computed keys and `Object.assign` writes an own
    // writable data property in place and adds a missing one directly;
    // everything else (read-only, accessors, setters and read-only
    // properties on the prototype chain, non-extensible receivers,
    // dictionary mode, frozen and sparse elements) keeps the full
    // semantics.
    ok(r#"
function put(o, k, v) { o[k] = v; return o; }
function sput(o, k, v) { "use strict"; o[k] = v; return o; }
var keys = ["a", "bb", "cc", "d" + "d", "e"];
for (var i = 0; i < 200; i++) {
  var o = {};
  for (var j = 0; j < keys.length; j++) put(o, keys[j], j);
  eq("added in order", Object.keys(o).join(), "a,bb,cc,dd,e");
  for (var j = 0; j < keys.length; j++) put(o, keys[j], j * 10);
  eq("written", JSON.stringify(o), '{"a":0,"bb":10,"cc":20,"dd":30,"e":40}');
  var big = {}; for (var j = 0; j < 20; j++) put(big, "p" + j, j);
  put(big, "p" + (i % 20), -1); eq("big write", big["p" + (i % 20)], -1);
  eq("big keys", Object.keys(big).length, 20);
  var ro = Object.defineProperty({}, "a", { value: 1, writable: false, enumerable: true });
  put(ro, "a", 2); eq("read-only sloppy", ro.a, 1);
  eq("read-only strict", thrown(function () { sput(ro, "a", 2); }), "TypeError");
  var acc = { get a() { return 7; }, set bb(v) { this.got = v; } };
  put(acc, "a", 1); eq("getter only", acc.a, 7);
  put(acc, "bb", 5); eq("own setter", acc.got, 5);
  var ps = Object.create({ set a(v) { this.viaProto = v; } });
  put(ps, "a", 3); eq("proto setter", ps.viaProto + "," + Object.keys(ps).join(), "3,viaProto");
  var pro = Object.create(Object.freeze({ a: 1 }));
  put(pro, "a", 2); eq("proto read-only", pro.a + "," + Object.keys(pro).length, "1,0");
  var pw = Object.create({ a: 1 }); put(pw, "a", 2);
  eq("proto writable shadows", pw.a + "," + Object.getPrototypeOf(pw).a, "2,1");
  var ne = Object.preventExtensions({ a: 1 });
  put(ne, "a", 2); put(ne, "bb", 3); eq("non-extensible", JSON.stringify(ne), '{"a":2}');
  eq("non-extensible strict", thrown(function () { sput(ne, "bb", 3); }), "TypeError");
  var d = dict(30); put(d, "k3", "w"); put(d, "fresh", "n");
  eq("dict", d.k3 + d.fresh, "wn");
  Object.defineProperty(d, "k4", { writable: false }); put(d, "k4", 0); eq("dict read-only", d.k4, 4);
  var arr = [1, 2, 3]; put(arr, 1, 9); put(arr, 5, 6);
  eq("array", arr.join() + "|" + arr.length, "1,9,3,,,6|6");
  var fz = Object.freeze([1, 2]); put(fz, 0, 5); eq("frozen elements", fz[0], 1);
  var sp = {}; Object.defineProperty(sp, 3, { value: 1, writable: false, configurable: true });
  put(sp, 3, 2); put(sp, 4, 2); eq("sparse", sp[3] + "," + sp[4], "1,2");
  var gs = {}; Object.defineProperty(gs, 0, { get() { return 8; }, configurable: true }); put(gs, 0, 1);
  eq("indexed getter", gs[0], 8);
  var ix = { 0: "z" }; put(ix, "0", "y"); put(ix, 1, "x"); eq("indices", ix[0] + ix[1], "yx");
  var tgt = Object.assign({}, { a: 1, bb: 2 }, { a: 3, cc: 4 });
  eq("assign", JSON.stringify(tgt), '{"a":3,"bb":2,"cc":4}');
  var pp = {}; put(pp, "__proto__", { q: 1 }); eq("__proto__ setter", pp.q + "," + Object.keys(pp).length, "1,0");
  function F() {} put(F, "prototype", { r: 1 }); eq("function prototype", new F().r, 1);
  var len = [1, 2, 3]; put(len, "length", 1); eq("array length", len.join(), "1");
}
"#);
}

#[test]
fn spread_rest_and_assign_copy_plain_objects() {
    // Object spread, rest and `Object.assign` copy a plain record at once
    // (the target shares the source's shape, or keys are added directly):
    // the result must be what copying key by key gives, in key order
    // (indices, strings, symbols), with getters, non-enumerable and
    // read-only properties, setters on the target's chain, excluded keys,
    // and copies that are changed afterwards.
    ok(r#"
function keys(o) { return Reflect.ownKeys(o).map(String).join(); }
function desc(o, k) { var d = Object.getOwnPropertyDescriptor(o, k); return d ? [d.writable, d.enumerable, d.configurable].join("") : "none"; }
var sym = Symbol("s");
for (var i = 0; i < 200; i++) {
  var src = { a: 1, b: "x" + i, c: null };
  var cp = { ...src };
  eq("spread", JSON.stringify(cp), JSON.stringify(src));
  cp.a = 2; cp.d = 4; eq("copy independent", src.a + "," + keys(src) + "|" + keys(cp), "1,a,b,c|a,b,c,d");
  src.e = 5; eq("source independent", keys(cp), "a,b,c,d");
  var ov = { a: 0, ...src, c: 9 }; eq("override", JSON.stringify(ov), '{"a":1,"b":"x' + i + '","c":9,"e":5}');
  var mixed = { z: 1, [sym]: 2, 2: "two", y: 3, 0: "zero" };
  var mc = { ...mixed }; eq("order", keys(mc), "0,2,z,y,Symbol(s)"); eq("symbol copied", mc[sym], 2);
  var ma = Object.assign({}, mixed); eq("assign order", keys(ma), "0,2,z,y,Symbol(s)");
  var holes = [1, , 3]; var hc = { ...holes }; eq("holes", keys(hc), "0,2");
  var g = 0; var gs = { p: 1, get q() { g++; return this.p + 1; }, r: 3 };
  var gc = { ...gs }; eq("getter spread", JSON.stringify(gc) + g + desc(gc, "q"), '{"p":1,"q":2,"r":3}1truetruetrue');
  var ga = Object.assign({}, gs); eq("getter assign", JSON.stringify(ga) + g, '{"p":1,"q":2,"r":3}2');
  var hid = Object.defineProperty({ v: 1 }, "h", { value: 2, enumerable: false });
  eq("hidden spread", keys({ ...hid }), "v"); eq("hidden assign", keys(Object.assign({}, hid)), "v");
  var fr = Object.freeze({ f: 1, g: 2 });
  var fc = { ...fr }; eq("frozen source spread", desc(fc, "f") + Object.isFrozen(fc), "truetruetruefalse");
  var fa = Object.assign({}, fr); eq("frozen source assign", desc(fa, "g"), "truetruetrue");
  var ro = Object.defineProperty({ w: 1 }, "x", { value: 2, enumerable: true, writable: false });
  eq("read-only spread", desc({ ...ro }, "x"), "truetruetrue");
  var { a, ...rest } = { a: 1, b: 2, [sym]: 3, 1: 4 };
  eq("rest", a + "|" + keys(rest) + "|" + rest[sym], "1|1,b,Symbol(s)|3");
  var { 1: one, ...rest2 } = [5, 6, 7]; eq("rest of array", one + "|" + keys(rest2), "6|0,2,length".replace(",length", ""));
  var setp = Object.create({ set a(v) { this.seen = v; } });
  Object.assign(setp, { a: 7 }); eq("assign setter on chain", keys(setp) + setp.seen, "seen7");
  var rop = Object.create(Object.freeze({ a: 1 }));
  eq("assign read-only on chain", thrown(function () { Object.assign(rop, { a: 2 }); }), "TypeError");
  var spp = Object.create({ set a(v) { throw new Error("no"); } }); var sp2 = Object.assign(spp, {});
  eq("assign empty source", keys(sp2), "");
  var pj = JSON.parse('{"__proto__": {"q": 1}, "k": 2}');
  var ps = { ...pj }; eq("spread __proto__", keys(ps) + "|" + ps.q, "__proto__,k|undefined");
  var pa = Object.assign({}, pj); eq("assign __proto__", keys(pa) + "|" + pa.q, "k|1");
  var big = {}; for (var j = 0; j < 70; j++) big["k" + j] = j;
  var bc = { ...big }; eq("big spread", Object.keys(bc).length + "," + bc.k69 + "," + bc.k5, "70,69,5");
  var ba = Object.assign({}, big); ba.k0 = -1; eq("big assign", Object.keys(ba).length + "," + ba.k0 + "," + big.k0, "70,-1,0");
  var ne = Object.preventExtensions({});
  eq("assign non-extensible", thrown(function () { Object.assign(ne, { a: 1 }); }), "TypeError");
  var nc = Object.defineProperty({}, "a", { value: 1, configurable: false, enumerable: true });
  eq("assign non-configurable target", thrown(function () { Object.assign(nc, { a: 2 }); }), "TypeError");
  var acc = { get x() { return 1; } };
  eq("assign to getter", thrown(function () { Object.assign(acc, { x: 5 }); }) + acc.x, "TypeError1");
  var nul = Object.create(null); var nn = Object.assign(nul, { a: 1 }); eq("null proto", keys(nn) + nn.a, "a1");
  var arr = Object.assign([], { 0: "a", 1: "b" }); eq("assign into array", arr.length + arr.join(), "2a,b");
  var prox = new Proxy({}, {}); Object.assign(prox, src); eq("assign into proxy", keys(prox), "a,b,c,e");
  var ps2 = { ...new Proxy({ m: 1 }, {}) }; eq("spread proxy", keys(ps2), "m");
  var str = { ..."hi" }; eq("spread string", keys(str), "0,1");
  var e1 = { ...null, ...undefined, ...1 }; eq("spread nullish", keys(e1), "");
}
"#);
}

#[test]
fn keyed_loads_of_numeric_strings_and_fresh_key_arrays() {
    // Keyed loads of canonical numeric strings that are not array indices
    // are plain named lookups on ordinary objects, but typed arrays on the
    // prototype chain answer them; Object.keys returns a new Array every
    // time (the shape's cache stays as it was).
    ok(r#"
function get(o, k) { return o[k]; }
for (var i = 0; i < 200; i++) {
  var o = { "1.5": "a", "-0": "b", "NaN": "c", "Infinity": "d", "01": "e", "4294967295": "f" };
  eq("1.5", get(o, "1.5"), "a"); eq("-0", get(o, "-0"), "b"); eq("NaN", get(o, "NaN"), "c");
  eq("Infinity", get(o, "Infinity"), "d"); eq("01", get(o, "01"), "e"); eq("2^32-1", get(o, "4294967295"), "f");
  var ta = new Uint8Array(4); ta[1] = 7;
  var onTa = Object.create(ta);
  eq("index via proto typed array", get(onTa, "1"), 7);
  eq("1.5 via proto typed array", get(onTa, "1.5"), undefined);
  eq("-0 via proto typed array", get(onTa, "-0"), undefined);
  Object.getPrototypeOf(ta).foo = 1;
  eq("name via proto typed array", get(onTa, "foo"), 1);
  delete Object.getPrototypeOf(ta).foo;
  var withNum = Object.create({ "1.5": "proto" }); eq("1.5 on proto", get(withNum, "1.5"), "proto");
  var arr = [1, 2]; arr["1.5"] = "x"; eq("array named", get(arr, "1.5"), "x"); eq("array index", get(arr, "1"), 2);
  var k = { p: 1, q: 2 }; var a1 = Object.keys(k); a1.push("z"); a1[0] = "w";
  eq("keys fresh", Object.keys(k).join(), "p,q");
  eq("keys distinct", Object.keys(k) !== Object.keys(k), true);
  var ks = Object.keys(k); ks.length = 0; eq("keys after truncation", Object.keys(k).length, 2);
}
"#);
}

#[test]
fn keyed_sites_cache_by_shape_and_key_identity() {
    // `GetKeyed` sites keep own-property resolutions per (receiver guard,
    // key string identity) and a VM-wide table keeps every resolution:
    // many keys and many shapes at one site, keys with equal text but
    // another identity, shapes that change under the site (adds, deletes,
    // redefinitions as accessors, getters that delete or add properties),
    // dictionary-mode receivers, prototype changes, receivers the caches
    // must not answer (proxies, Arrays' `length`, functions), and the
    // table's turnover.
    ok(r#"
function get(o, k) { return o[k]; }
function copy(src) { var r = {}; for (var k in src) if (Object.prototype.hasOwnProperty.call(src, k)) r[k] = src[k]; return r; }
var shapes = [];
for (var s = 0; s < 9; s++) { var o = {}; for (var j = 0; j <= s; j++) o["p" + j] = s * 10 + j; shapes.push(o); }
for (var n = 0; n < 60; n++) {
  for (var s = 0; s < shapes.length; s++) {
    eq("poly p0 " + s, get(shapes[s], "p0"), s * 10);
    eq("poly last " + s, get(shapes[s], "p" + s), s * 10 + s);
    eq("poly missing " + s, get(shapes[s], "p" + (s + 1)), undefined);
  }
  var c = copy(shapes[8]);
  eq("copy", JSON.stringify(c), JSON.stringify(shapes[8]));
}
// Same text, other identity.
var o = { alpha: 1, beta: 2 };
for (var i = 0; i < 50; i++) { eq("built key", get(o, "al" + "pha".slice(0)), 1); eq("const key", get(o, "beta"), 2); }
// Shape changes under a warm site.
var w = { a: 1, b: 2, c: 3 };
for (var i = 0; i < 50; i++) eq("warm a", get(w, "a"), 1);
w.a = 10; eq("written", get(w, "a"), 10);
delete w.a; eq("deleted", get(w, "a"), undefined);
w.a = 11; eq("re-added", get(w, "a"), 11);
var calls = 0;
Object.defineProperty(w, "b", { get() { calls++; delete this.c; return "got"; }, configurable: true });
for (var i = 0; i < 5; i++) eq("own getter", get(w, "b"), "got");
eq("getter ran each time", calls, 5); eq("getter's delete seen", get(w, "c"), undefined);
Object.defineProperty(w, "b", { value: "data", writable: true, configurable: true });
for (var i = 0; i < 5; i++) eq("accessor back to data", get(w, "b"), "data");
var adder = { get g() { this["n" + calls++] = 1; return calls; } };
for (var i = 0; i < 20; i++) eq("getter adds", get(adder, "g"), calls);
// Dictionary-mode receivers (layout versions).
var d = dict(80); d.q = "q";
for (var i = 0; i < 50; i++) { eq("dict own", get(d, "q"), "q"); eq("dict k5", get(d, "k5"), 5); }
delete d.k5; eq("dict deleted", get(d, "k5"), undefined);
d.k5 = "back"; eq("dict re-added", get(d, "k5"), "back");
Object.defineProperty(d, "q", { get() { return "dq"; }, configurable: true }); eq("dict accessor", get(d, "q"), "dq");
// Prototype chain resolutions (the VM-wide table) and their changes.
var proto = { inh: "p" }; var ch = Object.create(proto); ch.own = 1;
for (var i = 0; i < 50; i++) { eq("inherited", get(ch, "inh"), "p"); eq("method", get(ch, "hasOwnProperty"), Object.prototype.hasOwnProperty); }
proto.inh = "p2"; eq("inherited written", get(ch, "inh"), "p2");
ch.inh = "own"; eq("now own", get(ch, "inh"), "own"); delete ch.inh;
Object.setPrototypeOf(ch, { inh: "other" }); eq("proto replaced", get(ch, "inh"), "other");
// Receivers the caches must leave alone.
var arrLike = { length: 7 }; var arr = [1, 2];
for (var i = 0; i < 50; i++) { eq("ordinary length", get(arrLike, "length"), 7); eq("array length", get(arr, "length"), 2); }
arr.push(3); eq("array length grows", get(arr, "length"), 3);
var tgt = { own: "t" }; var px = new Proxy(tgt, { get(t, k) { return k === "own" ? "trap" : t[k]; } });
for (var i = 0; i < 50; i++) { eq("target", get(tgt, "own"), "t"); eq("proxy", get(px, "own"), "trap"); }
function F() {} F.x = 1;
for (var i = 0; i < 50; i++) { eq("function x", get(F, "x"), 1); eq("function prototype", typeof get(F, "prototype"), "object"); }
// Symbols and `with` are not string keyed loads but share the site.
var sym = Symbol("s"); var sy = { [sym]: "sym", s: "str" };
for (var i = 0; i < 30; i++) { eq("symbol", get(sy, sym), "sym"); eq("string", get(sy, "s"), "str"); }
var scope = { v: "with", [Symbol.unscopables]: { hidden: true }, hidden: "h" }; var hidden = "outer";
with (scope) { for (var i = 0; i < 30; i++) { eq("with keyed", get(scope, "v"), "with"); eq("unscopable name", hidden, "outer"); eq("unscopable keyed", get(scope, "hidden"), "h"); } }
// Turnover of the VM-wide table: thousands of (shape, key) pairs.
var many = [];
for (var i = 0; i < 300; i++) { var m = {}; m["u" + i] = i; m["v" + (i % 7)] = -i; many.push(m); }
for (var r = 0; r < 3; r++) for (var i = 0; i < many.length; i++) {
  eq("many u", get(many[i], "u" + i), i); eq("many v", get(many[i], "v" + (i % 7)), -i);
  eq("many miss", get(many[i], "u" + (i + 1)), undefined);
}
"#);
}

#[test]
fn call_and_apply_with_native_targets() {
    // `f.call(...)` / `f.apply(...)` with a built-in `f` call it directly
    // from the caller's registers; `hasOwnProperty` answers from the keyed
    // loads' cache when it knows the receiver's shape and key. Replaced
    // built-ins, throwing ones, ones that call back into JavaScript, many
    // arguments, array-likes that need the generic path, and bound,
    // proxied or `call`-of-`call` targets must behave as before.
    ok(r#"
var hasOwn = Object.prototype.hasOwnProperty, toStr = Object.prototype.toString;
function has(o, k) { return hasOwn.call(o, k); }
function hasVia(o, k) { return Object.prototype.hasOwnProperty.call(o, k); }
function get(o, k) { return o[k]; }
var P = { inh: 1 };
var objs = [];
for (var s = 0; s < 6; s++) { var o = Object.create(P); for (var j = 0; j <= s; j++) o["q" + j] = j; objs.push(o); }
for (var n = 0; n < 40; n++) for (var s = 0; s < objs.length; s++) {
  var o = objs[s];
  for (var k in o) { eq("own " + k, has(o, k), k !== "inh"); eq("value " + k, get(o, k), k === "inh" ? 1 : +k.slice(1)); }
  eq("missing", has(o, "nope"), false); eq("missing again", hasVia(o, "nope"), false);
  eq("inherited", hasVia(o, "inh"), false); eq("toString", has(o, "toString"), false);
}
// Shape changes after warming.
var w = objs[3]; delete w.q1; eq("deleted", has(w, "q1"), false); w.q1 = 5; eq("re-added", has(w, "q1"), true);
w.inh = 2; eq("shadowing", has(w, "inh"), true); delete w.inh; eq("unshadowed", has(w, "inh"), false);
Object.defineProperty(w, "acc", { get() { return 1; }, configurable: true }); eq("accessor", has(w, "acc"), true);
var d = dict(70); d.dk = 1; for (var i = 0; i < 30; i++) { eq("dict own", has(d, "dk"), true); eq("dict missing", has(d, "zz"), false); get(d, "dk"); }
// Receivers that are not ordinary objects.
var arr = [1, 2]; var fn = function () {}; var px = new Proxy({ a: 1 }, { getOwnPropertyDescriptor(t, k) { return k === "b" ? { value: 2, configurable: true } : undefined; } });
for (var i = 0; i < 30; i++) {
  eq("array index", has(arr, 1), true); eq("array length", has(arr, "length"), true); eq("array hole", has(arr, 5), false);
  eq("function prototype", has(fn, "prototype"), true); eq("function name", has(fn, "name"), true);
  eq("proxy trap", has(px, "b"), true); eq("proxy target hidden", has(px, "a"), false);
  eq("string", has("abc", "length"), true); eq("string index", has("abc", 1), true);
  eq("symbol key", has({ [Symbol.iterator]: 1 }, Symbol.iterator), true);
  eq("null receiver", thrown(function () { has(null, "x"); }), "TypeError");
}
// A replaced hasOwnProperty is called, also by sites that cached the old one.
var calls = 0;
Object.prototype.hasOwnProperty = function (k) { calls++; return k === "fake"; };
for (var i = 0; i < 10; i++) { eq("replaced", hasVia(objs[0], "fake"), true); eq("replaced own", hasVia(objs[0], "q0"), false); }
eq("replacement ran", calls, 20);
Object.prototype.hasOwnProperty = hasOwn;
eq("restored", hasVia(objs[0], "q0"), true);
// Other built-ins through call and apply.
function slice1() { return Array.prototype.slice.call(arguments, 1); }
function pushAll(a, list) { return Array.prototype.push.apply(a, list); }
function tag(x) { return toStr.call(x); }
function max(list) { return Math.max.apply(null, list); }
function max9(a) { return Math.max.call(null, a, 2, 3, 4, 5, 6, 7, 8, 9, 10); }
function chars(list) { return String.fromCharCode.apply(String, list); }
var tagged = { get [Symbol.toStringTag]() { calls++; return "T"; } };
for (var i = 0; i < 40; i++) {
  eq("slice", slice1(1, 2, 3).join(), "2,3");
  var a = [0]; eq("push", pushAll(a, [1, 2, 3]), 4); eq("pushed", a.join(), "0,1,2,3");
  eq("push self", pushAll(a, a), 8);
  eq("push array-like", pushAll([], { length: 2, 0: "x", 1: "y" }), 2);
  eq("push no list", pushAll([5]), 1); eq("push null", pushAll([5], null), 1);
  eq("push primitive list", thrown(function () { pushAll([], 3); }), "TypeError");
  eq("toString array", tag([]), "[object Array]"); eq("toString null", tag(null), "[object Null]");
  eq("toString getter", tag(tagged), "[object T]");
  eq("max", max([3, 9, 2]), 9); eq("max empty", max([]), -Infinity); eq("max nine", max9(1), 10);
  eq("max arguments", (function () { return Math.max.apply(null, arguments); })(4, 8), 8);
  eq("fromCharCode", chars([104, 105]), "hi");
  eq("forEach callback", (function () { var t = 0; Array.prototype.forEach.call([1, 2, 3], function (v) { t += v; }); return t; })(), 6);
  eq("map with this", Array.prototype.map.call("ab", function (c) { return c + this.s; }, { s: "!" }).join(), "a!,b!");
  eq("constructor without new", thrown(function () { Map.call({}); }), "TypeError");
  eq("bound target", Math.max.bind(null, 50).call(null, 1), 50);
  eq("call of call", Function.prototype.call.call(hasOwn, objs[1], "q1"), true);
  eq("apply of call", Function.prototype.call.apply(toStr, [7]), "[object Number]");
  eq("proxied native", new Proxy(Math.min, {}).call(null, 3, 1), 1);
  eq("throwing native", thrown(function () { Array.prototype.reduce.call([], function () {}); }), "TypeError");
}
eq("getter calls", calls >= 60, true);
"#);
}

#[test]
fn for_in_without_iterator_objects() {
    // for-in over a shaped ordinary object whose prototypes have nothing
    // enumerable keeps the object and a position in two registers: the
    // walk must see deletions, hidden and redefined keys, additions (not
    // visited), shape changes to dictionary mode, prototypes that gain
    // enumerable keys, nested and exited loops, generators suspended
    // inside the loop, and objects that take the general path.
    ok(r#"
function keysOf(o) { var r = []; for (var k in o) r.push(k); return r.join(); }
function* gen(o) { for (var k in o) yield k; }
for (var i = 0; i < 150; i++) {
  eq("plain", keysOf({ a: 1, b: 2, c: 3 }), "a,b,c");
  eq("empty", keysOf({}), ""); eq("null", keysOf(null), ""); eq("undefined", keysOf(undefined), "");
  eq("string", keysOf("ab"), "0,1"); eq("number", keysOf(5), "");
  eq("array", keysOf([7, 8]), "0,1"); eq("elements", keysOf({ 1: 0, x: 0 }), "1,x");
  var o = { a: 1, b: 2, c: 3, d: 4 }, seen = [];
  for (var k in o) { seen.push(k); if (k === "a") { delete o.c; o.e = 5; } }
  eq("delete and add", seen.join(), "a,b,d");
  var h = { a: 1, b: 2, c: 3 }; seen = [];
  for (var k in h) { seen.push(k); if (k === "a") Object.defineProperty(h, "b", { enumerable: false }); }
  eq("hidden", seen.join(), "a,c");
  var g = { a: 1, b: 2, c: 3 }; seen = [];
  for (var k in g) { seen.push(k); if (k === "a") { for (var j = 0; j < 80; j++) g["z" + j] = j; delete g.z0; } }
  eq("to dictionary", seen.join(), "a,b,c");
  var r = { a: 1, b: 2 }; seen = [];
  for (var k in r) { seen.push(k); if (k === "a") { delete r.b; r.b = 9; } }
  eq("deleted and re-added (present when reached)", seen.join(), "a,b");
  var P = {}; var c = Object.create(P); c.x = 1; c.y = 2; seen = [];
  for (var k in c) { seen.push(k); P.late = 1; } delete P.late;
  eq("prototype gains", seen.join().slice(0, 3), "x,y");
  var nest = []; for (var k1 in { p: 1, q: 2 }) for (var k2 in { r: 1, s: 2 }) nest.push(k1 + k2);
  eq("nested", nest.join(), "pr,ps,qr,qs");
  var first; for (var k in { m: 1, n: 2 }) { first = k; break; } eq("break", first, "m");
  var it = gen({ u: 1, v: 2, w: 3 }); eq("gen 1", it.next().value, "u"); var mid = it.next().value;
  eq("gen 2", mid, "v"); eq("gen 3", it.next().value, "w"); eq("gen done", it.next().done, true);
  var px = new Proxy({ a: 1 }, { ownKeys() { return ["a", "b"]; }, getOwnPropertyDescriptor(t, k) { return { value: 1, enumerable: true, configurable: true }; } });
  eq("proxy", keysOf(px), "a,b");
  var withProto = Object.create({ inh: 1 }); withProto.own = 1; eq("enumerable proto", keysOf(withProto), "own,inh");
  var sym = { a: 1, [Symbol("s")]: 2 }; eq("symbol skipped", keysOf(sym), "a");
  var acc = { get a() { delete this.b; return 1; }, b: 2, c: 3 }; seen = [];
  for (var k in acc) { seen.push(k); acc[k]; } eq("getter deletes", seen.join(), "a,c");
  var thrower = { a: 1, b: 2 }; var caught = "";
  try { for (var k in thrower) { if (k === "b") throw new Error("x"); } } catch (e) { caught = e.message; }
  eq("throw in loop", caught, "x");
  var frozen = Object.freeze({ f: 1, g: 2 }); eq("frozen", keysOf(frozen), "f,g");
}
"#);
}

#[test]
fn missing_properties_answered_by_the_fast_helper() {
    // Loads of absent properties (`o.ref === undefined`) in compiled code
    // answer from the site's chain guards without entering the VM: the
    // property appearing on the receiver or any prototype, prototypes
    // replaced or set to null, receivers of other kinds, getters and
    // proxies further up must all be seen.
    ok(r#"
function ref(o) { return o.ref; }
function P() {} var p = new P(); var q = Object.create(null); q.a = 1;
for (var i = 0; i < 300; i++) { eq("missing", ref(p), undefined); eq("null proto missing", ref(q), undefined); }
P.prototype.ref = "proto"; eq("added to prototype", ref(p), "proto"); delete P.prototype.ref;
eq("removed again", ref(p), undefined);
Object.prototype.ref = "op"; eq("added to Object.prototype", ref(p), "op"); eq("not on null chain", ref(q), undefined); delete Object.prototype.ref;
p.ref = "own"; eq("own", ref(p), "own"); delete p.ref; eq("own removed", ref(p), undefined);
Object.setPrototypeOf(q, { ref: "new proto" }); eq("prototype set", ref(q), "new proto");
Object.setPrototypeOf(q, null); eq("prototype cleared", ref(q), undefined);
Object.defineProperty(P.prototype, "ref", { get() { return "getter"; }, configurable: true }); eq("getter", ref(p), "getter");
delete P.prototype.ref;
Object.setPrototypeOf(P.prototype, new Proxy({}, { get(t, k) { return k === "ref" ? "trap" : undefined; } }));
eq("proxy in chain", ref(p), "trap");
for (var i = 0; i < 50; i++) { eq("array", ref([1]), undefined); eq("function", ref(function () {}), undefined); eq("string", ref("s"), undefined); eq("number", ref(1), undefined); }
eq("nullish", thrown(function () { ref(null); }), "TypeError");
var d = dict(70); for (var i = 0; i < 50; i++) eq("dictionary", ref(d), undefined);
d.ref = "d"; eq("dictionary added", ref(d), "d");
"#);
}

#[test]
fn getters_pushed_by_compiled_code() {
    // The stubs push the frame of a bytecode getter from a template kept
    // per getter code (`rt::getter_sites`): monomorphic and polymorphic
    // sites, own getters and ones on the prototype chain, more getters
    // than the table has entries, closures of one code with different
    // environments, sloppy and strict receivers, getters that replace or
    // delete themselves, call others, recurse, allocate or read
    // `arguments`, native and absent getters, and the same function called
    // directly.
    ok(r#"
class A { constructor(v) { this.v = v; } get x() { return this.v; } get y() { return this.x + 1; } get self() { return this; } }
class B extends A { get x() { return this.v * 2; } get nope() { return super.x; } }
class C extends B { get y() { return super.y + 100; } get args() { return arguments.length; } }
var os = [new A(1), new B(2), new C(3)];
for (var i = 0; i < 200; i++) {
  var o = os[i % 3];
  eq("x", getx(o), [1, 4, 6][i % 3]); eq("y", gety(o), [2, 5, 107][i % 3]); eq("self", o.self, o);
}
eq("super getter", os[1].nope, 2); eq("arguments", os[2].args, 0);
// Own getters: closures of one code, each with its environment.
function cell(v) { return Object.defineProperty({}, "x", { get() { return v; }, set(n) { v = n; }, enumerable: true, configurable: true }); }
var cells = []; for (var i = 0; i < 5; i++) cells.push(cell(i));
for (var i = 0; i < 100; i++) { eq("cell", getx(cells[i % 5]), i % 5); if (i % 5 === 4) for (var j = 0; j < 5; j++) { setx(cells[j], j); } }
setx(cells[2], "two"); eq("cell written", getx(cells[2]), "two"); eq("cell other", getx(cells[3]), 3);
// More getters than templates, at one site.
var many = []; for (var i = 0; i < 300; i++) many.push(Object.defineProperty({ k: i }, "x", { get: new Function("return this.k + " + i) }));
for (var r = 0; r < 4; r++) for (var i = 0; i < 300; i++) eq("many", getx(many[i]), 2 * i);
// Replaced and deleted by themselves.
var P = { get x() { Object.defineProperty(this, "x", { value: "later", configurable: true, writable: true }); return "first"; } };
for (var i = 0; i < 50; i++) { var o = Object.create(P); eq("lazy first", getx(o), "first"); eq("lazy later", getx(o), "later"); }
var Q = { get x() { delete Q.x; return "gone"; } }; eq("deletes itself", getx(Q), "gone"); eq("deleted", getx(Q), undefined);
// Recursion, allocation and a direct call of the getter.
class L { constructor(n) { this.n = n; } get sum() { return this.n ? this.n.sum + 1 : 0; } get arr() { var a = []; for (var i = 0; i < 20; i++) a.push({ i: i, s: "s" + i }); return a; } }
var l = null; for (var i = 0; i < 60; i++) l = new L(l);
for (var i = 0; i < 30; i++) { eq("recursive", l.sum, 59); eq("allocates", l.arr[19].s, "s19"); }
var g = Object.getOwnPropertyDescriptor(L.prototype, "sum").get;
for (var i = 0; i < 30; i++) { eq("direct call", g.call({ n: l }), 60); eq("after direct call", l.sum, 59); }
// Receivers as `this`, sloppy and strict; absent and native getters.
var S = Object.defineProperties({}, { a: { get: function () { return this === S || this; } }, b: { set(v) {} }, m: { get: Object.getOwnPropertyDescriptor(Map.prototype, "size").get, configurable: true } });
for (var i = 0; i < 40; i++) { eq("this", S.a, true); eq("no getter", S.b, undefined); eq("native getter's brand", thrown(function () { return S.m; }), "TypeError"); }
var M = new Map([[1, 2]]); for (var i = 0; i < 40; i++) eq("native", M.size, 1);
// The holder's getter replaced under warm sites.
Object.defineProperty(A.prototype, "x", { get() { return "new"; }, configurable: true });
for (var i = 0; i < 20; i++) { eq("replaced", getx(os[0]), "new"); eq("others", getx(os[1]), 4); }
// Generators and async functions around getters.
function* gen() { for (var i = 0; i < 40; i++) yield os[1].x; } var s = 0; for (var v of gen()) s += v; eq("generator", s, 160);
"#);
}

#[test]
fn calls_of_many_callees_share_templates() {
    // A site of more callees than its ways hold pushes frames from the
    // templates kept per callee code (`rt::callee_sites`): more callees
    // than that table has entries, closures of one code, sloppy, strict and
    // arrow `this`, missing and extra arguments, callees that throw,
    // recurse through the same site, or change between calls, and natives,
    // bound functions, classes and values that are no functions among them.
    ok(r#"
function at(f, a, b) { return f(a, b); }
function on(o, k, a) { return o[k](a); }
var fs = []; for (var i = 0; i < 700; i++) fs.push(new Function("a", "b", "return a * 1000 + " + i + " + (b === undefined ? 0 : b)"));
for (var r = 0; r < 6; r++) for (var i = 0; i < 700; i++) eq("many", at(fs[i], r, 0.5), r * 1000 + i + 0.5);
for (var r = 0; r < 40; r++) for (var i = 0; i < 30; i++) eq("fewer", at(fs[i * 7], r), r * 1000 + i * 7);
// Closures of one code, each with its environment.
function mk(v) { return function (a) { v += a; return v; }; }
var cs = []; for (var i = 0; i < 20; i++) cs.push(mk(i));
for (var r = 1; r < 20; r++) for (var i = 0; i < 20; i++) eq("closure", at(cs[i], 1), i + r);
// `this` as sloppy, strict and arrow functions bind it.
var o = {}; for (var i = 0; i < 40; i++) o["m" + i] = new Function("a", (i % 2 ? "'use strict';" : "") + "return this === a ? " + i + " : -1");
for (var r = 0; r < 20; r++) for (var i = 0; i < 40; i++) eq("method", on(o, "m" + i, o), i);
var g = globalThis, T = []; for (var i = 0; i < 40; i++) T.push(new Function((i % 2 ? "'use strict';" : "") + "return this"));
for (var r = 0; r < 20; r++) for (var i = 0; i < 40; i++) eq("bare this", at(T[i]), i % 2 ? undefined : g);
// Arguments: fewer, more, `arguments` and rest.
var A = [function () { return arguments.length; }, function (a, b, c) { return c; }, (...r) => r.length, function (a) { return a; }];
function three(f) { return f(1, 2, 3); }
for (var r = 0; r < 30; r++) { for (var i = 0; i < 12; i++) three(fs[i + r]); eq("arguments", three(A[0]), 3); eq("third", three(A[1]), 3); eq("rest", three(A[2]), 3); eq("first", three(A[3]), 1); }
// Throwing, recursion through the same site, and other callables.
class K { constructor() {} }
var odd = [function () { throw new RangeError("r"); }, function f(n) { return n ? at(f, n - 1) + 1 : 0; }, Math.abs, function (a, b) { return this.q + a; }.bind({ q: 5 }), K, 7, null, function* () { yield 1; }, async function () {}];
for (var r = 0; r < 30; r++) {
  for (var i = 0; i < 20; i++) at(fs[(i * 13 + r) % 700], 1);
  eq("throws", thrown(function () { at(odd[0]); }), "other RangeError: r"); eq("recursive", at(odd[1], 40), 40); eq("native", at(odd[2], -3), 3); eq("bound", at(odd[3], 2), 7);
  eq("class", thrown(function () { at(odd[4]); }), "TypeError"); eq("number", thrown(function () { at(odd[5]); }), "TypeError"); eq("null", thrown(function () { at(odd[6]); }), "TypeError");
  eq("generator", at(odd[7]).next().value, 1); eq("async", at(odd[8]) instanceof Promise, true);
}
// Allocation in many callees, so that collections run among their frames.
var L = []; for (var i = 0; i < 50; i++) L.push(new Function("a", "var x = []; for (var i = 0; i < 30; i++) x.push({ a: a, i: i + " + i + " }); return x"));
for (var r = 0; r < 60; r++) for (var i = 0; i < 50; i++) { var x = at(L[i], r); eq("allocates", x[29].i + x[3].a, 29 + i + r); }
"#);
}

#[test]
fn simple_natives_run_in_compiled_code() {
    // `Math.imul`, `charCodeAt` and `fromCharCode` in the call stub: every
    // kind of argument, too few and too many, indices outside the string,
    // receivers that are no strings, sites that call several natives or
    // functions, and the built-ins replaced under warm sites.
    ok(r#"
function imul(a, b) { return Math.imul(a, b); }
function cca(s, i) { return s.charCodeAt(i); }
function fcc(x) { return String.fromCharCode(x); }
function at(f, a, b) { return f(a, b); }
for (var i = 0; i < 100; i++) { eq("imul", imul(i, 3), i * 3); eq("cca", cca("abc", i % 3), 97 + i % 3); eq("fcc", fcc(65 + i % 26), "ABCDEFGHIJKLMNOPQRSTUVWXYZ"[i % 26]); }
for (var r = 0; r < 30; r++) {
  eq("wraps", imul(0xffffffff, 5), -5); eq("large", imul(0xfffffffe, 0x7fffffff), 2); eq("fraction", imul(2.9, -3.9), -6); eq("huge", imul(1e300, 7), 0);
  eq("2^53", imul(9007199254740992 + 4, 1), 4); eq("NaN", imul(NaN, 3), 0); eq("infinite", imul(Infinity, 3), 0); eq("no -0", Object.is(imul(-0, 5), 0), true);
  eq("string", imul("7", 6), 42); eq("undefined", imul(3), 0); eq("object", imul({ valueOf() { return 6; } }, 7), 42); eq("bigint", thrown(function () { imul(1n, 1); }), "TypeError");
  eq("past", cca("abc", 3), NaN); eq("before", cca("abc", -1), NaN); eq("index -0", cca("abc", -0), 97); eq("index fraction", cca("abc", 1.7), 98); eq("index NaN", cca("abc", NaN), 97); eq("no index", cca("abc"), 97);
  eq("surrogate", cca("\u{1f600}", 1), 0xde00); eq("wide", cca("a\u4e2d", 1), 0x4e2d); eq("rope", cca("ab" + r + "cdefghijklmnopqrstuvwxyz", 1), 98); eq("empty", cca("", 0), NaN);
  eq("other receiver", cca({ charCodeAt: function (i) { return i + r; } }, 2), 2 + r); eq("borrowed", String.prototype.charCodeAt.call(123, 1), 50); eq("null receiver", thrown(function () { cca(null, 0); }), "TypeError");
  eq("fcc wraps", fcc(65536 + 66), "B"); eq("fcc negative", fcc(-1), "\uffff"); eq("fcc fraction", fcc(67.9), "C"); eq("fcc NaN", fcc(NaN), "\0"); eq("fcc string", fcc("68"), "D"); eq("fcc none", String.fromCharCode(), ""); eq("fcc many", String.fromCharCode(72, 105), "Hi"); eq("fcc wide", fcc(0x4e2d), "\u4e2d");
  eq("site: imul", at(Math.imul, 6, 7), 42); eq("site: fcc", at(String.fromCharCode, 65, 66), "AB"); eq("site: function", at(function (a, b) { return a - b; }, 6, 7), -1); eq("site: abs", at(Math.abs, -6), 6);
}
var old = Math.imul; Math.imul = function (a, b) { return "mine " + a; }; for (var i = 0; i < 20; i++) eq("replaced", imul(i, 2), "mine " + i); Math.imul = old; eq("restored", imul(4, 5), 20);
String.prototype.charCodeAt = function () { return this.length; }; for (var i = 0; i < 20; i++) eq("replaced method", cca("four", 0), 4);
"#);
}

#[test]
fn keyed_table_hits_in_compiled_code() {
    // The stubs probe the keyed megamorphic cache in place: own, inherited
    // and missing keys by `o[k]`, `hasOwnProperty` in both forms, and what
    // must end an entry's life: adds, deletes, redefinitions, prototype
    // changes at each depth, dictionary mode, another string of the same
    // text, collections that free keys.
    ok(r#"
function get(o, k) { return o[k]; }
function has(o, k) { return Object.prototype.hasOwnProperty.call(o, k); }
function own(o, k) { return o.hasOwnProperty(k); }
var keys = ["a", "b", "c", "d", "e", "f", "g", "zz", "toString", "valueOf"];
function mk(n) { var o = {}; for (var i = 0; i < n; i++) o[keys[i]] = n * 10 + i; return o; }
var os = []; for (var n = 0; n < 8; n++) os.push(mk(n));
for (var r = 0; r < 30; r++) for (var n = 0; n < 8; n++) for (var j = 0; j < keys.length; j++) {
  var k = keys[j], o = os[n], mine = j < n;
  eq("load " + n + k, get(o, k), mine ? n * 10 + j : Object.prototype[k]);
  eq("has " + n + k, has(o, k), mine); eq("own " + n + k, own(o, k), mine);
}
// Adds, deletes and redefinitions under warm entries.
var w = mk(3);
eq("absent", has(w, "zz"), false); w.zz = 1; eq("added", has(w, "zz"), true); eq("added value", get(w, "zz"), 1);
delete w.zz; eq("deleted", own(w, "zz"), false); eq("deleted value", get(w, "zz"), undefined);
Object.defineProperty(w, "a", { get() { return "acc"; }, configurable: true }); eq("accessor", get(w, "a"), "acc"); eq("accessor is own", has(w, "a"), true);
// Inherited and missing keys through chains of depth 1 to 6.
for (var depth = 1; depth < 7; depth++) {
  var root = { deep: "r" + depth }, chain = [root], o = root;
  for (var i = 0; i < depth; i++) chain.push(o = Object.create(o));
  o["own" + depth] = 1;
  for (var i = 0; i < 30; i++) { eq("deep", get(o, "deep"), "r" + depth); eq("deep missing", get(o, "qq"), undefined); eq("deep has", has(o, "deep"), false); }
  root.deep = "w"; eq("deep written", get(o, "deep"), "w");
  root.qq = "now"; eq("missing added at the root", get(o, "qq"), "now"); delete root.qq;
  if (depth > 1) { chain[1].deep = "shadow"; eq("shadowed", get(o, "deep"), "shadow"); delete chain[1].deep; eq("unshadowed", get(o, "deep"), "w"); }
  Object.setPrototypeOf(root, { qq: "above" }); eq("chain extended", get(o, "qq"), "above");
  Object.setPrototypeOf(o, null); eq("cut off", get(o, "deep"), undefined);
}
// No prototype at all.
var bare = Object.create(null); bare.a = 1;
for (var i = 0; i < 20; i++) { eq("bare", get(bare, "a"), 1); eq("bare missing", get(bare, "b"), undefined); eq("bare has", has(bare, "b"), false); }
// Dictionary mode, functions, Arrays, proxies and primitives.
var d = dict(80), px = new Proxy({ a: 1 }, { getOwnPropertyDescriptor(t, k) { return k === "t" ? { value: 1, configurable: true } : undefined; }, get(t, k) { return "trap" + k; } });
function F() {} var arr = [1]; arr.named = 2;
for (var i = 0; i < 20; i++) {
  eq("dict", get(d, "k7"), 7); eq("dict has", has(d, "k7"), true); eq("dict not", has(d, "gone"), false);
  eq("proxy has", has(px, "t"), true); eq("proxy has not", has(px, "a"), false); eq("proxy get", get(px, "a"), "trapa");
  eq("function", has(F, "prototype"), true); eq("arrow", has(get, "a"), false); eq("array", has(arr, "named"), true); eq("array length", has(arr, "length"), true); eq("array length get", get(arr, "length"), 1);
  eq("string", has("abc", "length"), true); eq("string index", has("abc", "1"), true); eq("number", has(5, "a"), false);
  eq("index key", has(arr, "0"), true); eq("number key", has(arr, 0), true); eq("symbol", has({ [Symbol.iterator]: 1 }, Symbol.iterator), true);
  eq("no argument", ({ undefined: 1 }).hasOwnProperty(), true); eq("null receiver", thrown(function () { has(null, "a"); }), "TypeError");
}
// Keys that die: fresh strings of the same text, with garbage between.
for (var i = 0; i < 4000; i++) { var k = "k" + (i % 50) + "x", o = {}; o[k] = i; eq("fresh key", get(o, k), i); eq("fresh has", has(o, k), true); eq("fresh other", has(o, "k" + i + "y"), false); }
// The built-in replaced.
var q = { hasOwnProperty(k) { return "mine" + k; } }; for (var i = 0; i < 10; i++) eq("own method", own(q, "a"), "minea");
"#);
}

#[test]
fn named_sites_of_changing_kinds() {
    // Loads at a site that alternates between shapes of different kinds
    // (inherited methods and getters, missing, own and optional
    // properties, dictionary-mode and function receivers): the site is
    // refilled from the megamorphic cache. Entries whose prototypes
    // changed since must miss.
    ok(r#"
class A { constructor() { this.a = 1; } m() { return 1; } get x() { return "A"; } }
class B extends A { constructor() { super(); this.b = 2; } m() { return 2; } get x() { return "B" + super.x; } }
class C extends A { constructor() { super(); this.c = 3; } }
class D extends C { constructor() { super(); this.y = "own"; this.x2 = 1; } m() { return 4; } }
var os = [new A, new B, new C, new D, { m() { return 5; }, x: "data" }, Object.create({ x: "inh", y: 1, m() { return 6; } }), dict(80)];
os[6].m = function () { return 7; }; os[6].x = "dx";
function Fn() {} Fn.m = function () { return 8; }; Fn.x = "fx"; os.push(Fn);
var xs = ["A", "BA", "A", "A", "data", "inh", "dx", "fx"], ys = [, , , "own", , 1, , ,], ms = [1, 2, 1, 4, 5, 6, 7, 8];
function round(label) { for (var j = 0; j < os.length; j++) { eq(label + " x" + j, getx(os[j]), xs[j]); eq(label + " y" + j, gety(os[j]), ys[j]); eq(label + " m" + j, callm(os[j]), ms[j]); } }
for (var i = 0; i < 60; i++) round("warm");
// Every kind of change between two rounds over the same shapes.
A.prototype.m = function () { return 10; }; ms[0] = ms[2] = 10; for (var i = 0; i < 5; i++) round("method replaced");
Object.defineProperty(A.prototype, "x", { get() { return "A2"; }, configurable: true }); xs[0] = xs[2] = xs[3] = "A2"; xs[1] = "BA2"; for (var i = 0; i < 5; i++) round("getter replaced");
Object.defineProperty(A.prototype, "x", { value: "plain", writable: true, configurable: true }); xs[0] = xs[2] = xs[3] = "plain"; xs[1] = "Bplain"; for (var i = 0; i < 5; i++) round("getter to data");
C.prototype.y = "cy"; ys[2] = "cy"; for (var i = 0; i < 5; i++) round("missing appears");
Object.prototype.y = "op"; ys = ["op", "op", "cy", "own", "op", 1, "op", "op"]; for (var i = 0; i < 5; i++) round("at the root");
delete Object.prototype.y; ys = [, , "cy", "own", , 1, , ,]; for (var i = 0; i < 5; i++) round("gone from the root");
delete C.prototype.m; delete D.prototype.m; ms[3] = 10; for (var i = 0; i < 5; i++) round("method deleted");
Object.setPrototypeOf(C.prototype, { x: "other", m() { return 11; } }); xs[2] = xs[3] = "other"; ms[2] = ms[3] = 11; for (var i = 0; i < 5; i++) round("chain changed");
delete os[3].y; ys[3] = "cy"; os[0].y = "late"; ys[0] = "late"; for (var i = 0; i < 5; i++) round("own deleted and added");
// Null and undefined receivers at the same sites.
for (var i = 0; i < 5; i++) { eq("null", thrown(function () { getx(null); }), "TypeError"); eq("undefined", thrown(function () { gety(undefined); }), "TypeError"); round("after a throw"); }
eq("string", getx("s"), undefined); eq("number", gety(5), undefined); round("after primitives");
"#);
}

/// The VM's typed array `length` shortcut (`Vm::typed_length_fast`)
/// gives way to the ordinary lookup whenever it could find something else
/// than the built-in getter.
#[test]
fn typed_array_length_shortcut() {
    check(
        "function len(a) { return a.length; } \
         var kinds = [new Uint8Array(3), new Int32Array(5), new Float64Array(7), new Uint16Array(2)]; \
         var r = []; \
         for (var i = 0; i < 40; i++) r.push(len(kinds[i & 3])); \
         var own = new Int8Array(4); Object.defineProperty(own, 'length', { value: 'own' }); \
         r.push(len(own)); \
         Object.defineProperty(Uint8Array.prototype, 'length', { value: 'kind', configurable: true }); \
         r.push(len(new Uint8Array(9)), len(new Int32Array(9))); \
         delete Uint8Array.prototype.length; r.push(len(new Uint8Array(9))); \
         var x = new Int16Array(6); \
         Object.setPrototypeOf(x, { __proto__: Int16Array.prototype }); r.push(len(x)); \
         var b = new ArrayBuffer(16, { maxByteLength: 32 }); var t = new Uint8Array(b, 8); \
         r.push(len(t)); b.resize(4); r.push(len(t)); b.resize(32); r.push(len(t)); \
         var d = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(Int8Array.prototype), 'length'); \
         Object.defineProperty(Object.getPrototypeOf(Int8Array.prototype), 'length', \
           { get() { return 'patched'; }, configurable: true }); \
         r.push(len(new Int8Array(2))); \
         Object.defineProperty(Object.getPrototypeOf(Int8Array.prototype), 'length', d); \
         r.push(len(new Int8Array(2))); \
         r.join()",
    );
}
