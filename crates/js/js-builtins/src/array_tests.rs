//! Tests of the dense fast paths of `array.rs` (`find_dense`, `slice_fast`,
//! `concat_fast`, `join_dense`, the species and constructor shortcuts):
//! each script computes the same thing on a plain Array, where a fast path
//! is taken, and on an array-like ordinary object or through a modified
//! chain, where the general path runs, and checks that both agree with
//! the expected (spec) answer.

use oxide_js_vm::vm::HostHooks;
use oxide_js_vm::{Value, Vm};

fn new_vm() -> Vm {
    let mut vm = Vm::new(HostHooks {
        init_realm: crate::init_realm,
        print: None,
    });
    let realm = vm.create_realm();
    vm.realm = realm;
    vm
}

/// The script's completion value, a string.
fn eval_str(src: &str) -> String {
    let mut vm = new_vm();
    let realm = vm.realm;
    match vm.eval_script_in(src, realm) {
        Ok(Value::String(s)) => s.to_rust_string(),
        Ok(v) => panic!("{src}: not a string: {v:?}"),
        Err(e) => panic!("{src}: {e:?}"),
    }
}

/// Helpers shared by the scripts: `like(a)` is an ordinary array-like
/// copy of `a` (holes stay absent), so the built-ins take their general
/// path on it; `show(x)` prints values distinguishing -0, holes and
/// types.
const PRELUDE: &str = r#"
function like(a) {
    var o = { length: a.length };
    for (var i = 0; i < a.length; i++) if (i in a) o[i] = a[i];
    return o;
}
function show(x) {
    if (Array.isArray(x)) {
        var s = [];
        for (var i = 0; i < x.length; i++) s.push(i in x ? show(x[i]) : "_");
        return "[" + s.join(" ") + "]";
    }
    if (typeof x === "number" && x === 0 && 1 / x < 0) return "-0";
    if (typeof x === "string") return JSON.stringify(x);
    return String(x);
}
var out = [];
function check(name, fast, slow) {
    var f = show(fast), s = show(slow);
    out.push(f === s ? name + "=" + f : name + " MISMATCH " + f + " vs " + s);
}
"#;

fn run(body: &str) -> Vec<String> {
    let src = format!("{PRELUDE}{body}\nout.join('\\n')");
    eval_str(&src).lines().map(str::to_owned).collect()
}

fn assert_lines(body: &str, expected: &[&str]) {
    let got = run(body);
    assert_eq!(got, expected, "\n{}", got.join("\n"));
}

#[test]
fn search_numbers_zero_nan() {
    assert_lines(
        r#"
var o = {}, s = "ab";
var a = [1, -0, NaN, "1", o, s, undefined, null, true, 2.5, 1];
var L = like(a), P = Array.prototype;
function all(t) {
    return [a.indexOf(t), a.lastIndexOf(t), a.includes(t)];
}
function gen(t) {
    return [P.indexOf.call(L, t), P.lastIndexOf.call(L, t), P.includes.call(L, t)];
}
var ts = [1, 0, -0, NaN, "1", o, {}, "a" + "b", undefined, null, true, false, 2.5, 3];
for (var i = 0; i < ts.length; i++) check("t" + i, all(ts[i]), gen(ts[i]));
check("from", [a.indexOf(1, 1), a.indexOf(1, -1), a.lastIndexOf(1, -2), a.includes(NaN, 3), a.includes(1, 100), a.indexOf(1, -100)],
      [P.indexOf.call(L, 1, 1), P.indexOf.call(L, 1, -1), P.lastIndexOf.call(L, 1, -2), P.includes.call(L, NaN, 3), P.includes.call(L, 1, 100), P.indexOf.call(L, 1, -100)]);
"#,
        &[
            "t0=[0 10 true]",
            "t1=[1 1 true]",
            "t2=[1 1 true]",
            "t3=[-1 -1 true]",
            "t4=[3 3 true]",
            "t5=[4 4 true]",
            "t6=[-1 -1 false]",
            "t7=[5 5 true]",
            "t8=[6 6 true]",
            "t9=[7 7 true]",
            "t10=[8 8 true]",
            "t11=[-1 -1 false]",
            "t12=[9 9 true]",
            "t13=[-1 -1 false]",
            "from=[10 10 0 false false 0]",
        ],
    );
}

#[test]
fn search_holes_and_prototype_elements() {
    assert_lines(
        r#"
var a = [1, , 3];
a.length = 6;
check("plain", [a.indexOf(undefined), a.includes(undefined), a.lastIndexOf(undefined), a.indexOf(3), a.lastIndexOf(1)],
      [-1, true, -1, 2, 0]);
Array.prototype[1] = "p";
check("proto1", [a.indexOf("p"), a.includes("p"), a.lastIndexOf("p"), a.includes(undefined)], [1, true, 1, true]);
delete Array.prototype[1];
Object.prototype[4] = undefined;
check("proto4", [a.indexOf(undefined), a.lastIndexOf(undefined), a.includes(undefined)], [4, 4, true]);
delete Object.prototype[4];
Object.defineProperty(Array.prototype, 5, { get: function () { return 7; }, configurable: true });
check("getter", [a.indexOf(7), a.includes(7), a.lastIndexOf(7)], [5, true, 5]);
delete Array.prototype[5];
check("after", [a.indexOf(7), a.includes(7), a.includes(undefined)], [-1, false, true]);
var b = [1, , 3];
Object.setPrototypeOf(b, [9, 8, 7]);
check("ownproto", [b.indexOf(8), b.includes(8)], [1, true]);
"#,
        &[
            "plain=[-1 true -1 2 0]",
            "proto1=[1 true 1 true]",
            "proto4=[4 4 true]",
            "getter=[5 true 5]",
            "after=[-1 false true]",
            "ownproto=[1 true]",
        ],
    );
}

#[test]
fn search_strings_symbols_bigints_proxies() {
    assert_lines(
        r#"
var parts = ["x", "yz"];
var a = ["a", "xyz", 1n, Symbol.for("s"), "b"];
var joined = parts.join("");
check("str", [a.indexOf(joined), a.includes("x" + "yz"), a.lastIndexOf("b"), a.indexOf("zz")], [1, true, 4, -1]);
check("big", [a.indexOf(1n), a.includes(1n)], [2, true]);
check("sym", [a.indexOf(Symbol.for("s")), a.includes(Symbol("s"))], [3, false]);
var p = new Proxy([1, 2, 3], {
    get: function (t, k, r) { if (k === "1") out.push("get1"); return Reflect.get(t, k, r); },
});
check("proxy", [Array.prototype.indexOf.call(p, 2)], [1]);
"#,
        &[
            "str=[1 true 4 -1]",
            "big=[2 true]",
            "sym=[3 false]",
            "get1",
            "proxy=[1]",
        ],
    );
}

#[test]
fn search_after_length_change_in_from_index() {
    assert_lines(
        r#"
var a = [1, 2, 3, undefined, 5];
var from = { valueOf: function () { a.length = 2; return 0; } };
check("indexOf", a.indexOf(5, from), -1);
a = [1, 2, 3, 4, 5];
check("includes", a.includes(undefined, from), true);
a = [1, 2, 3, 4, 5];
from = { valueOf: function () { a.length = 2; return 4; } };
check("lastIndexOf", a.lastIndexOf(2, from), 1);
a = [1, 2, 3];
from = { valueOf: function () { a.push(9); return 0; } };
check("grown", [a.indexOf(9, from)], [-1]);
"#,
        &["indexOf=-1", "includes=true", "lastIndexOf=1", "grown=[-1]"],
    );
}

#[test]
fn search_large_arrays() {
    assert_lines(
        r#"
var a = [];
for (var i = 0; i < 100000; i++) a.push(i % 1000 === 999 ? "s" + i : i);
var o = {};
a.push(o);
var L = like(a), P = Array.prototype;
check("n", [a.indexOf(99998), a.lastIndexOf(5), a.includes("s99999"), a.indexOf(o), a.indexOf({})],
      [P.indexOf.call(L, 99998), P.lastIndexOf.call(L, 5), P.includes.call(L, "s99999"), P.indexOf.call(L, o), P.indexOf.call(L, {})]);
var s = [];
s[200000] = 1;
check("sparse", [s.indexOf(1), s.lastIndexOf(1), s.includes(undefined), s.indexOf(undefined)], [200000, 200000, true, -1]);
"#,
        &[
            "n=[99998 5 true 100000 -1]",
            "sparse=[200000 200000 true -1]",
        ],
    );
}

#[test]
fn slice_fast_and_fallbacks() {
    assert_lines(
        r#"
var a = [1, "b", , 4, -0];
a.length = 7;
var L = like(a), P = Array.prototype;
var args = [[], [1], [1, 3], [-2], [2, 100], [5, 2], [-100, 100], [0, -1]];
for (var i = 0; i < args.length; i++)
    check("s" + i, a.slice.apply(a, args[i]), P.slice.apply(L, args[i]));
Array.prototype[2] = "p";
check("proto", a.slice(0, 4), [1, "b", "p", 4]);
delete Array.prototype[2];
class MyA extends Array {}
var m = MyA.from([1, 2, 3]);
var r = m.slice(1);
check("species", [r instanceof MyA, r.length, r[0]], [true, 2, 2]);
var c = [1, 2, 3];
c.constructor = { [Symbol.species]: function (n) { out.push("species " + n); return {}; } };
var r2 = c.slice(1);
check("ctor", [Array.isArray(r2), r2[0], r2.length], [false, 2, 2]);
var big = [];
for (var i = 0; i < 50000; i++) big.push(i);
var bs = big.slice(100, 40100);
check("big", [bs.length, bs[0], bs[39999]], [40000, 100, 40099]);
var from = { valueOf: function () { a.length = 1; return 0; } };
a = [1, 2, 3];
check("shrunk", a.slice(from), [1, , ,]);
"#,
        &[
            "s0=[1 \"b\" _ 4 -0 _ _]",
            "s1=[\"b\" _ 4 -0 _ _]",
            "s2=[\"b\" _]",
            "s3=[_ _]",
            "s4=[_ 4 -0 _ _]",
            "s5=[]",
            "s6=[1 \"b\" _ 4 -0 _ _]",
            "s7=[1 \"b\" _ 4 -0 _]",
            "proto=[1 \"b\" \"p\" 4]",
            "species=[true 2 2]",
            "species 2",
            "ctor=[false 2 2]",
            "big=[40000 100 40099]",
            "shrunk=[1 _ _]",
        ],
    );
}

#[test]
fn concat_fast_and_fallbacks() {
    assert_lines(
        r#"
var a = [1, , 3];
var b = [4];
b.length = 3;
var o = { length: 1, 0: "o" };
check("holes", a.concat(b, 7, o, [8]), [1, , 3, 4, , , 7, o, 8]);
check("len", [a.concat(b, [9]).length, [].concat([], []).length], [7, 0]);
Array.prototype[1] = "p";
check("proto", a.concat([5]), [1, "p", 3, 5]);
delete Array.prototype[1];
var s = [5, 6];
s[Symbol.isConcatSpreadable] = false;
check("spreadOff", [1].concat(s).length, 2);
var t = { length: 2, 0: "x", 1: "y" };
t[Symbol.isConcatSpreadable] = true;
check("spreadOn", [1].concat(t), [1, "x", "y"]);
Array.prototype[Symbol.isConcatSpreadable] = false;
check("protoOff", [1].concat([2, 3]).length, 2);
delete Array.prototype[Symbol.isConcatSpreadable];
class MyA extends Array {}
check("species", MyA.from([1]).concat([2]) instanceof MyA, true);
var p = new Proxy([7, 8], {});
check("proxy", [0].concat(p), [0, 7, 8]);
var big = [];
for (var i = 0; i < 30000; i++) big.push("v" + i);
var c = big.concat(big, ["end"]);
check("big", [c.length, c[30000], c[60000]], [60001, "v0", "end"]);
var far = [];
far.length = 200000;
far[199999] = 1;
var f = far.concat([2]);
check("far", [f.length, f[199999], f[200000], 5 in f], [200001, 1, 2, false]);
"#,
        &[
            "holes=[1 _ 3 4 _ _ 7 [object Object] 8]",
            "len=[7 0]",
            "proto=[1 \"p\" 3 5]",
            "spreadOff=2",
            "spreadOn=[1 \"x\" \"y\"]",
            "protoOff=2",
            "species=true",
            "proxy=[0 7 8]",
            "big=[60001 \"v0\" \"end\"]",
            "far=[200001 1 2 false]",
        ],
    );
}

#[test]
fn splice_and_species_create() {
    assert_lines(
        r#"
var a = [1, 2, 3, 4, 5];
var r = a.splice(1, 2, "x");
check("splice", [r, a], [[2, 3], [1, "x", 4, 5]]);
class MyA extends Array {}
var m = MyA.from([1, 2, 3]);
var mr = m.splice(0, 2);
check("species", [mr instanceof MyA, mr], [true, [1, 2]]);
var c = [1, 2, 3];
var seen = 0;
Object.defineProperty(c, "constructor", { get: function () { seen++; return Array; } });
check("ctorGetter", [c.splice(0, 1), c.slice(0), c.map(function (x) { return x * 2; }), c.filter(function () { return true; }), seen],
      [[1], [2, 3], [4, 6], [2, 3], 4]);
var saved = Array[Symbol.species];
Object.defineProperty(Array, Symbol.species, { get: function () { return undefined; }, configurable: true });
check("speciesUndef", [1, 2].slice(0), [1, 2]);
Object.defineProperty(Array, Symbol.species, { get: function () { return MyA; }, configurable: true });
check("speciesMyA", [[1, 2].slice(0) instanceof MyA, [1].concat([2]) instanceof MyA, [3].splice(0) instanceof MyA], [true, true, true]);
"#,
        &[
            "splice=[[2 3] [1 \"x\" 4 5]]",
            "species=[true [1 2]]",
            "ctorGetter=[[1] [2 3] [4 6] [2 3] 4]",
            "speciesUndef=[1 2]",
            "speciesMyA=[true true true]",
        ],
    );
}

#[test]
fn array_constructor() {
    assert_lines(
        r#"
var a = new Array(5), b = Array(3), c = new Array(1, 2), d = new Array("7"), e = new Array(-0);
check("make", [a.length, 0 in a, b.length, c, d, e.length, Object.getPrototypeOf(a) === Array.prototype], [5, false, 3, [1, 2], ["7"], 0, true]);
var errs = [];
[-1, 1.5, 4294967296, NaN].forEach(function (n) { try { new Array(n); } catch (x) { errs.push(x.name); } });
check("errors", errs, ["RangeError", "RangeError", "RangeError", "RangeError"]);
class MyA extends Array {}
var m = new MyA(3);
check("subclass", [m instanceof MyA, m.length], [true, 3]);
var R = Reflect.construct(Array, [2], Object);
check("newTarget", [Object.getPrototypeOf(R) === Object.prototype, R.length], [true, 2]);
check("max", new Array(4294967295).length, 4294967295);
"#,
        &[
            "make=[5 false 3 [1 2] [\"7\"] 0 true]",
            "errors=[\"RangeError\" \"RangeError\" \"RangeError\" \"RangeError\"]",
            "subclass=[true 3]",
            "newTarget=[true 2]",
            "max=4294967295",
        ],
    );
}

#[test]
fn join_fast_and_fallbacks() {
    assert_lines(
        r#"
var o = { toString: function () { a.length = 1; return "O"; } };
var a = [1, -0, "s", true, null, undefined, , 2.5, o, 3, 4];
check("mutating", a.join("-"), "1-0-s-true----2.5-O--");
var b = [1, , 3];
b.length = 5;
check("holes", [b.join(), b.join("")], ["1,,3,,", "13"]);
Array.prototype[1] = "p";
check("proto", b.join(), "1,p,3,,");
delete Array.prototype[1];
try { [1, Symbol("x")].join(); check("sym", "no throw", ""); } catch (x) { check("sym", x.name, "TypeError"); }
check("bigint", [1n, 2].join(), "1,2");
var big = [];
for (var i = 0; i < 10000; i++) big.push(i & 7);
var j = big.join("");
check("big", [j.length, j.slice(0, 9)], [10000, "012345670"]);
var L = { length: 3, 0: 1, 2: 3 };
check("like", Array.prototype.join.call(L, ":"), "1::3");
check("locale", [1, "a", null].toLocaleString(), "1,a,");
"#,
        &[
            "mutating=\"1-0-s-true----2.5-O--\"",
            "holes=[\"1,,3,,\" \"13\"]",
            "proto=\"1,p,3,,\"",
            "sym=\"TypeError\"",
            "bigint=\"1,2\"",
            "big=[10000 \"012345670\"]",
            "like=\"1::3\"",
            "locale=\"1,a,\"",
        ],
    );
}

#[test]
fn unshift_fast_and_fallbacks() {
    assert_lines(
        r#"
var a = [1, , 3];
check("packed", [a.unshift("x", "y"), a], [5, ["x", "y", 1, , 3]]);
check("none", [a.unshift(), a.length], [5, 5]);
var b = [1, , 3];
Array.prototype[1] = "p";
b.unshift(0);
check("proto", [b, b.hasOwnProperty(2)], [[0, 1, "p", 3], true]);
delete Array.prototype[1];
var f = Object.freeze([1, 2]);
try { f.unshift(0); check("frozen", "no throw", ""); } catch (x) { check("frozen", [x.name, f], ["TypeError", [1, 2]]); }
var l = [1, 2];
Object.defineProperty(l, "length", { writable: false });
try { l.unshift(0); check("fixedLength", "no throw", ""); } catch (x) { check("fixedLength", x.name, "TypeError"); }
var big = [];
for (var i = 0; i < 20000; i++) big.unshift(i);
check("big", [big.length, big[0], big[19999]], [20000, 19999, 0]);
var named = [1, 2];
named.foo = 1;
check("namedSlice", [named.slice(1), named.concat([3])], [[2], [1, 2, 3]]);
named.constructor = function () { return { length: 0 }; };
named.constructor[Symbol.species] = undefined;
check("ownCtor", Array.isArray(named.slice(0)), true);
"#,
        &[
            "packed=[5 [\"x\" \"y\" 1 _ 3]]",
            "none=[5 5]",
            "proto=[[0 1 \"p\" 3] true]",
            "frozen=[\"TypeError\" [1 2]]",
            "fixedLength=\"TypeError\"",
            "big=[20000 19999 0]",
            "namedSlice=[[2] [1 2 3]]",
            "ownCtor=true",
        ],
    );
}

/// `sort` on a plain Array (dense read, prepared comparator, write in
/// place) against the same sort through a Proxy without traps, which takes
/// the general path for every read and write, on the same scenario: the
/// results, the arrays afterwards and the errors must agree.
const SORT_PRELUDE: &str = r#"
function outcome(f) {
    try { return show(f()); } catch (e) { return "threw " + e.constructor.name; }
}
// `scen(t)` gets the array to change from the comparator; `run(a)` sorts.
function both(name, make, scen) {
    var a = make(), b = make();
    var fa = outcome(function () { return scen(a, function (cmp) { return a.sort(cmp); }); });
    var pb = new Proxy(b, {});
    var fb = outcome(function () { return scen(b, function (cmp) { Array.prototype.sort.call(pb, cmp); return b; }); });
    var r = fa + " " + show(a) + " len" + a.length;
    var s = fb + " " + show(b) + " len" + b.length;
    out.push(r === s ? name + "=" + r : name + " MISMATCH " + r + " vs " + s);
}
"#;

fn assert_sort_lines(body: &str, expected: &[&str]) {
    assert_lines(&format!("{SORT_PRELUDE}{body}"), expected);
}

#[test]
fn sort_holes_undefined_stability() {
    assert_sort_lines(
        r#"
both("num", function () { return [3, 1, 2, 10, -1, 0.5]; }, function (t, run) { return run(function (x, y) { return x - y; }); });
both("holes", function () { var a = [3, undefined, , 1, , undefined, 2]; a.length = 9; return a; },
     function (t, run) { return run(function (x, y) { return x - y; }); });
both("holes-default", function () { return [3, undefined, , 1, , "b", "a", 2]; }, function (t, run) { return run(); });
both("stable", function () { var a = []; for (var i = 0; i < 40; i++) a.push({ k: i % 3, i: i }); return a; },
     function (t, run) { return run(function (x, y) { return x.k - y.k; }).map(function (o) { return o.i; }).join(","); });
both("stable-undefined-result", function () { return [5, 4, 3, 2, 1]; }, function (t, run) { return run(function () { return undefined; }); });
both("nan-result", function () { return [5, 4, 3, 2, 1, 0, 9, 8, 7, 6]; }, function (t, run) { return run(function () { return NaN; }); });
both("string-result", function () { return [3, 1, 2]; }, function (t, run) { return run(function (x, y) { return String(x - y); }); });
both("object-result", function () { return [3, 1, 2]; }, function (t, run) {
    return run(function (x, y) { return { valueOf: function () { return x - y; } }; });
});
both("empty", function () { return []; }, function (t, run) { return run(function () { throw 1; }); });
both("one", function () { return [7]; }, function (t, run) { return run(function () { throw 1; }); });
both("all-holes", function () { return [, , ,]; }, function (t, run) { return run(); });
var proto = [1, , 3];
Array.prototype[1] = "p";
both("proto-element", function () { return [3, , 1]; }, function (t, run) { return run(); });
delete Array.prototype[1];
both("past-dense", function () { var a = [2, 1]; a.length = 5; return a; }, function (t, run) { return run(); });
"#,
        &[
            "num=[-1 0.5 1 2 3 10] [-1 0.5 1 2 3 10] len6",
            "holes=[1 2 3 undefined undefined _ _ _ _] [1 2 3 undefined undefined _ _ _ _] len9",
            "holes-default=[1 2 3 \"a\" \"b\" undefined _ _] [1 2 3 \"a\" \"b\" undefined _ _] len8",
            "stable=\"0,3,6,9,12,15,18,21,24,27,30,33,36,39,1,4,7,10,13,16,19,22,25,28,31,34,37,2,5,8,11,14,17,20,23,26,29,32,35,38\" [[object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object] [object Object]] len40",
            "stable-undefined-result=[5 4 3 2 1] [5 4 3 2 1] len5",
            "nan-result=[5 4 3 2 1 0 9 8 7 6] [5 4 3 2 1 0 9 8 7 6] len10",
            "string-result=[1 2 3] [1 2 3] len3",
            "object-result=[1 2 3] [1 2 3] len3",
            "empty=[] [] len0",
            "one=[7] [7] len1",
            "all-holes=[_ _ _] [_ _ _] len3",
            "proto-element=[1 3 \"p\"] [1 3 \"p\"] len3",
            "past-dense=[1 2 _ _ _] [1 2 _ _ _] len5",
        ],
    );
}

#[test]
fn sort_default_order() {
    assert_sort_lines(
        r#"
both("numbers", function () { return [10, 9, 1, 100, -1, 0.5, -0, 0, 25, 1e21, NaN, Infinity, -Infinity]; },
     function (t, run) { return run(); });
both("mixed", function () { return [true, null, "null", false, 1n, 10n, 2, "", undefined, "a", "B", "é", "😀", "￿"]; },
     function (t, run) { return run(); });
both("objects", function () {
    var n = 0;
    return [{ toString: function () { n++; return "b"; } }, "a", { toString: function () { return "a"; } }, 3];
}, function (t, run) { return run().map(String).join(","); });
both("symbol", function () { return [Symbol("x"), 1]; }, function (t, run) { return run(); });
both("tostring-throws", function () {
    var armed = true;
    return [1, { toString: function () { if (armed) { armed = false; throw new RangeError(); } return "o"; } }];
}, function (t, run) { return run(); });
// ToString of objects is called again on every comparison.
var calls = 0;
var objs = [];
for (var i = 0; i < 12; i++) objs.push({ v: i % 4, toString: function () { calls++; return String(this.v); } });
objs.sort();
check("tostring-calls", calls > 12, true);
check("tostring-order", objs.map(function (o) { return o.v; }), [0, 0, 0, 1, 1, 1, 2, 2, 2, 3, 3, 3]);
"#,
        &[
            "numbers=[-1 -Infinity -0 0 0.5 1 10 100 1e+21 25 9 Infinity NaN] [-1 -Infinity -0 0 0.5 1 10 100 1e+21 25 9 Infinity NaN] len13",
            "mixed=[\"\" 1 10 2 \"B\" \"a\" false null \"null\" true \"\u{e9}\" \"\u{1f600}\" \"\u{ffff}\" undefined] [\"\" 1 10 2 \"B\" \"a\" false null \"null\" true \"\u{e9}\" \"\u{1f600}\" \"\u{ffff}\" undefined] len14",
            "objects=\"3,a,a,b\" [3 \"a\" a b] len4",
            "symbol=threw TypeError [Symbol(x) 1] len2",
            "tostring-throws=threw RangeError [1 o] len2",
            "tostring-calls=true",
            "tostring-order=[0 0 0 1 1 1 2 2 2 3 3 3]",
        ],
    );
}

#[test]
fn sort_comparator_side_effects() {
    assert_sort_lines(
        r#"
function nums() { return [5, 3, 9, 1, 7, 2, 8]; }
function once(f) { var done = false; return function (x, y) { if (!done) { done = true; f(); } return x - y; }; }
var T;
both("throws", nums, function (t, run) {
    var n = 0; return run(function (x, y) { if (++n == 4) throw new EvalError(); return x - y; });
});
both("push", nums, function (t, run) { return run(once(function () { t.push(100, 0); })); });
both("truncate", nums, function (t, run) { return run(once(function () { t.length = 2; })); });
both("truncate-zero", nums, function (t, run) { return run(once(function () { t.length = 0; })); });
both("grow-length", nums, function (t, run) { return run(once(function () { t.length = 20; })); });
both("delete", nums, function (t, run) { return run(once(function () { delete t[0]; delete t[6]; })); });
both("overwrite", nums, function (t, run) { return run(once(function () { t[1] = "x"; t[3] = {}; })); });
both("prevent-ext", nums, function (t, run) { return run(once(function () { Object.preventExtensions(t); })); });
both("prevent-ext-delete", nums, function (t, run) { return run(once(function () { delete t[2]; Object.preventExtensions(t); })); });
both("seal", nums, function (t, run) { return run(once(function () { Object.seal(t); })); });
both("freeze", nums, function (t, run) { return run(once(function () { Object.freeze(t); })); });
both("length-readonly", nums, function (t, run) {
    return run(once(function () { t.length = 3; Object.defineProperty(t, "length", { writable: false }); }));
});
both("accessor", nums, function (t, run) {
    var log = [];
    run(once(function () { Object.defineProperty(t, 2, { get: function () { return "g"; }, set: function (v) { log.push(v); }, configurable: true }); }));
    return log;
});
both("proto-setter", nums, function (t, run) {
    var log = [];
    run(once(function () {
        delete t[4];
        Object.defineProperty(Array.prototype, 4, { set: function (v) { log.push(v); }, get: function () { return "pg"; }, configurable: true });
    }));
    delete Array.prototype[4];
    return log;
});
both("proto-swap", nums, function (t, run) {
    return run(once(function () { delete t[1]; Object.setPrototypeOf(t, { 1: "q" }); }));
});
both("non-config", nums, function (t, run) {
    return run(once(function () { t.length = 9; Object.defineProperty(t, 8, { value: 0, configurable: false }); }));
});
both("nested-sort", nums, function (t, run) { return run(once(function () { t.sort(function (x, y) { return y - x; }); })); });
"#,
        &[
            "throws=threw EvalError [5 3 9 1 7 2 8] len7",
            "push=[1 2 3 5 7 8 9 100 0] [1 2 3 5 7 8 9 100 0] len9",
            "truncate=[1 2 3 5 7 8 9] [1 2 3 5 7 8 9] len7",
            "truncate-zero=[1 2 3 5 7 8 9] [1 2 3 5 7 8 9] len7",
            "grow-length=[1 2 3 5 7 8 9 _ _ _ _ _ _ _ _ _ _ _ _ _] [1 2 3 5 7 8 9 _ _ _ _ _ _ _ _ _ _ _ _ _] len20",
            "delete=[1 2 3 5 7 8 9] [1 2 3 5 7 8 9] len7",
            "overwrite=[1 2 3 5 7 8 9] [1 2 3 5 7 8 9] len7",
            "prevent-ext=[1 2 3 5 7 8 9] [1 2 3 5 7 8 9] len7",
            "prevent-ext-delete=threw TypeError [1 2 _ 1 7 2 8] len7",
            "seal=[1 2 3 5 7 8 9] [1 2 3 5 7 8 9] len7",
            "freeze=threw TypeError [5 3 9 1 7 2 8] len7",
            "length-readonly=threw TypeError [1 2 3] len3",
            "accessor=[3] [1 2 \"g\" 5 7 8 9] len7",
            "proto-setter=[7] [1 2 3 5 _ 8 9] len7",
            "proto-swap=[1 2 3 5 7 8 9] [1 2 3 5 7 8 9] len7",
            "non-config=[1 2 3 5 7 8 9 _ 0] [1 2 3 5 7 8 9 _ 0] len9",
            "nested-sort=[1 2 3 5 7 8 9] [1 2 3 5 7 8 9] len7",
        ],
    );
}

#[test]
fn sort_inconsistent_comparators_and_typed_arrays() {
    assert_sort_lines(
        r#"
function many() { var a = []; for (var i = 0; i < 50; i++) a.push((i * 37) % 50); return a; }
function perm(x) { return x.slice().sort(function (a, b) { return a - b; }).join(); }
var base = perm(many());
both("always-1", many, function (t, run) { var r = run(function () { return 1; }); return perm(r) === base; });
both("always-neg", many, function (t, run) { var r = run(function () { return -1; }); return perm(r) === base; });
var seed = 7;
both("random", many, function (t, run) {
    seed = 7;
    var r = run(function () { seed = (seed * 1103515245 + 12345) & 0x7fffffff; return (seed % 3) - 1; });
    return perm(r) === base;
});
both("asymmetric", many, function (t, run) { var r = run(function (a, b) { return a < 10 ? -1 : b - a; }); return perm(r) === base; });
var ta = new Int16Array([5, -3, 9, 0, -0, 1]);
check("typed-default", Array.from(ta.sort()), [-3, 0, 0, 1, 5, 9]);
check("typed-cmp", Array.from(new Float64Array([1.5, -0, -2, 3, 0]).sort(function (a, b) { return b - a; })), [3, 1.5, -0, 0, -2]);
check("typed-big", Array.from(new Uint8Array(many()).sort()).join(), perm(many()));
check("to-sorted", [3, , 1, undefined, 2].toSorted(), [1, 2, 3, undefined, undefined]);
check("to-sorted-cmp", [3, 1, 2].toSorted(function (x, y) { return y - x; }), [3, 2, 1]);
"#,
        &[
            "always-1=true [13 26 39 2 15 28 41 4 17 30 43 6 19 32 45 8 21 34 47 10 23 36 49 12 25 38 1 14 27 40 3 16 29 42 5 18 31 44 7 20 33 46 9 22 35 48 11 24 37 0] len50",
            "always-neg=true [0 37 24 11 48 35 22 9 46 33 20 7 44 31 18 5 42 29 16 3 40 27 14 1 38 25 12 49 36 23 10 47 34 21 8 45 32 19 6 43 30 17 4 41 28 15 2 39 26 13] len50",
            "random=true [21 0 29 26 46 34 38 8 35 37 45 13 33 32 20 43 30 42 6 24 7 16 22 44 31 17 11 18 19 48 5 25 9 40 3 4 41 27 14 12 1 28 15 10 2 36 23 49 47 39] len50",
            "asymmetric=true [0 49 48 47 46 42 38 37 36 35 34 33 30 29 26 25 24 23 22 21 20 16 11 9 7 44 31 18 5 3 40 27 14 1 12 10 8 45 32 19 6 43 17 4 41 28 15 2 39 13] len50",
            "typed-default=[-3 0 0 1 5 9]",
            "typed-cmp=[3 1.5 -0 0 -2]",
            "typed-big=\"0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31,32,33,34,35,36,37,38,39,40,41,42,43,44,45,46,47,48,49\"",
            "to-sorted=[1 2 3 undefined undefined]",
            "to-sorted-cmp=[3 2 1]",
        ],
    );
}
