//! Named slot storage (`docs/design-nursery.md` §10): slot words in the
//! object's cell and in the overflow buffer, accessors in two adjacent
//! words. Every script reads, writes and adds properties on both sides of
//! the boundary through warmed access sites and compares each result with
//! the value JavaScript semantics give; it evaluates to `ok` or to the
//! list of differences. Each runs in the interpreter, the baseline JIT and
//! the optimizing tier (`check`), with the VM's cross-check of every cache
//! answer switched on (`OXJS_IC_VERIFY`).

use std::rc::Rc;

use super::{check, eval, new_vm};
use crate::{Jit, JitBackend};

const PRELUDE: &str = r#"
var log = [];
function eq(label, got, want) {
  if (!Object.is(got, want)) log.push(label + ": got " + String(got) + ", want " + String(want));
}
function keys(o) { return Object.keys(o).join(); }
"#;

fn ok(src: &str) {
    oxide_js_vm::icstats::set_verify(true);
    let (r, _) = check(&format!(
        "{PRELUDE}{src}\nlog.length ? log.join('\\n') : 'ok'"
    ));
    assert_eq!(r, "string ok", "script:\n{src}");
}

#[test]
fn loads_and_stores_on_both_sides_of_the_boundary() {
    ok(r#"
function P(v) {
  this.a = v; this.b = v + 1; this.c = v + 2; this.d = v + 3; this.e = v + 4;
  this.f = v + 5; this.g = v + 6; this.h = v + 7; this.i = v + 8;
}
function sum(o) { return o.a + o.e + o.f + o.g + o.i; }
function bump(o, n) { o.f = n; o.g = n + 1; o.a = n + 2; o.i = n + 3; }
var o = new P(0), t = 0;
for (var k = 0; k < 300; k++) {
  var p = new P(k);
  eq("sum " + k, sum(p), 5 * k + 23);
  bump(p, k);
  eq("after bump " + k, sum(p), 4 * k + 6 + k + 4);
  t += p.h;
}
eq("h", t, 300 * 299 / 2 + 7 * 300);
eq("keys", keys(new P(1)), "a,b,c,d,e,f,g,h,i");
// The same sites see a shorter object (no overflow buffer) and a longer one.
function Q(v) { this.a = v; this.e = v; this.f = v; this.g = v; this.i = v; }
for (var k = 0; k < 50; k++) eq("short " + k, sum(new Q(k)), 5 * k);
var big = new P(1);
for (var k = 0; k < 30; k++) big["x" + k] = k;
for (var k = 0; k < 50; k++) eq("long " + k, sum(big), 28);
eq("x29", big.x29, 29);
"#);
}

#[test]
fn properties_are_added_across_the_boundary() {
    ok(r#"
function add5(o, v) { o.p5 = v; }
function add6(o, v) { o.p6 = v; }
function add7(o, v) { o.p7 = v; }
function add8(o, v) { o.p8 = v; }
function make(v) { return { p0: v, p1: v, p2: v, p3: v, p4: v }; }
for (var k = 0; k < 300; k++) {
  var o = make(k);
  add5(o, k + 5); add6(o, k + 6); add7(o, k + 7); add8(o, k + 8);
  eq("p5 " + k, o.p5, k + 5); eq("p6 " + k, o.p6, k + 6);
  eq("p7 " + k, o.p7, k + 7); eq("p8 " + k, o.p8, k + 8);
  eq("p4 " + k, o.p4, k);
  if (k % 60 == 0) eq("keys " + k, keys(o), "p0,p1,p2,p3,p4,p5,p6,p7,p8");
}
// A non-extensible or frozen receiver at the warmed add sites.
var n = Object.preventExtensions(make(1));
add5(n, 9); eq("not added", n.p5, undefined);
var s = make(2); add5(s, 1); Object.freeze(s); add6(s, 3); add5(s, 4);
eq("frozen add", s.p6, undefined); eq("frozen store", s.p5, 1);
// Literals longer than the cell holds, and growing by computed keys.
function lit(v) { return { a: v, b: v, c: v, d: v, e: v, f: v, g: v + 1, h: v + 2 }; }
for (var k = 0; k < 100; k++) { var l = lit(k); eq("lit g " + k, l.g, k + 1); eq("lit h " + k, l.h, k + 2); }
var m = {};
for (var k = 0; k < 70; k++) { m["k" + k] = k; eq("grown " + k, m["k" + k], k); eq("first " + k, m.k0, 0); }
"#);
}

#[test]
fn accessors_between_data_properties() {
    ok(r#"
var calls = 0;
function make(v) {
  return {
    a: v, b: v + 1,
    get g() { calls++; return this.a + this.z; },
    set g(x) { this.b = x; },
    c: v + 2, d: v + 3,
    get h() { return this.c; },
    z: v + 10, y: v + 11
  };
}
function getg(o) { return o.g; }
function setg(o, x) { o.g = x; }
function geth(o) { return o.h; }
function getc(o) { return o.c; }
function getz(o) { return o.z; }
function gety(o) { return o.y; }
function setz(o, x) { o.z = x; }
for (var k = 0; k < 200; k++) {
  var o = make(k);
  eq("g " + k, getg(o), 2 * k + 10);
  setg(o, k + 100); eq("b " + k, o.b, k + 100);
  eq("h " + k, geth(o), k + 2);
  eq("c " + k, getc(o), k + 2);
  setz(o, k); eq("z " + k, getz(o), k); eq("y " + k, gety(o), k + 11);
  eq("g2 " + k, getg(o), 2 * k);
}
eq("calls", calls, 400);
var o = make(1);
eq("keys", keys(o), "a,b,g,c,d,h,z,y");
var d = Object.getOwnPropertyDescriptor(o, "g");
eq("desc get", typeof d.get, "function"); eq("desc set", typeof d.set, "function");
eq("desc h set", Object.getOwnPropertyDescriptor(o, "h").set, undefined);
// A new getter keeps the layout; the sites see it.
Object.defineProperty(o, "g", { get() { return "new"; } });
for (var k = 0; k < 3; k++) eq("new getter", getg(o), "new");
setg(o, 5); eq("old setter kept", o.b, 5);
// The setter removed: stores are ignored (sloppy), the getter stays.
Object.defineProperty(o, "g", { set: undefined });
setg(o, 6); eq("no setter", o.b, 5); eq("getter stays", getg(o), "new");
// Accessor to data and back: the following properties keep their values.
Object.defineProperty(o, "g", { value: 3, writable: true });
for (var k = 0; k < 3; k++) { eq("now data", getg(o), 3); eq("z after", getz(o), 11); eq("c after", getc(o), 3); }
setg(o, 4); eq("data store", o.g, 4);
Object.defineProperty(o, "c", { get() { return "acc"; }, configurable: true });
for (var k = 0; k < 3; k++) { eq("now accessor", getc(o), "acc"); eq("h through accessor", geth(o), "acc"); }
delete o.h; eq("deleted", geth(o), undefined); eq("y last", gety(o), 12);
// Other objects of the original shape are untouched.
var p = make(7);
eq("p g", getg(p), 24); eq("p h", geth(p), 9); eq("p keys", keys(p), "a,b,g,c,d,h,z,y");
"#);
}

#[test]
fn prototype_accessors_and_getters_that_grow_the_receiver() {
    ok(r#"
class K {
  constructor(v) { this.a = v; this.b = v; this.c = v; this.d = v; this.e = v; }
  get len() { return this.a + (this.q === undefined ? 0 : this.q); }
  set len(v) { this.q = v; }
  get grow() { this["n" + Object.keys(this).length] = 1; return Object.keys(this).length; }
}
function getlen(o) { return o.len; }
function setlen(o, v) { o.len = v; }
function grow(o) { return o.grow; }
function getq(o) { return o.q; }
for (var k = 0; k < 200; k++) {
  var o = new K(k);
  eq("len " + k, getlen(o), k);
  setlen(o, 5); eq("q " + k, getq(o), 5); eq("len2 " + k, getlen(o), k + 5);
  setlen(o, 6); eq("q2 " + k, getq(o), 6);
}
var o = new K(1);
for (var k = 0; k < 20; k++) eq("grow " + k, grow(o), 6 + k);
eq("a kept", o.a, 1); eq("n5", o.n5, 1); eq("n24", o.n24, 1);
// An own data property shadows the prototype's accessor at the same sites.
var s = new K(2);
Object.defineProperty(s, "len", { value: "own", writable: true, enumerable: true, configurable: true });
for (var k = 0; k < 3; k++) eq("shadowed", getlen(s), "own");
setlen(s, "w"); eq("own written", s.len, "w"); eq("no q", getq(s), undefined);
"#);
}

#[test]
fn dictionary_transitions_freeze_and_enumeration() {
    ok(r#"
function make(v) { return { a: v, b: v, c: v, d: v, e: v, f: v, g: v, h: v, get acc() { return this.h; } }; }
function geth(o) { return o.h; }
function seth(o, v) { o.h = v; }
function getacc(o) { return o.acc; }
var o = make(1);
for (var k = 0; k < 100; k++) { seth(o, k); eq("h " + k, geth(o), k); eq("acc " + k, getacc(o), k); }
delete o.b;
for (var k = 0; k < 5; k++) { seth(o, k); eq("dict h " + k, geth(o), k); eq("dict acc " + k, getacc(o), k); }
eq("dict keys", keys(o), "a,c,d,e,f,g,h,acc");
var f = make(2);
Object.freeze(f);
seth(f, 9); eq("frozen", geth(f), 2); eq("frozen acc", getacc(f), 2);
eq("frozen?", Object.isFrozen(f), true);
var s = make(3);
Object.seal(s);
seth(s, 9); eq("sealed", geth(s), 9); eq("sealed acc", getacc(s), 9);
delete s.h; eq("sealed keeps", geth(s), 9);
var names = [];
for (var n in make(4)) names.push(n);
eq("for-in", names.join(), "a,b,c,d,e,f,g,h,acc");
eq("json", JSON.stringify(make(5)), '{"a":5,"b":5,"c":5,"d":5,"e":5,"f":5,"g":5,"h":5,"acc":5}');
var copy = Object.assign({}, make(6)); eq("assign", keys(copy) + copy.acc, "a,b,c,d,e,f,g,h,acc6");
var spread = { ...make(7), z: 1 }; eq("spread", spread.h + spread.acc + spread.z, 15);
eq("entries", Object.entries(make(8)).length, 9);
(function () { "use strict"; var a = arguments; eq("strict arguments", Object.getOwnPropertyNames(a).join(), "length,callee");
  var d = Object.getOwnPropertyDescriptor(a, "callee"); eq("thrower", d.get === d.set && typeof d.get, "function"); })();
(function (x) { var a = arguments; eq("mapped arguments", a.length + ":" + (a.callee === arguments.callee), "1:true"); })(1);
"#);
}

#[test]
fn layout_probe_covers_inline_and_overflow_words() {
    // The object the backend checks the layout of named storage against
    // (`rt::named_ok`) has words in the cell and in the overflow buffer and
    // an accessor, so both places are read at start-up.
    let vm = super::new_vm();
    let (_, _, words) = vm
        .jit_named_probe()
        .expect("%Object.prototype% is in shaped mode");
    assert!(words.len() > oxide_js_vm::shape::INLINE_SLOTS);
    assert!(crate::rt::probe(&vm).is_some(), "layout checks pass");
}

/// Compiled code follows a compact object forwarded to a slot-table cell
/// (it outgrew its compact capacity) instead of sending every access to
/// the helpers: loads, stores (with their write barriers) and prototype
/// levels, in every tier, give the interpreter's results.
#[test]
fn compiled_code_follows_forwarded_compact_objects() {
    // Code compiled before any forward has no forward checks; this
    // object is forwarded first, so that later code has them.
    let first = "var f0 = {}; for (var i = 0; i < 40; i++) f0['z' + i] = i; ";
    let body = "function Core() { this.a = 1; this.b = 2; } \
         Core.prototype.grow = function (n) { for (var i = 0; i < n; i++) this['p' + i] = i; }; \
         Core.prototype.m = function () { return this.a + this.b; }; \
         function read(o) { return o.a + o.b + o.p3 + o.p39; } \
         function write(o, v) { o.a = v; o.b = { v: v }; o.p39 = [v]; } \
         var keep = []; for (var i = 0; i < 20; i++) keep.push(new Core()); \
         var s = 0; for (var r = 0; r < 200; r++) { var c = keep[r % 20]; \
           if (r === 50) for (var k = 0; k < 20; k += 2) keep[k].grow(40); \
           if (c.p39 !== undefined) { s += read(c); write(c, r); s += c.b.v + c.p39[0]; } \
           s += c.m() === c.a + (typeof c.b === 'object' ? c.b : c.b) ? 1 : 0; s += c.a; } \
         var proto = { x: 5 }; var obj = Object.create(proto); \
         function px(o) { return o.x; } for (var i = 0; i < 100; i++) s += px(obj); \
         for (var i = 0; i < 40; i++) proto['q' + i] = i; \
         for (var i = 0; i < 100; i++) s += px(obj); s";
    for src in [body.to_owned(), format!("{first}{body}")] {
        compiled_code_follows_forwarded_in(&src);
    }
}

fn compiled_code_follows_forwarded_in(src: &str) {
    let expected = eval(&mut new_vm(), src);
    for (threshold, opt) in [(0, Some(0)), (3, Some(2)), (3, Some(20)), (0, None)] {
        let mut vm = new_vm();
        vm.set_compact(true);
        let jit = Rc::new(Jit::new().expect("JIT supported on this host"));
        assert!(jit.enable_inline_objects(&vm));
        jit.set_opt(opt);
        vm.set_jit(Some(jit.clone() as Rc<dyn JitBackend>), threshold);
        assert_eq!(
            eval(&mut vm, src),
            expected,
            "threshold {threshold}, opt {opt:?}"
        );
    }
    for (threshold, stubs, opt) in [(0, true, None), (0, false, Some(0)), (3, true, Some(2))] {
        let mut vm = new_vm();
        vm.set_compact(true);
        let jit = Rc::new(Jit::new().expect("JIT supported on this host"));
        assert!(jit.enable_inline_objects(&vm));
        jit.set_template_sync_max(Some(true), Some(stubs), None);
        jit.set_opt(opt);
        vm.set_jit(Some(jit.clone() as Rc<dyn JitBackend>), threshold);
        assert_eq!(
            eval(&mut vm, src),
            expected,
            "template, threshold {threshold}, opt {opt:?}"
        );
    }
}
