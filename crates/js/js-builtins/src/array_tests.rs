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
