use std::path::Path;

use super::*;

fn run(src: &str) -> Vec<String> {
    let mut rt = Runtime::new();
    rt.eval_script(src, "t.js")
        .unwrap_or_else(|e| panic!("{e}"));
    rt.run_jobs().unwrap();
    rt.take_printed()
}

#[test]
fn syntax_errors_are_reported_before_execution() {
    let mut rt = Runtime::new();
    assert!(matches!(
        rt.eval_script("let let = 1;", "t.js"),
        Err(JsError::Syntax(_))
    ));
    assert!(matches!(
        rt.eval_module(Path::new("m.js"), "export { missing };"),
        Err(JsError::Syntax(_))
    ));
    assert_eq!(parse_module("export const x = 1;"), Ok(()));
    let Err(JsError::Syntax(msg)) = parse_script("var x =\n  ;") else {
        panic!("expected a syntax error");
    };
    assert!(msg.ends_with("(2:3)"), "{msg}");
}

#[test]
fn basics() {
    assert_eq!(run("print(1 + 2, 'a' + 1)"), ["3 a1"]);
    assert_eq!(
        run("function f(n) { return n < 2 ? n : f(n - 1) + f(n - 2); } print(f(20))"),
        ["6765"]
    );
    assert_eq!(
        run("var o = { a: 1, get b() { return this.a + 1; } }; print(o.b, Object.keys(o).join())"),
        ["2 a,b"]
    );
    assert_eq!(
        run("let [a, , b = 3, ...r] = [1, 2, undefined, 4, 5]; print(a, b, r.join())"),
        ["1 3 4,5"]
    );
}

#[test]
fn closures_classes_generators() {
    assert_eq!(
        run("function mk() { let c = 0; return () => ++c; } let k = mk(); k(); print(k())"),
        ["2"]
    );
    assert_eq!(
        run(
            "class A { #x = 1; get x() { return this.#x; } static s() { return 's'; } }
             class B extends A { constructor() { super(); this.y = 2; } }
             let b = new B(); print(b.x, b.y, B.s(), b instanceof A)"
        ),
        ["1 2 s true"]
    );
    assert_eq!(
        run(
            "function* g() { let x = yield 1; yield x * 2; } let it = g(); it.next(); print(it.next(21).value)"
        ),
        ["42"]
    );
}

#[test]
fn exceptions_and_finally() {
    assert_eq!(
        run(
            "function f() { try { throw new TypeError('x'); } catch (e) { return e.name; } finally { print('fin'); } } print(f())"
        ),
        ["fin", "TypeError"]
    );
    let mut rt = Runtime::new();
    let Err(JsError::Thrown { name, message, .. }) =
        rt.eval_script("throw new RangeError('boom')", "t.js")
    else {
        panic!("expected a throw");
    };
    assert_eq!((name.as_str(), message.as_str()), ("RangeError", "boom"));
}

#[test]
fn promises_and_async() {
    assert_eq!(
        run(
            "async function f() { await null; print('b'); return 1; } f().then(v => print('c', v)); print('a');"
        ),
        ["a", "b", "c 1"]
    );
}

#[test]
fn eval_and_with() {
    assert_eq!(
        run("var x = 1; function f() { var x = 2; return eval('x'); } print(f(), eval('x'))"),
        ["2 1"]
    );
    assert_eq!(run("var o = { p: 5 }; with (o) { print(p); }"), ["5"]);
}

#[test]
fn step_limit_stops_infinite_loops() {
    let mut rt = Runtime::new();
    rt.set_step_limit(Some(100_000));
    assert!(matches!(
        rt.eval_script("for (;;) {}", "t.js"),
        Err(JsError::Halted(_))
    ));
}

#[test]
fn deep_recursion_is_a_range_error() {
    let mut rt = Runtime::new();
    let r = rt.eval_script("function f() { return f(); } f();", "t.js");
    assert!(
        matches!(&r, Err(JsError::Thrown { name, .. }) if name == "RangeError"),
        "{r:?}"
    );
}

#[test]
fn gc_stress() {
    let mut rt = Runtime::new();
    rt.set_gc_stress(true);
    rt.eval_script(
        "var keep = [];
         for (var i = 0; i < 50; i++) { keep.push({ i: i, s: 'x' + i }); var garbage = [i, i]; }
         function* g() { var o = { v: 1 }; yield o; yield o.v; }
         var it = g(); var a = it.next().value; var b = it.next().value;
         print(keep.length, keep[49].s, a.v, b);",
        "t.js",
    )
    .unwrap();
    assert_eq!(rt.take_printed(), ["50 x49 1 1"]);
}

/// Compact objects (`docs/design-nursery.md` stage 4a): literals and
/// receivers in the compact space, read and written in place, forwarded to
/// slot-table cells by everything else, under collections at every
/// safepoint (stress, no reuse) and with verification; the results match
/// a VM without compact objects.
#[test]
fn compact_objects() {
    let src = "function P(x, y) { this.x = x; this.y = y; }
         P.prototype.sum = function () { return this.x + this.y; };
         var s = 0, keep = [], protos = { m: 3 };
         var O = function () {}; O.prototype = { k: 7, get g() { return this.k * 2; } };
         for (var i = 0; i < 300; i++) {
           var p = new P(i, 2 * i);
           var o = { a: i, b: 's' + (i % 7), c: p };
           o.d = o.a + 1;
           s += p.sum() + o.c.x + o.d + new O().g;
           if (i % 10 == 0) keep.push(o);
           if (i % 37 == 0) { o.e = 1; o.f = 2; delete o.e; }
           if (i % 41 == 0) { o[0] = 5; Object.freeze(p); p.x = -1; }
           if (i % 43 == 0) Object.defineProperty(o, 'h', { get: function () { return 1; } });
           if (i % 47 == 0) Object.setPrototypeOf(o, protos);
           var big = {}; for (var j = 0; j < 20; j++) big['k' + j] = j;
           s += big.k19 + Object.keys(big).length;
           var sp = { ...o, z: 1 }; s += sp.a;
         }
         var t = '';
         for (var k of keep) t += k.a + ',' + k.c.y + ',' + Object.keys(k).join('') + ',' + JSON.stringify(k).length + ',' + (k.m || 0) + ';';
         var wm = new WeakMap(); var key = { z: 1 }; wm.set(key, { v: 2 });
         var wr = new WeakRef(keep[1]);
         print(s, t.length, t.slice(0, 80), wm.get(key).v, wr.deref().a, keep[2] instanceof Object, String({}), 'x' in keep[3]);";
    let run_jit = |compact: bool, stress: bool, verify: bool, jit: Option<u32>| {
        let mut rt = Runtime::new();
        if let Some(t) = jit {
            rt.set_jit(true, t);
        }
        rt.vm_mut().set_compact(compact);
        rt.set_gc_stress(stress);
        rt.vm_mut().set_gc_verify(verify);
        rt.vm_mut().set_gc_nursery(Some(500));
        rt.eval_script(src, "t.js").unwrap();
        let (s, forwarded) = rt.vm().compact_stats();
        if compact {
            assert!(s.allocated > 1000 && forwarded > 10, "{s:?} {forwarded}");
        } else {
            assert_eq!(s.allocated, 0);
        }
        rt.take_printed()
    };
    let run = |compact, stress, verify| run_jit(compact, stress, verify, None);
    let expected = run(false, false, false);
    assert_eq!(run(true, false, false), expected);
    assert_eq!(run(true, true, false), expected);
    assert_eq!(run(true, false, true), expected);
    // Compiled code reading and writing compact objects in place (stage
    // 4b): compiled at once (no feedback) and after some runs.
    assert_eq!(run_jit(true, false, true, Some(0)), expected);
    assert_eq!(run_jit(true, false, true, Some(20)), expected);
    assert_eq!(run_jit(true, true, false, Some(20)), expected);
}

/// Strings, symbols and BigInts in registers, arguments, `this` and
/// suspended frames while collections run at every safepoint: the VM's
/// raw storage refers to them through its primitive table, which every
/// collection sweeps (see `docs/design-optjit.md` §16).
#[test]
fn gc_stress_primitives_in_frames() {
    let mut rt = Runtime::new();
    rt.set_gc_stress(true);
    rt.eval_script(
        "function cat(a, b) { var s = a + b; var t = s; return t; }
         var parts = [];
         for (var i = 0; i < 40; i++) { var x = cat('a' + i, 'b'); parts.push(x.length + x); }
         function* g(p) { var s = p + '!'; yield s; yield s + s; }
         var it = g('q'); var y1 = it.next().value; var y2 = it.next().value;
         var sym = Symbol('s'), big = 2n ** 70n;
         function id(v) { for (var j = 0; j < 3; j++) {} return v; }
         var same = id(sym) === sym && id(big) === big && id(big) + 1n === big + 1n;
         String.prototype.me = function () { 'use strict'; for (var j = 0; j < 3; j++) {} return this; };
         var me = 'abc'.me();
         print(parts[39], y1, y2, same, me, typeof me);",
        "t.js",
    )
    .unwrap();
    assert_eq!(rt.take_printed(), ["4a39b q! q!q! true abc string"]);
}

/// Large strings returned by built-ins and overwritten within one quantum
/// of instructions are freed at the next instruction (a safepoint sweeps
/// the primitive table), not when the quantum ends
/// (`docs/design-optjit.md` §16.17).
#[test]
fn large_builtin_strings_are_swept_soon() {
    for jit in [false, true] {
        let mut rt = Runtime::new();
        rt.set_jit(jit, 0);
        rt.eval_script(
            "function f(s) { for (var i = 0; i < 12; i++) s = s.replace('a', 'b'); return s.length; }
             var n = f('a'.repeat(400000) + 'x');",
            "t.js",
        )
        .unwrap();
        // Each intermediate string is 800 KB; without the early sweeps all
        // twelve are still in the table here.
        let bytes = rt.vm().memory_report().strings.bytes;
        assert!(bytes < 4 << 20, "jit {jit}: {bytes} string bytes");
    }
}

/// Strings, symbols and BigInts held only by heap storage (closure
/// variables) across minor and full collections, in old and young
/// environments: the primitive table keeps escaped entries until a
/// collection proves them dead (`docs/design-optjit.md` §16.5).
#[test]
fn gc_stress_primitives_in_heap() {
    for jit in [false, true] {
        let mut rt = Runtime::new();
        rt.set_jit(jit, 0);
        rt.set_gc_stress(true);
        rt.eval_script(
            "function mk(p) { var s = p + '-x', sym = Symbol(p), big = 3n ** 50n;
                              return { get() { return s + String(sym) + (big + 1n); },
                                       set(v) { s = v + '!'; } }; }
             var cs = [];
             for (var i = 0; i < 20; i++) cs.push(mk('k' + i));
             for (var r = 0; r < 5; r++) for (var i = 0; i < 20; i += 3) cs[i].set('n' + r + i);
             var out = [];
             for (var i = 0; i < 20; i += 7) out.push(cs[i].get());
             var acc = ''; function add(x) { acc += x; } for (var i = 0; i < 30; i++) add(i % 10);
             print(out.join('|'), acc.length, acc.slice(-5));",
            "t.js",
        )
        .unwrap();
        assert_eq!(
            rt.take_printed(),
            [concat!(
                "n40!Symbol(k0)717897987691852588770250|k7-xSymbol(k7)717897987691852588770250|",
                "k14-xSymbol(k14)717897987691852588770250 30 56789"
            )],
            "jit {jit}"
        );
        // Named slots, dictionary entries and elements.
        rt.eval_script(
            "var o = { a: 'x' }, d = {}, arr = [], sp = [];
             for (var i = 0; i < 30; i++) { o.a = 'a' + i; d['k' + i] = 'v' + i; arr.push('e' + i);
                                           arr[i >> 1] = 'f' + i; sp[1000 + i * 1000] = 's' + i; }
             delete d.k0; var cut = arr.splice(2, 3, 'p', 'q'); arr.pop(); arr.shift();
             print(o.a, d.k29, arr.join(''), cut.join(), sp[30000], Object.keys(d).length);",
            "t2.js",
        )
        .unwrap();
        assert_eq!(
            rt.take_printed(),
            [concat!(
                "a29 v29 f3pqf11f13f15f17f19f21f23f25f27f29e15e16e17e18e19e20e21e22e23e24e25e26e27e28 ",
                "f5,f7,f9 s29 29"
            )],
            "jit {jit}"
        );
    }
}

#[test]
fn computed_number_keys_and_string_operators() {
    // Computed keys stay Numbers (`a[i] += x` converts once per access,
    // objects once per evaluation); string `+`, comparisons and integer
    // ToString take the raw fast paths.
    let mut rt = Runtime::new();
    rt.set_gc_stress(true);
    rt.eval_script(
        "var a = [1, 2, 3]; for (var i = 0; i < 3; i++) a[i] += i;
         a[1.5] = 'x'; a[1.5] += 'y'; a[-0] += 10;
         var n = 0, o = {}, k = { toString() { n++; return 'p'; } };
         o[k] = 1; o[k] += 1;
         var s = ''; for (var i = -3; i < 3; i++) s += i + ',';
         var c = ['ab' < 'b', 'b' >= 'b', 'x' == 'x', '1' === 1, 'a' + 1e21, 1.5 + 'z',
                  -0 + 's', 'q' + 123456789012345, 2 ** 53 + ''];
         print(a.join(), a[1.5], n, o.p, s, c.join());",
        "t.js",
    )
    .unwrap();
    assert_eq!(
        rt.take_printed(),
        [
            "11,3,5 xy 2 2 -3,-2,-1,0,1,2, true,true,true,false,a1e+21,1.5z,0s,q123456789012345,9007199254740992"
        ]
    );
}

#[test]
fn gc_stress_promises() {
    let mut rt = Runtime::new();
    rt.set_gc_stress(true);
    rt.eval_script(
        "Promise.resolve(1).then(v => print('v', v));
         Promise.all([42, 'x']).then(a => print(a.join()));
         async function f() { var o = { k: 7 }; await 0; await null; return o.k; }
         f().then(v => print('f', v));",
        "t.js",
    )
    .unwrap();
    rt.run_jobs().unwrap();
    assert_eq!(rt.take_printed(), ["v 1", "42,x", "f 7"]);
}

/// Every way a script can store a reference into an existing object,
/// environment or collection, while collections run at every safepoint
/// (three minor ones for each full one) and each minor collection is
/// verified by a full marking pass: a store the write barrier missed would
/// free a reachable object (a verification panic, or a stale handle).
#[test]
fn gc_generational_store_paths() {
    let src = r#"
        var out = [];
        function churn() { for (var i = 0; i < 30; i++) { var t = [i, {i: i}]; } }
        function young(v) { return { v: v, pad: [v, v + 1] }; }
        // Holders created first: they are old by the time they are written.
        var o = { a: null }, arr = [0, 1, 2], holey = [], sparse = [];
        sparse[100000] = 0;
        var map = new Map(), set = new Set(), wm = new WeakMap(), ws = new WeakSet();
        var oldKey = {}, keys = [];
        let lex = null; var gvar = null;
        var closure = (function () { var x = null; return { set(v) { x = v; }, get() { return x; } }; })();
        class P { #f = null; static s = null; setF(v) { this.#f = v; } getF() { return this.#f; } }
        var priv = new P();
        function* gen() { var keep = []; while (true) { var v = yield keep.length; keep.push(v); if (v === 'end') return keep; } }
        var it = gen(); it.next();
        var pending; var prom = new Promise(r => { pending = r; });
        var results = [];
        function mapped(a) { arguments[0] = young('arg'); return () => a; }
        var getA = mapped(0);
        var withObj = { w: null };
        var frozenProto = {};
        var dataView = new DataView(new ArrayBuffer(8));
        churn(); churn();
        for (var i = 0; i < 40; i++) {
            o.a = young(i); o['k' + (i % 5)] = young(i); o[Symbol.for('s')] = young(i);
            Object.defineProperty(o, 'd', { value: young(i), configurable: true, writable: true });
            Object.defineProperty(o, 'acc', { get: (function (v) { return () => v; })(young(i)), configurable: true });
            arr[1] = young(i); arr.push(young(i)); holey[i * 2] = young(i); sparse[i * 7] = young(i);
            arr.splice(0, 0, young(i)); arr.length = 50; arr.sort(function () { return 0; });
            map.set('k' + (i % 3), young(i)); map.set(young(i), i); set.add(young(i));
            var k = young(i); keys.push(k); wm.set(k, young(i)); wm.set(oldKey, young(i)); ws.add(k);
            lex = young(i); gvar = young(i); globalThis.gprop = young(i);
            closure.set(young(i));
            priv.setF(young(i)); P.s = young(i);
            it.next(young(i));
            prom.then(v => results.push(v.v));
            getA = mapped(young(i));
            with (withObj) { w = young(i); }
            Object.setPrototypeOf(frozenProto, young(i));
            Object.assign(o, { as: young(i) });
            churn();
        }
        pending(young('resolved'));
        churn();
        out.push(o.a.v, o.k4.v, o[Symbol.for('s')].v, o.d.v, o.acc.v, o.as.v);
        out.push(arr[0].v, arr.length, holey[78].v, sparse[273].v, sparse.length);
        out.push(map.get('k0').v, map.size, set.size, wm.get(keys[39]).v, wm.get(oldKey).v, ws.has(keys[0]));
        out.push(lex.v, gvar.v, gprop.v, closure.get().v, priv.getF().v, P.s.v);
        out.push(it.next('end').value.length, getA().v, withObj.w.v, Object.getPrototypeOf(frozenProto).v);
        print(out.join(','));
    "#;
    let expected = run(src);
    let mut rt = Runtime::builder().jit(false).build();
    rt.vm_mut().set_gc_verify(true);
    rt.set_gc_stress(true);
    rt.eval_script(src, "t.js")
        .unwrap_or_else(|e| panic!("{e}"));
    rt.run_jobs().unwrap();
    assert_eq!(rt.take_printed(), expected);
    let s = rt.vm().heap_stats();
    assert!(
        s.minor_collections > 100 && s.full_collections > 30,
        "{s:?}"
    );
    let out = rt.eval("results.length + ':' + results[39]");
    assert_eq!(
        out.unwrap().as_string().map(|s| s.to_string()).as_deref(),
        Some("40:resolved")
    );
}

/// Weak collections across minor collections: entries whose key dies
/// young are removed, entries of live keys keep their values.
#[test]
fn gc_generational_weak_collections() {
    let mut rt = Runtime::builder().jit(false).build();
    rt.vm_mut().set_gc_verify(true);
    rt.eval_script(
        "var wm = new WeakMap(), live = [];
         for (var i = 0; i < 2000; i++) { var k = {i: i}; wm.set(k, {v: i}); if (i % 10 == 0) live.push(k); }",
        "t.js",
    )
    .unwrap();
    use crate::vm::vm::CollectionKind;
    let minors = rt.vm().heap_stats().minor_collections;
    rt.vm_mut().collect_garbage_of(CollectionKind::Minor);
    assert_eq!(rt.vm().heap_stats().minor_collections, minors + 1);
    let r = rt.eval(
        "var ok = live.every(k => wm.get(k).v === k.i); \
         var k2 = {}; wm.set(k2, {late: 1}); ok",
    );
    assert_eq!(r.unwrap().as_bool(), Some(true));
    rt.vm_mut().collect_garbage_of(CollectionKind::Minor);
    let r = rt.eval("wm.get(k2).late + live.length");
    assert_eq!(r.unwrap().as_number(), Some(201.0));
}

/// `OXJS_GC_GENERATIONAL=0` falls back to full collections only.
#[test]
fn gc_non_generational_fallback() {
    let mut rt = Runtime::new();
    rt.vm_mut().set_gc_generational(false);
    let s0 = rt.vm().heap_stats();
    rt.set_gc_stress(true);
    rt.eval_script(
        "var keep = []; for (var i = 0; i < 50; i++) { keep.push({ i: i }); var g = [i]; } print(keep[49].i);",
        "t.js",
    )
    .unwrap();
    assert_eq!(rt.take_printed(), ["49"]);
    let s = rt.vm().heap_stats();
    assert_eq!(s.minor_collections, s0.minor_collections);
    assert!(s.full_collections > s0.full_collections + 10);
}

/// A full collection the embedder starts and ends itself
/// (`Vm::start_full_collection`): the marking runs in steps, at the
/// safepoints and in idle steps, waits for the embedder once it is done,
/// keeps what the program stores and creates meanwhile, and frees the
/// rest.
#[test]
fn gc_full_collection_ended_by_the_embedder() {
    use std::time::{Duration, Instant};
    let mut rt = Runtime::new();
    rt.vm_mut().set_gc_incremental(Some(0));
    rt.eval(
        "var keep = [], lose = []; \
         for (var i = 0; i < 20000; i++) { keep.push({ i: i, a: [i] }); lose.push({ i: i }); } 0",
    )
    .unwrap();
    rt.vm_mut().collect_garbage();
    while rt
        .vm_mut()
        .gc_idle_step(Instant::now() + Duration::from_secs(60))
    {}
    let s0 = rt.vm().heap_stats();
    rt.eval("lose = null; 0").unwrap();
    assert!(rt.vm_mut().start_full_collection());
    assert!(rt.vm().gc_marking() && !rt.vm().gc_marking_done());
    // Starting it again changes nothing.
    assert!(rt.vm_mut().start_full_collection());
    // The program runs on: stores into objects that may be marked already,
    // new objects, references that move.
    rt.eval(
        "for (var i = 0; i < 2000; i++) { \
           keep[i].late = { i: i }; keep.push({ i: -i, a: keep[i].a }); keep[i].a = null; } 0",
    )
    .unwrap();
    assert!(rt.vm().gc_marking(), "the safepoints do not end it");
    let mut steps = 0;
    while rt
        .vm_mut()
        .gc_idle_step(Instant::now() + Duration::from_micros(100))
    {
        steps += 1;
        assert!(steps < 10_000_000, "the marking makes no progress");
    }
    assert!(rt.vm().gc_marking_done());
    assert!(!rt.vm().gc_idle_work());
    assert_eq!(rt.vm().heap_stats().full_collections, s0.full_collections);
    // Done, it still waits while the program runs.
    rt.eval("for (var i = 0; i < 500; i++) keep[i].later = [keep[i + 1]]; 0")
        .unwrap();
    assert!(rt.vm().gc_marking());
    rt.vm_mut().collect_garbage();
    assert!(!rt.vm().gc_marking());
    while rt
        .vm_mut()
        .gc_idle_step(Instant::now() + Duration::from_secs(60))
    {}
    assert!(!rt.vm().gc_idle_work());
    let s = rt.vm().heap_stats();
    assert_eq!(s.full_collections, s0.full_collections + 1);
    assert!(
        s.live + 15_000 < s0.live,
        "{} live, {} before",
        s.live,
        s0.live
    );
    let r = rt.eval(
        "var ok = keep.length === 22000; \
         for (var i = 0; i < 2000; i++) \
           ok = ok && keep[i].i === i && keep[i].late.i === i && keep[20000 + i].a[0] === i; \
         for (var i = 2000; i < 20000; i++) ok = ok && keep[i].a[0] === i; \
         for (var i = 0; i < 500; i++) ok = ok && keep[i].later[0] === keep[i + 1]; \
         ok",
    );
    assert_eq!(r.unwrap().as_bool(), Some(true));
}

/// Such a collection ends at a safepoint after all once the program
/// allocated as much as the heap held when it started (at least 256 Ki
/// cells) or 32 Ki cells after the marking was done: until it ends, every
/// new cell is kept.
#[test]
fn gc_full_collection_left_to_the_embedder_ends_when_the_program_allocates() {
    let mut rt = Runtime::new();
    rt.vm_mut().set_gc_incremental(Some(0));
    rt.eval("var keep = []; for (var i = 0; i < 1000; i++) keep.push({ i: i }); 0")
        .unwrap();
    let fulls = rt.vm().heap_stats().full_collections;
    assert!(rt.vm_mut().start_full_collection());
    rt.eval("for (var n = 0; n < 30; n++) { var t = []; for (var i = 0; i < 10000; i++) t.push({ i: i }); } 0")
        .unwrap();
    assert!(rt.vm().heap_stats().full_collections > fulls);
    // The next one waits again (ending the one in progress, if the
    // engine started its own meanwhile, starts from a known state).
    rt.vm_mut().collect_garbage();
    assert!(rt.vm_mut().start_full_collection());
    rt.eval("keep.length").unwrap();
    assert!(rt.vm().gc_marking());
    rt.vm_mut().collect_garbage();
    assert_eq!(rt.eval("keep[999].i").unwrap().as_number(), Some(999.0));
}

#[cfg(feature = "intl")]
fn run_utc(src: &str) -> Vec<String> {
    set_default_time_zone(Some("UTC"));
    run(src)
}

#[cfg(feature = "intl")]
#[test]
fn intl_namespace_and_locale() {
    assert_eq!(
        run_utc(
            "print(Object.prototype.toString.call(Intl), Intl.getCanonicalLocales(['EN-us', 'iw']).join())"
        ),
        ["[object Intl] en-US,he"]
    );
    assert_eq!(
        run_utc(
            "let l = new Intl.Locale('en', { region: 'GB', calendar: 'gregory', numeric: true });
             print(l.toString(), l.maximize().baseName, l.numeric, new Intl.Locale('und').maximize().toString())"
        ),
        ["en-GB-u-ca-gregory-kn en-Latn-GB true en-Latn-US"]
    );
    assert_eq!(
        run_utc(
            "try { new Intl.Locale('en_US'); } catch (e) { print(e.name); } try { Intl.Locale('en'); } catch (e) { print(e.name); }"
        ),
        ["RangeError", "TypeError"]
    );
    assert_eq!(
        run_utc(
            "print(Intl.supportedValuesOf('calendar').includes('gregory'), Intl.supportedValuesOf('timeZone').includes('Europe/Rome'))"
        ),
        ["true true"]
    );
}

#[cfg(feature = "intl")]
#[test]
fn intl_number_format() {
    assert_eq!(
        run_utc(
            "print(new Intl.NumberFormat('en-US').format(1234567.891),
                   new Intl.NumberFormat('de-DE', { style: 'currency', currency: 'EUR' }).format(-1234.5),
                   new Intl.NumberFormat('en-US', { style: 'percent' }).format(0.256),
                   new Intl.NumberFormat('en-US', { notation: 'compact' }).format(1234567),
                   new Intl.NumberFormat('en-US', { notation: 'scientific' }).format(123456),
                   (12345678901234567890n).toLocaleString('en-US'),
                   new Intl.NumberFormat('en', { style: 'unit', unit: 'meter', unitDisplay: 'long' }).format(2))"
        ),
        ["1,234,567.891 -1.234,50\u{a0}€ 26% 1.2M 1.235E5 12,345,678,901,234,567,890 2 meters"]
    );
    assert_eq!(
        run_utc(
            "print(new Intl.NumberFormat('en', { maximumSignificantDigits: 2 }).format('9999999999999999999999999999.5'), new Intl.NumberFormat('en').format(1e308 * 10), new Intl.NumberFormat('en').formatRange(1, 3))"
        ),
        ["10,000,000,000,000,000,000,000,000,000 ∞ 1–3"]
    );
    assert_eq!(
        run_utc(
            "try { new Intl.NumberFormat('en', { style: 'currency' }); } catch (e) { print(e.name); } try { new Intl.NumberFormat('en', { maximumFractionDigits: 101 }); } catch (e) { print(e.name); }"
        ),
        ["TypeError", "RangeError"]
    );
}

/// The plural form goes by the whole number, not by the digits before its
/// exponent. (FormatJS takes "1E4 bit" for a broken `Intl` and replaces it.)
#[cfg(feature = "intl")]
#[test]
fn intl_plurals_count_the_exponent() {
    assert_eq!(
        run_utc(
            "const f = (l, x, o) => print(new Intl.NumberFormat(l, o).format(x));
             const unit = (unit, notation, compactDisplay = 'short') =>
                 ({ style: 'unit', unit, unitDisplay: 'long', notation, compactDisplay });
             const usd = (notation, compactDisplay = 'short') =>
                 ({ style: 'currency', currency: 'USD', currencyDisplay: 'name', notation, compactDisplay });
             f('en', 1e4, unit('bit', 'scientific'));
             f('en', 1, unit('bit', 'scientific'));
             f('en', 0.1, unit('bit', 'scientific'));
             f('en', 1000, unit('meter', 'engineering'));
             f('en', 1000, usd('compact'));
             f('en', 1e6, usd('compact', 'long'));
             f('it', 1e6, unit('meter', 'compact', 'long'));
             f('ru', 21000, unit('meter', 'scientific'));
             print(new Intl.PluralRules('en', { notation: 'scientific' }).select(1e6),
                   new Intl.PluralRules('en', { notation: 'scientific' }).select(1),
                   new Intl.PluralRules('fr', { notation: 'scientific' }).select(1e6),
                   new Intl.PluralRules('fr', { notation: 'compact' }).select(1e6));"
        ),
        [
            "1E4 bits",
            "1E0 bit",
            "1E-1 bits",
            "1E3 meters",
            "1K US dollars",
            "1 million US dollars",
            "1 milione metri",
            "2,1E4 метров",
            "other one many many"
        ]
    );
}

#[cfg(feature = "intl")]
#[test]
fn intl_collator_plural_list_relative() {
    assert_eq!(
        run_utc(
            "print(['b', 'a', 'ä', 'z'].sort(new Intl.Collator('sv').compare).join(),
                   'a'.localeCompare('B'), 'a'.localeCompare('A', 'en', { sensitivity: 'base' }),
                   new Intl.PluralRules('en').select(1), new Intl.PluralRules('en', { type: 'ordinal' }).select(22),
                   new Intl.PluralRules('ar').resolvedOptions().pluralCategories.join(),
                   new Intl.ListFormat('en').format(['a', 'b', 'c']),
                   new Intl.RelativeTimeFormat('en', { numeric: 'auto' }).format(-1, 'day'))"
        ),
        ["a,b,z,ä -1 0 one two zero,one,two,few,many,other a, b, and c yesterday"]
    );
}

#[cfg(feature = "intl")]
#[test]
fn intl_date_time_format() {
    assert_eq!(
        run_utc(
            "let d = new Date(Date.UTC(1886, 4, 1, 14, 12, 47));
             print(new Intl.DateTimeFormat('en-US', { dateStyle: 'full', timeZone: 'UTC' }).format(d));
             print(new Intl.DateTimeFormat('en-US', { timeStyle: 'medium', timeZone: 'UTC', hour12: false }).format(d));
             print(new Intl.DateTimeFormat('en-US', { timeZone: 'America/New_York', hour: 'numeric', timeZoneName: 'short' }).format(0));
             print(new Intl.DateTimeFormat().resolvedOptions().timeZone, new Date(0).toString());"
        ),
        [
            "Saturday, May 1, 1886",
            "14:12:47",
            "7\u{202f}PM EST",
            "UTC Thu Jan 01 1970 00:00:00 GMT+0000 (Coordinated Universal Time)"
        ]
    );
    assert_eq!(
        run_utc(
            "print(new Temporal.PlainDate(2021, 8, 4).toLocaleString('en-US'), new Intl.DateTimeFormat('en', { timeZone: 'UTC' }).format(8.64e15))"
        ),
        ["8/4/2021 9/13/275760"]
    );
}

#[cfg(feature = "intl")]
#[test]
fn intl_segmenter_display_names_duration() {
    assert_eq!(
        run_utc(
            "let s = new Intl.Segmenter('en', { granularity: 'word' });
             print([...s.segment('Hi, you!')].filter(x => x.isWordLike).map(x => x.segment).join('|'),
                   s.segment('abc').containing(1).segment,
                   new Intl.DisplayNames('en', { type: 'region' }).of('DE'),
                   new Intl.DurationFormat('en', { style: 'long' }).format({ hours: 1, minutes: 30 }))"
        ),
        ["Hi|you abc Germany 1 hour, 30 minutes"]
    );
}

#[cfg(feature = "intl")]
#[test]
fn intl_options_robustness() {
    // Getters observe a fixed read order; abrupt completions propagate.
    assert_eq!(
        run_utc(
            "let log = [];
             new Intl.NumberFormat('en', new Proxy({}, { get(t, k) { log.push(k); } }));
             print(log.slice(0, 4).join());
             try { new Intl.DateTimeFormat('en', { get hour() { throw new Error('boom'); } }); } catch (e) { print(e.message); }
             try { new Intl.Collator('x'); } catch (e) { print(e.name); }
             print(new Intl.NumberFormat('en', { maximumFractionDigits: 100 }).format(1e-50).length > 50, new Intl.NumberFormat('en', { maximumFractionDigits: 100 }).format(Number.MIN_VALUE))"
        ),
        ["localeMatcher,numberingSystem,style,currency", "boom", "RangeError", "true 0"]
    );
}

// Interpreter fast paths (inline caches, register-direct bytecode, typed
// array and dense array shortcuts, ropes, built-in fast paths) must not
// change observable behaviour: each script's output was recorded with the
// generic paths.
#[test]
fn fast_paths_keep_semantics() {
    let cases: &[(&str, &str, &[&str])] = &[
        (
            "ic1",
            r#"function P(){ this.a=1; this.b=2; }
P.prototype.m = function(){ return this.a + this.b; };
var s=0; for (var i=0;i<1000;i++){ var p=new P(); s+=p.m(); }
print(s);
// proto mutation invalidation
var o = new P(); var r=[];
for (var i=0;i<5;i++){ if(i==2) P.prototype.m=function(){return 42;}; if(i==3) o.m=function(){return 7;}; r.push(o.m()); }
print(r.join());
// missing then added on proto
var q={}; var r2=[]; for (var i=0;i<4;i++){ if(i==2) Object.prototype.zz=5; r2.push(q.zz);} print(r2.join()); delete Object.prototype.zz;
// array length via setPrototypeOf
var x={length:3}; var arr=[1,2]; Object.setPrototypeOf(arr, null);
function L(v){return v.length;} print(L(x), L(x), L(arr), L([1,2,3,4]));
// getter on proto
class C { constructor(){ this._v=3;} get v(){ return this._v*2; } }
var t=0; for (var i=0;i<100;i++){ t+= new C().v; } print(t);
// store add transitions & frozen
function Q(){ this.x=1; this.y=2; } var qs=[]; for (var i=0;i<3;i++) qs.push(new Q()); Object.freeze(qs[2]);
"use strict"; function setx(o){ o.x = 9; return o.x; } print(setx(qs[0]), setx(qs[1]), setx(qs[2]));
// setter on proto prevents add
var log=[]; var proto={ set w(v){ log.push(v); } }; function W(){ this.w = 1; } W.prototype=proto; new W(); new W(); new W(); print(log.join());
// globals
var g1 = 1; function rg(){ return g1; } var gs=0; for (var i=0;i<10;i++){ if(i==5) g1=10; gs+=rg(); } print(gs);
globalThis.g2 = 3; function rg2(){ return g2; } print(rg2(), rg2()); delete globalThis.g2; try { rg2(); } catch(e) { print(e.name); }
let lx = 4; function rl(){ return lx; } print(rl(), rl()); lx = 6; print(rl());
const cx = 1; function wc(){ cx = 2; } try { wc(); } catch(e){ print(e.name); } try { wc(); } catch(e){ print(e.name); }
"#,
            &[
                "3000",
                "3,3,42,7,7",
                ",,5,5",
                "3 3 2 4",
                "600",
                "9 9 1",
                "1,1,1",
                "55",
                "3 3",
                "ReferenceError",
                "4 4",
                "6",
                "TypeError",
                "TypeError",
            ],
        ),
        (
            "prim",
            r#"var s="hello world"; var t=0; for (var i=0;i<100;i++){ t+=s.length + s.charCodeAt(i%11) + s.indexOf("o"); } print(t);
String.prototype.foo = function(){ return this.length*2; }; var u=0; for (var i=0;i<5;i++){ if(i==3) String.prototype.foo=function(){return 1;}; u+="ab".foo(); } print(u);
var n=0; for (var i=0;i<10;i++) n += (1.5).toFixed(1).length; print(n);
var ta = new Float64Array(10); for (var i=0;i<10;i++) ta[i]=i*1.5; var z=0; for (var i=0;i<12;i++) z+= (ta[i]||0); print(z);
var u8 = new Uint8ClampedArray(4); u8[0]=300; u8[1]=-5; u8[2]=1.5; u8[3]=2.5; print(u8.join());
var i32 = new Int32Array(3); i32[0]=4294967295; i32[1]=1e10; i32[2]=-0; print(i32.join(), Object.is(i32[2], -0));
var c = 0; for (var i = 0; i < 10; i++) { if (i < 5 || i > 8) c++; } print(c);
var b = 3 < 4 || 5; print(b); var q = (1 > 2) && 7; print(q);
"#,
            &[
                "11648",
                "14",
                "30",
                "67.5",
                "255,0,2,2",
                "-1,1410065408,0 false",
                "6",
                "true",
                "false",
            ],
        ),
        (
            "args",
            r#"function f(a,b){ return arguments.length + (arguments[0]|0) + Object.keys(arguments).join() + typeof arguments.callee; }
function g(a,b){ "use strict"; try { arguments.callee } catch(e) { return arguments.length + e.name + Object.getOwnPropertyNames(arguments).join(); } }
for (var i=0;i<3;i++) print(f(1,2,3), g(4,5));
function h(a){ arguments[0] = 9; return a; } print(h(1), h(2));
function k(){ return Math.max.apply(null, arguments); } print(k(1,5,3), k());
var arr=[1,,3]; Array.prototype[1]=7; function cnt(){ return Array.prototype.slice.call(arguments).join(); } print(cnt.apply(null, arr)); delete Array.prototype[1];
"#,
            &[
                "40,1,2function 2TypeError0,1,length,callee",
                "40,1,2function 2TypeError0,1,length,callee",
                "40,1,2function 2TypeError0,1,length,callee",
                "9 9",
                "5 -Infinity",
                "1,7,3",
            ],
        ),
        (
            "comp",
            r#"function a(x){ var y = 1; y += (x = 5, x); return y + x; } print(a(2));
function b(o){ var i = 0; var r = []; r[i] = i++; o.p = o.q = 3; return r.join()+o.p; } print(b({}));
function c(){ var s = 0; for (var i = 0; i < 5; i++) s += i; var j = 0; j++; return s + j + (j++) + j; } print(c());
function d(o){ return o.f(o = {f: function(){ return 9; }}); } print(d({f:function(){return this.tag;}, tag: 7}));
function e(x){ return x + (x = 10); } print(e(1));
function f(a, k){ a[k] = k = 3; return a.join() + k; } print(f([0,0,0,0], 1));
function g(){ var n = "3"; n++; var m = "4"; ++m; var p = {valueOf(){ print("v"); return 1; }}; p++; return n + m + p; } print(g());
function h(o){ var t = o; return t.m(1) + t.n; } print(h({m: function(v){ return this.n + v; }, n: 4}));
function k(x){ x *= 2; x -= 1; x |= 0; return x; } print(k(3.7));
let L = 1; function m(){ let q = 2; q += L; return q; } print(m());
"#,
            &[
                "11", "03", "14", "7", "11", "0,3,0,03", "v", "11", "9", "6", "3",
            ],
        ),
        (
            "num",
            r#"print(5%3, -5%3, 5%-3, -6%3, Object.is(-6%3,-0), 5.5%2, 7%0, 2**53%3, -0%5, Object.is(-0%5,-0), 1e20%7);
print(~~3.7, ~~-3.7, (4294967296+5)|0, (-1)>>>0, 1e19|0, 2147483648|0, NaN|0, Infinity|0, -2147483649|0, 3e9>>>0);
var a=[1,2,,4]; print(a.indexOf(4), a.includes(undefined), a.join(), [3,1,2].sort().join(), a.lastIndexOf(2));
Array.prototype[2]=9; print(a.indexOf(9), a.join()); delete Array.prototype[2];
"#,
            &[
                "2 -2 2 0 true 1.5 NaN 2 0 true 2",
                "3 -3 5 4294967295 -1981284352 -2147483648 0 0 2147483647 3000000000",
                "3 true 1,2,,4 1,2,3 1",
                "2 1,2,9,4",
            ],
        ),
        (
            "arr",
            r#"var a=[1,2,3,4,5]; print(a.shift(), a.pop(), a.push(9,8), a.join(), a.length);
print(a.splice(1,2).join(), a.join(), a.splice(1,0,"x","y").length, a.join(), a.splice(-1).join(), a.join());
var h=[1,,3]; print(h.shift(), h.length, 1 in h, h.join());
class MyA extends Array {} var m = MyA.from([1,2,3]); var r = m.splice(0,1); print(r instanceof MyA, r.join(), m.join());
var fz=[1,2,3]; Object.freeze(fz); try { fz.pop(); } catch(e) { print(e.name, fz.join()); }
var ne=[1,2]; Object.preventExtensions(ne); try { ne.push(3); } catch(e) { print(e.name, ne.join()); }
Object.defineProperty(Array.prototype, 3, {set(v){ print("setter", v); }, configurable: true}); var q=[0,1,2]; q.push(7); print(q.length, q.hasOwnProperty(3)); delete Array.prototype[3];
var w=[1,2,3]; Object.defineProperty(w,"length",{writable:false}); try { w.shift(); } catch(e) { print(e.name, w.join()); }
var big=[]; for (var i=0;i<10;i++) big.push(i); big.splice(2,3,"a"); print(big.join(), big.length);
"#,
            &[
                "1 5 5 2,3,4,9,8 5",
                "3,4 2,9,8 0 2,x,y,9,8 8 2,x,y,9",
                "1 2 true ,3",
                "true 1 2,3",
                "TypeError 1,2,3",
                "TypeError 1,2",
                "setter 7",
                "4 false",
                "TypeError 2,3,",
                "0,1,a,5,6,7,8,9 8",
            ],
        ),
        (
            "poly",
            r#"function A(){ this.x=1; this.y=2; } function B(){ this.y=3; this.x=4; } function C(){ this.z=0; this.x=5; }
A.prototype.m=function(){return "A"}; B.prototype.m=function(){return "B"}; C.prototype.m=function(){return "C"};
var objs=[new A(), new B(), new C(), {x:9, m:function(){return "lit"}}]; var s="";
for (var r=0;r<3;r++) for (var i=0;i<objs.length;i++){ var o=objs[i]; s+=o.x+o.m(); o.x=o.x+1; }
print(s);
for (var i=0;i<objs.length;i++){ if (i==1) B.prototype.m=function(){return "B2"}; s+=objs[i].m(); } print(s.slice(-10));
function mk(k){ var o={}; o.a=k; return o; } var t=0; for (var i=0;i<20;i++){ var o = i%2? mk(i) : {b:1, a:i}; t+=o.a; o.a=0; t+=o.a; } print(t);
"#,
            &["1A4B5C9lit2A5B6C10lit3A6B7C11lit", "litAB2Clit", "190"],
        ),
        (
            "forof",
            r#"var s=0; for (var x of [1,2,3]) s+=x; print(s);
var h=[1,,3]; Array.prototype[1]=5; var r=[]; for (var x of h) r.push(x); print(r.join()); delete Array.prototype[1];
var a=[1,2,3]; var r2=[]; for (var x of a) { r2.push(x); if (x==1) a.push(4); } print(r2.join());
var [p,q,...rest] = [7,8,9,10]; print(p,q,rest.join());
for (var [k,v] of [[1,2],[3,4]].entries()) print(k, v.join());
var it=[1,2][Symbol.iterator](); it.next(); for (var y of it) print("y",y);
Array.prototype[Symbol.iterator] = function*(){ yield 42; }; for (var z of [1,2]) print("z", z);
"#,
            &[
                "6", "1,5,3", "1,2,3,4", "7 8 9,10", "0 1,2", "1 3,4", "y 2", "z 42",
            ],
        ),
        (
            "forin",
            r#"var o={a:1,b:2,c:3}; var r=[]; for (var k in o) r.push(k); print(r.join());
var p={x:1}; var q=Object.create(p); q.y=2; q.x=3; r=[]; for (var k in q) r.push(k); print(r.join());
var a=[5,6]; a.z=1; r=[]; for (var k in a) r.push(k); print(r.join());
var d={a:1,b:2,c:3}; r=[]; for (var k in d) { r.push(k); delete d.b; } print(r.join());
Object.prototype.inh=1; r=[]; for (var k in {m:1}) r.push(k); print(r.join()); delete Object.prototype.inh;
var s=new String("ab"); r=[]; for (var k in s) r.push(k); print(r.join());
var ne={}; Object.defineProperty(ne,"h",{value:1,enumerable:false}); ne.v=2; r=[]; for (var k in ne) r.push(k); print(r.join());
"#,
            &["a,b,c", "y,x", "0,1,z", "a,c", "m,inh", "0,1", "v"],
        ),
        (
            "json",
            r#"var B = String.fromCharCode(92);
var t = '{"a":1,"b":[1,2,{"c":"x' + B + 'ny","d":-0,"e":1.5e3,"f":12345678901234567890}],"a":2,"g":"' + B + 'u0041bc","h":true,"i":null,"k":"' + B + '"q"}';
var o = JSON.parse(t); print(JSON.stringify(o), Object.is(o.b[2].d, -0), o.b[2].f, o.c);
print(JSON.stringify(JSON.parse(t, function(k,v){ return typeof v === "number" ? v+1 : v; })));
try { JSON.parse('{"a":"' + String.fromCharCode(1) + '"}'); } catch(e) { print(e.name); } try { JSON.parse('{"a":01}'); } catch(e) { print(e.name); }
var arr = JSON.parse('[{"x":1,"y":2},{"x":3,"y":4},{"y":5,"x":6}]'); print(arr.map(function(e){return Object.keys(e).join()+e.x;}).join("|"));
"#,
            &[
                "{\"a\":2,\"b\":[1,2,{\"c\":\"x\\ny\",\"d\":0,\"e\":1500,\"f\":12345678901234567000}],\"g\":\"Abc\",\"h\":true,\"i\":null,\"k\":\"\\\"q\"} true 12345678901234567000 undefined",
                "{\"a\":3,\"b\":[2,3,{\"c\":\"x\\ny\",\"d\":1,\"e\":1501,\"f\":12345678901234567000}],\"g\":\"Abc\",\"h\":true,\"i\":null,\"k\":\"\\\"q\"}",
                "SyntaxError",
                "SyntaxError",
                "x,y1|x,y3|y,x6",
            ],
        ),
        (
            "re",
            r#"/b(c)(d)?/.exec("abcde"); print(RegExp.$1, RegExp["$&"], RegExp.lastMatch, RegExp.leftContext, RegExp.rightContext, RegExp.lastParen, RegExp.input, RegExp.$2);
RegExp.input = "zz"; print(RegExp.$_, RegExp.lastMatch);
"xyz".replace(/y/, "Q"); print(RegExp["$`"], RegExp["$'"]);
"#,
            &["c bcd bcd a e d abcde d", "zz bcd", "x z"],
        ),
    ];
    for (name, src, expected) in cases {
        assert_eq!(run(src), *expected, "case {name}");
    }
}

/// Function bodies are compiled on their first call (`LazyCode`): the
/// behaviour must be that of eager compilation, for every kind of function.
#[test]
fn lazily_compiled_functions() {
    assert_eq!(
        run(r#"
function unused() { return undefinedVariable.x; }
function add(a, b = 2) { return a + b; }
var made = [1, 2, 3].map(function (i) { return function () { return i * 10; }; });
class A { constructor(x) { this.x = x; } get twice() { return this.x * 2; } static s() { return 's'; } *g() { yield this.x; } }
class B extends A { constructor() { super(7); } m() { return super.twice; } }
async function af() { return 'af'; }
const arrow = (x) => () => x + 1;
print(add.length, add.name, add(1), add.toString());
print(made.map(f => f()).join(), made[0] !== made[1]);
let b = new B(); print(b.x, b.twice, b.m(), A.s(), [...b.g()].join());
af().then(v => print(v));
print(arrow(1)(), typeof unused, unused.length);
function rec(n) { return n ? rec(n - 1) + 1 : 0 } print(rec(50));
var o = { get p() { return 'getter'; }, set p(v) { this.q = v; }, ['c' + 1]() { return 'computed'; } };
o.p = 5; print(o.p, o.q, o.c1(), o.c1.name);
function outer() { var hidden = 'closure'; return { get: () => hidden, set: (v) => { hidden = v; } }; }
var acc = outer(); acc.set('changed'); print(acc.get());
print(new Function('a', 'return function inner() { return a * 3; }')(5)());
print(eval('(function () { return function () { return "from eval"; }; })')()());
"#),
        [
            "1 add 3 function add(a, b = 2) { return a + b; }",
            "10,20,30 true",
            "7 14 14 s 7",
            "2 function 0",
            "50",
            "getter 5 computed c1",
            "changed",
            "15",
            "from eval",
            "af",
        ]
    );
}

/// Modules with the same source share their compiled code (from the
/// third load on, as scripts), while every module record keeps its own
/// environment and namespace.
#[test]
fn code_cache_reuses_module_code() {
    let mut rt = Runtime::new();
    let src = "globalThis.k = (globalThis.k || 0) + 1; export let n = globalThis.k;                export function f() { return n * 10; } export const o = {};";
    let h0 = rt.vm().code_cache_hits();
    let a = rt.load_module("a.mjs", src).unwrap();
    let b = rt.load_module("b.mjs", src).unwrap();
    assert_eq!(rt.vm().code_cache_hits(), h0);
    let c = rt.load_module("c.mjs", src).unwrap();
    assert_eq!(
        rt.vm().code_cache_hits(),
        h0 + 1,
        "the third load reuses the code"
    );
    assert_eq!(a.get_as::<f64>(&mut rt, "n").unwrap(), 1.0);
    assert_eq!(b.get_as::<f64>(&mut rt, "n").unwrap(), 2.0);
    assert_eq!(c.get_as::<f64>(&mut rt, "n").unwrap(), 3.0);
    rt.set_global("ma", a).unwrap();
    rt.set_global("mc", c).unwrap();
    assert_eq!(
        rt.eval_to_string(
            "String([ma.f(), mc.f(), ma.o !== mc.o, ma.f !== mc.f])",
            "t.js"
        )
        .unwrap(),
        "\"10,30,true,true\""
    );
}

/// Long scripts and modules (application code a reloaded frame loads
/// again) are cached on their first compilation: the second load reuses
/// the code, with its counters and JIT state.
#[test]
fn code_cache_keeps_long_sources_from_their_first_compilation() {
    let mut rt = Runtime::new();
    let pad = " ".repeat(4096);
    let script = format!("var runs = (typeof runs === 'number' ? runs : 0) + 1;{pad}");
    let h0 = rt.vm().code_cache_hits();
    rt.eval_script(&script, "a.js").unwrap();
    rt.eval_script(&script, "b.js").unwrap();
    assert_eq!(
        rt.vm().code_cache_hits(),
        h0 + 1,
        "the second load reuses the code"
    );
    assert_eq!(rt.eval_as::<f64>("runs").unwrap(), 2.0);
    let module =
        format!("globalThis.m = (globalThis.m || 0) + 1; export const v = globalThis.m;{pad}");
    let h1 = rt.vm().code_cache_hits();
    let a = rt.load_module("a.mjs", &module).unwrap();
    let b = rt.load_module("b.mjs", &module).unwrap();
    assert_eq!(rt.vm().code_cache_hits(), h1 + 1);
    assert_eq!(a.get_as::<f64>(&mut rt, "v").unwrap(), 1.0);
    assert_eq!(b.get_as::<f64>(&mut rt, "v").unwrap(), 2.0);
}

/// Scripts, `eval` code and dynamic functions with the same source reuse
/// their compiled code, without observable differences.
#[test]
fn code_cache_reuses_code_without_observable_sharing() {
    let mut rt = Runtime::new();
    let hits = |rt: &Runtime| rt.vm().code_cache_hits();
    let h0 = hits(&rt);
    rt.eval_script("var n = (typeof n === 'number' ? n : 0) + 1;", "a.js")
        .unwrap();
    rt.eval_script("var n = (typeof n === 'number' ? n : 0) + 1;", "b.js")
        .unwrap();
    assert_eq!(hits(&rt), h0, "code is cached when compiled a second time");
    rt.eval_script("var n = (typeof n === 'number' ? n : 0) + 1;", "c.js")
        .unwrap();
    assert_eq!(rt.eval_as::<f64>("n").unwrap(), 3.0);
    assert_eq!(hits(&rt), h0 + 1, "the third run reuses the code");

    // Same eval source: fresh functions each time, same code.
    let h1 = hits(&rt);
    assert_eq!(
        rt.eval_to_string(
            "var src = '(function (x) { return x + 1; })'; var fs = [];\
             for (var i = 0; i < 3; i++) fs.push(eval(src));\
             String([fs[0] !== fs[2], fs[0](1), fs[2](2)])",
            "c.js"
        )
        .unwrap(),
        "\"true,2,3\""
    );
    assert!(hits(&rt) > h1);

    // Private names visible to a direct eval belong to its class.
    assert_eq!(
        rt.eval_to_string(
            "class P { #x = 'p'; m(s) { return eval(s); } }\
             class Q { #x = 'q'; m(s) { return eval(s); } }\
             var r = [new P().m('this.#x'), new Q().m('this.#x'), new P().m('this.#x')];\
             try { new P().m.call(new Q(), 'this.#x'); r.push('no error'); } catch (e) { r.push(e.name); }\
             String(r)",
            "p.js"
        )
        .unwrap(),
        "\"p,q,p,TypeError\""
    );

    // Direct evals of the same text in strict and sloppy code differ.
    assert_eq!(
        rt.eval_to_string(
            "var s = 'typeof this';\
             function sloppy() { return eval(s); }\
             function strict() { 'use strict'; return eval(s); }\
             [sloppy(), strict(), sloppy(), strict()].join()",
            "d.js"
        )
        .unwrap(),
        "\"object,undefined,object,undefined\""
    );

    // Tagged templates have a template object per site: never shared.
    assert_eq!(
        rt.eval_to_string(
            "var last; function tag(t) { last = t; } var d = [], ind = [];\
             for (var i = 0; i < 3; i++) { eval('tag`x`'); d.push(last); (0, eval)('tag`y`'); ind.push(last); }\
             String([d[0] !== d[1] && d[1] !== d[2] && ind[1] !== ind[2], d[2] !== ind[2]])",
            "e.js"
        )
        .unwrap(),
        "\"true,true\""
    );

    // Template objects of dynamic functions are not shared either.
    assert_eq!(
        rt.eval_to_string(
            "var ts = []; for (var i = 0; i < 3; i++) ts.push(Function('return ((t) => t)`z`')());\
             String(ts[0] !== ts[1] && ts[1] !== ts[2])",
            "t.js"
        )
        .unwrap(),
        "\"true\""
    );

    // Dynamic functions: the parameter/body split is part of the key, so an
    // invalid split never reuses a valid one's code.
    assert_eq!(
        rt.eval_to_string(
            "var gs = []; for (var i = 0; i < 3; i++) gs.push(Function('a', 'return a'));\
             var r = [gs[1] !== gs[2], gs[1](4), gs[2](5)];\
             try { Function('a) { return a; } (function (', ''); r.push('no error'); } catch (e) { r.push(e.name); }\
             try { Function('/*', '*/){'); r.push('no error'); } catch (e) { r.push(e.name); }\
             String(r)",
            "f.js"
        )
        .unwrap(),
        "\"true,4,5,SyntaxError,SyntaxError\""
    );

    // Disabled: nothing is reused.
    rt.vm_mut().set_code_cache(false);
    let h2 = hits(&rt);
    rt.eval_script("var m = 1;", "g.js").unwrap();
    rt.eval_script("var m = 1;", "h.js").unwrap();
    assert_eq!(hits(&rt), h2);
}

/// RegExp objects with the same source and flags share the compiled
/// pattern; their state (`lastIndex`, realm, legacy statics) stays separate.
#[test]
fn regexp_pattern_cache() {
    assert_eq!(
        run(r#"
var a = new RegExp('(?<w>[a-z]+)([0-9])', 'gi'), b = new RegExp('(?<w>[a-z]+)([0-9])', 'gi');
print(a !== b, a.exec('xx AB1 cd2').groups.w, a.lastIndex, b.lastIndex, b.exec('Zz9')[2]);
print(new RegExp('a', 'i').test('A'), new RegExp('a').test('A'), new RegExp('a', 'i').test('A'));
var c = /q/; c.compile('[0-9]+', 'g'); print(c.source, c.flags, 'x12y3'.match(c).join());
for (var i = 0; i < 3; i++) print(new RegExp('^' + i + '$').test(String(i)));
try { new RegExp('('); } catch (e) { print(e.name); } try { new RegExp('('); } catch (e) { print(e.name); }
print(/[K]/i.test('k'), /[K]/ui.test('k'), /[^a-z]/i.test('K'), /[à-ÿ]/i.test('À'));
"#),
        [
            "true AB 6 0 9",
            "true false true",
            "[0-9]+ g 12,3",
            "true",
            "true",
            "true",
            "SyntaxError",
            "SyntaxError",
            "false true false true",
        ]
    );
}

#[test]
fn capture_stack_trace_semantics() {
    let out = run(r#"
        function AssertionError(message, ssf) {
            this.message = message;
            Error.captureStackTrace(this, ssf || AssertionError);
        }
        AssertionError.prototype = Object.create(Error.prototype);
        AssertionError.prototype.name = 'AssertionError';
        function inner() { return new AssertionError('boom'); }
        function outer() { return inner(); }
        var e = outer();
        var d = Object.getOwnPropertyDescriptor(e, 'stack');
        print(typeof d.get, typeof d.set, d.enumerable, d.configurable, 'value' in d);
        // The header is taken when the trace is captured.
        e.message = 'changed';
        var lines = e.stack.split('\n');
        print(lines[0], lines.length > 2, /^    at inner \(t\.js:\d+:\d+\)$/.test(lines[1]),
              /^    at outer /.test(lines[2]));
        print(e.stack === e.stack, e.stack.length === lines.join('\n').length);
        // Frames up to and including `ssf` are left out.
        function caller() { return (function wrap() { return new AssertionError('x', wrap); })(); }
        var f = caller();
        print(f.stack.split('\n')[1].trim().slice(0, 9));
        // Assignment replaces the value (V8's accessor stores it).
        e.stack = 'mine';
        print(e.stack, Object.keys(e).indexOf('stack'));
        // Error objects keep the trace in [[ErrorData]], with the header at
        // capture time as well; the own accessor is the same as for others.
        class E2 extends Error { constructor(m) { super(m); Error.captureStackTrace(this, E2); } }
        var g = new E2('m2');
        g.message = 'other';
        print(g.stack.split('\n')[0], Object.getOwnPropertyDescriptor(g, 'stack').get === d.get);
        Error.stackTraceLimit = 1;
        print(new AssertionError('lim').stack.split('\n').length);
        Error.stackTraceLimit = 'x';
        var h = new AssertionError('none');
        print('stack' in h, h.hasOwnProperty('stack'), h.stack);
    "#);
    assert_eq!(
        out,
        [
            "function function false true false",
            "AssertionError: boom true true true",
            "true true",
            "at caller",
            "mine -1",
            "Error: m2 true",
            "2",
            "true true undefined",
        ]
    );
}

/// `stack` as in V8 (checked against Chrome): no `Error.prototype.stack`;
/// each error has an own accessor whose shared getter and setter keep any
/// value assigned (bot-protection scripts assign objects to it).
#[test]
fn error_stack_is_an_own_accessor_as_in_v8() {
    let out = run(r#"
        function t(f) { try { return String(f()); } catch (x) { return 'throws ' + x.name; } }
        var e = new Error('m');
        var d = Object.getOwnPropertyDescriptor(e, 'stack');
        print('stack' in Error.prototype, Object.getOwnPropertyNames(e).join(),
              typeof d.get, typeof d.set, d.enumerable, d.configurable);
        print(JSON.stringify(d.get.name), d.get.length, d.set.length, 'prototype' in d.get,
              t(() => new d.get()));
        print(d.get === Object.getOwnPropertyDescriptor(new TypeError('x'), 'stack').get);
        e.stack = { a: 1 };
        print(typeof e.stack, e.stack.a, 'get' in Object.getOwnPropertyDescriptor(e, 'stack'));
        var e2 = new RangeError('r'); e2.stack = null; print(e2.stack);
        var e3 = new Error('u'); e3.stack = undefined; print(e3.stack, Object.hasOwn(e3, 'stack'));
        try { null.length; } catch (x) { print('get' in Object.getOwnPropertyDescriptor(x, 'stack')); }
        class MyE extends Error {}
        print(Object.getOwnPropertyDescriptor(new MyE('s'), 'stack').set === d.set);
        // Receivers without a trace read undefined and ignore assignments.
        print(d.get.call(1), d.get.call({}), t(() => d.set.call(1, 2)));
        var p = {}; d.set.call(p, 7); print(d.get.call(p), Object.hasOwn(p, 'stack'));
        var c = Object.create(new Error('w')); c.stack = 5; print(c.stack, Object.hasOwn(c, 'stack'));
        // The getter reads its receiver's trace.
        print(d.get.call(new Error('zz')).split('\n')[0]);
        // Frozen errors still take assignments (the value is internal).
        var ef = Object.freeze(new Error('f')); ef.stack = 'w'; print(ef.stack);
        var ed = new Error('q'); delete ed.stack; print(Object.hasOwn(ed, 'stack'), ed.stack);
        // Error.captureStackTrace defines the same accessor.
        var o = {}; Error.captureStackTrace(o);
        var od = Object.getOwnPropertyDescriptor(o, 'stack');
        print(od.get === d.get, od.enumerable, typeof o.stack);
        o.stack = 5; print(o.stack, 'get' in Object.getOwnPropertyDescriptor(o, 'stack'));
        var o5 = { stack: 'old' }; Error.captureStackTrace(o5);
        print(typeof o5.stack, o5.stack !== 'old');
        var e7 = new Error('b'); e7.stack = 'set'; Error.captureStackTrace(e7); print(e7.stack.split('\n')[0]);
        print(t(() => Error.captureStackTrace(Object.freeze({}))), t(() => Error.captureStackTrace(1)));
        var o3 = {}; Object.defineProperty(o3, 'stack', { value: 1 });
        print(t(() => Error.captureStackTrace(o3)));
        // No trace when Error.stackTraceLimit is not a number.
        Error.stackTraceLimit = 'x';
        var ez = new Error('z'); var oz = {}; Error.captureStackTrace(oz);
        print(ez.stack, Object.hasOwn(ez, 'stack'), oz.stack, Object.hasOwn(oz, 'stack'));
        ez.stack = 'later'; print(ez.stack);
        Error.stackTraceLimit = 0; print(new Error('z0').stack);
        Error.stackTraceLimit = 10;
        print(JSON.stringify(new Error('j')), Object.keys(Object.assign({}, new Error('k'))).length);
    "#);
    assert_eq!(
        out,
        [
            "false stack,message function function false true",
            "\"\" 0 1 false throws TypeError",
            "true",
            "object 1 true",
            "null",
            "undefined true",
            "true",
            "true",
            "undefined undefined undefined",
            "undefined false",
            "undefined false",
            "Error: zz",
            "w",
            "false undefined",
            "true false string",
            "5 true",
            "string true",
            "Error: b",
            "throws TypeError throws TypeError",
            "throws TypeError",
            "undefined true undefined true",
            "later",
            "Error: z0",
            "{} 0",
        ]
    );
}

#[test]
fn creating_and_throwing_errors_formats_no_traces() {
    use oxide_js_vm::stack::frames_formatted;
    let mut rt = Runtime::new();
    let start = frames_formatted();
    rt.eval_script(
        r#"
        function AssertionError(message) {
            this.message = message;
            Error.captureStackTrace(this, AssertionError);
        }
        AssertionError.prototype = Object.create(Error.prototype);
        function deep(n, f) { return n ? deep(n - 1, f) : f(); }
        var kept = [];
        for (var i = 0; i < 500; i++) {
            deep(8, function () {
                try { throw new AssertionError('a' + i); } catch (e) { kept.push(e); }
                try { null.x; } catch (e) { kept.push(e); }
                try { throw new RangeError('r'); } catch (e) { kept.push(e); }
                var o = {};
                Error.captureStackTrace(o);
                kept.push(o);
                class C extends Error { constructor() { super('c'); Error.captureStackTrace(this, C); } }
                kept.push(new C());
            });
        }
        "#,
        "t.js",
    )
    .unwrap();
    assert_eq!(frames_formatted(), start);
    let before = frames_formatted();
    rt.eval_script(
        "var n = kept.length; var e2 = kept[0], o2 = kept[3];",
        "t2.js",
    )
    .unwrap();
    assert_eq!(frames_formatted(), before);
    rt.eval_script(
        r"print(n, e2.stack.split('\n').length, o2.stack.length > 10)",
        "t3.js",
    )
    .unwrap();
    assert_eq!(frames_formatted(), before + 2);
    rt.eval_script(
        "print(e2.stack === e2.stack, o2.stack.indexOf('at deep') > 0)",
        "t4.js",
    )
    .unwrap();
    // Each trace is formatted once.
    assert_eq!(frames_formatted(), before + 2);
    assert_eq!(rt.take_printed(), ["2500 11 true", "true true"]);
}

#[test]
fn allocation_fast_paths_keep_semantics() {
    // `apply` with mapped arguments reads the parameters' current values.
    assert_eq!(
        run("function g() { return [].join.call(arguments, ','); }
             function f(a, b) { a = 5; arguments[1] = 7; return g.apply(null, arguments); }
             print(f(1, 2, 3));
             function h(a) { delete arguments[0]; return g.apply(null, arguments); }
             print(h(1, 2));
             function k(a) { Object.defineProperty(arguments, 0, { get() { return 'got'; } }); return g.apply(null, arguments); }
             print(k(1), g.call(null, 'x', 'y'), Reflect.apply(g, null, [8, 9]))"),
        ["5,7,3", ",2", "got x,y 8,9"]
    );
    // Canonical numeric index strings on typed arrays.
    assert_eq!(
        run("let t = new Int8Array(4); t['1'] = 9; t['01'] = 5; t['-0'] = 6; t['1.5'] = 6; t['Infinity'] = 1;
             print(t[1], t['01'], t['-0'], t['1.5'], t.length, Object.keys(t).join())"),
        ["9 5 undefined undefined 4 0,1,2,3,01"]
    );
    // Spread over array iterators, with holes and with a replaced `next`.
    assert_eq!(
        run("let a = [1, , 3]; print([...a].length, [...a][1]);
             let p = Object.getPrototypeOf([][Symbol.iterator]()); let n = p.next;
             p.next = function () { let r = n.call(this); if (!r.done) r.value *= 2; return r; };
             print([...[1, 2]].join()); p.next = n; print([...[1, 2]].join())"),
        ["3 undefined", "2,4", "1,2"]
    );
    // String methods on null throw, with the method name.
    assert_eq!(
        run("try { String.prototype.charAt.call(null, 0) } catch (e) { print(e.message) }"),
        ["String.prototype.charAt called on null or undefined"]
    );
}

#[test]
fn not_callable_errors_name_the_callee() {
    // V8's messages: the callee's source text (cnn.com: "window.turner_getGuid
    // is not a function", where the message used to be "not a function").
    let out = run(r#"
        const m = (f) => { try { f(); } catch (e) { print(e instanceof TypeError, e.message); } };
        var window = globalThis, o = { a: { b: 1 }, f() { return {}; } };
        m(() => window.turner_getGuid());
        m(() => o.a.b(1, (2)));
        m(() => o?.a.b());
        m(() => o.a.c?.());
        m(() => o["a"].b());
        m(() => { var x = 1; x(); });
        m(() => [o.a.b(...[1])]);
        m(() => new o.a(1));
        m(() => new o.f);
        m(() => o.f().g());
        m(() => (0, o.a)());
        m(() => [1].map(5));
        m(() => { for (const x of 5) {} });
    "#);
    assert_eq!(
        out,
        [
            "true window.turner_getGuid is not a function",
            "true o.a.b is not a function",
            "true o?.a.b is not a function",
            "true o[\"a\"].b is not a function",
            "true x is not a function",
            "true o.a.b is not a function",
            "true o.a is not a constructor",
            "true o.f is not a constructor",
            "true not a function",
            "true not a function",
            "true Array.prototype.map: callback is not a function",
            "true 5 is not iterable",
        ],
        "{out:#?}"
    );
}

/// Functions of scripts under `Vm::builtin_script_prefix` (an embedder's
/// platform APIs written in JavaScript) read as native code and stay out
/// of stack traces.
#[test]
fn builtin_scripts_read_as_native_code() {
    let mut rt = Runtime::new();
    rt.vm_mut().builtin_script_prefix = Some(std::rc::Rc::from("lib:"));
    rt.eval_script(
        "var api = { query(x) { return x(); }, get size() { return 1; } };",
        "lib:platform",
    )
    .unwrap();
    rt.eval_script(
        r"
        var ts = Function.prototype.toString;
        print(ts.call(api.query), ts.call(Object.getOwnPropertyDescriptor(api, 'size').get));
        function mine() { return 2; }
        print(ts.call(mine));
        function here() { return new Error('x').stack; }
        var lines = api.query(here).split('\n');
        print(lines.length, lines[1].trim().slice(0, 7), lines.some(function (l) { return l.indexOf('lib:') >= 0; }));
        ",
        "page.js",
    )
    .unwrap();
    assert_eq!(
        rt.take_printed(),
        [
            "function query() { [native code] } function get size() { [native code] }",
            "function mine() { return 2; }",
            "3 at here false",
        ]
    );
}

/// The prototype is part of the shape (`docs/design-jsir.md` §15):
/// prototype changes through `Object.setPrototypeOf`, `__proto__`,
/// `Object.create` and class construction make warm inline caches (in
/// the interpreter and in compiled code) miss, objects whose prototypes
/// churn go to dictionary mode and keep working, and the prototype shapes
/// of dead prototypes are emptied by full collections.
#[test]
fn prototype_in_shape() {
    for jit in [false, true] {
        let mut rt = Runtime::new();
        rt.set_jit(jit, 0);
        rt.eval_script(
            "function get(o) { return o.m; }
             function call(o) { return o.m(); }
             function miss(o) { return o.zz; }
             function add(o) { o.q = 1; return o; }
             var A = { m: function () { return 'A'; } };
             var B = { m: function () { return 'B'; } };
             var out = [];
             var o = Object.create(A);
             for (var i = 0; i < 50; i++) { get(o); call(o); miss(o); }
             Object.setPrototypeOf(o, B);
             out.push(call(o), get(o) === B.m);
             o.__proto__ = A;
             out.push(call(o));
             var p = { zz: 7 };
             Object.setPrototypeOf(A, p);
             out.push(miss(o), miss(Object.create(B)));
             // Same layout, many prototypes.
             var r = '';
             for (var i = 0; i < 200; i++) {
                 var proto = { m: (function (k) { return function () { return k; }; })(i % 10) };
                 var x = Object.create(proto);
                 x.a = 1;
                 r += call(x);
             }
             out.push(r.length);
             // Prototype churn on one object (past the per-layout limit).
             var c = { a: 1, b: 2 };
             var s = 0;
             for (var i = 0; i < 300; i++) {
                 Object.setPrototypeOf(c, { m: (function (k) { return function () { return k; }; })(i) });
                 s += call(c) + get(c)() + c.a;
                 if (i % 50 == 0) add(c);
             }
             out.push(s, c.q, Object.getPrototypeOf(c).m());
             // A null prototype and back.
             var n = { m: 1 };
             for (var i = 0; i < 30; i++) miss(n);
             Object.setPrototypeOf(n, null);
             out.push(miss(n), 'zz' in n);
             Object.setPrototypeOf(n, p);
             out.push(miss(n));
             // Classes.
             class K { m() { return 'K'; } }
             class L extends K { m() { return 'L' + super.m(); } }
             var ks = [];
             for (var i = 0; i < 40; i++) ks.push(call(i % 2 ? new K() : new L()));
             Object.setPrototypeOf(L.prototype, B);
             out.push(ks.slice(0, 2).join(), call(new L()).length === 2 ? 'ok' : 'bad');
             print(out.join(' '));",
            "t.js",
        )
        .unwrap_or_else(|e| panic!("jit {jit}: {e}"));
        assert_eq!(
            rt.take_printed(),
            ["B true A 7  200 90000 1 299  false 7 LK,K ok"],
            "jit {jit}"
        );
        // The prototypes made in the loops are garbage now.
        rt.eval_script("A = B = o = p = c = n = null;", "t2.js")
            .unwrap();
        rt.vm_mut().collect_garbage();
        let (live, dead) = rt.vm().shapes.proto_shape_counts();
        assert!(
            dead >= 100,
            "jit {jit}: {live} live, {dead} emptied prototype shapes"
        );
    }
}

/// Callbacks of `map`, `filter`, `forEach`, `some`, `every`, `find`,
/// `findIndex`, `reduce` (prepared once, entered directly:
/// design-js-perf-plan.md V5 step 2), single calls through `Vm::call`
/// (proxy traps), `hasOwnProperty` absent entries and proxy trap lookups
/// keep their semantics, interpreted and compiled at once. Expected
/// output: the same script on `main` before these paths.
#[test]
fn callbacks_from_builtins_keep_semantics() {
    let src = r###"var out = [];
function log(x) { out.push(String(x)); }
function run(label, f) { try { log(label + ": " + f()); } catch (e) { log(label + " threw " + (e && e.constructor && e.constructor.name) + " " + (e && e.message)); } }
// Holes and length read once.
run("holes", () => [1, , 3, , 5].map((x, i) => x * 10 + i).join());
run("holes-filter", () => [1, , 3].filter(() => true).length);
run("proto-hole", () => { Array.prototype[1] = "P"; var r = [0, , 2].map(x => x).join(); delete Array.prototype[1]; return r; });
run("grow", () => { var a = [1, 2, 3]; var n = 0; a.forEach(x => { n++; a.push(x); }); return n + "/" + a.length; });
run("shrink", () => { var a = [1, 2, 3, 4]; var s = []; a.forEach(x => { s.push(x); a.length = 2; }); return s.join(); });
run("find-shrink", () => { var a = [1, 2, 3]; var s = []; a.find(x => { s.push(x); a.length = 1; return false; }); return s.join(); });
run("delete", () => { var a = [1, 2, 3]; var s = []; a.map((x, i) => { if (i == 0) delete a[1]; s.push(x); }); return s.join(); });
run("thisArg-obj", () => [1].map(function () { return this.t; }, { t: "T" }).join());
run("thisArg-sloppy-prim", () => [1, 2].map(function () { return typeof this; }, 5).join());
run("thisArg-sloppy-distinct", () => { var a = [1, 2].map(function () { return this; }, 5); return a[0] === a[1]; });
run("thisArg-strict-prim", () => [1].map(function () { "use strict"; return typeof this; }, 5).join());
run("thisArg-undef-sloppy", () => [1].map(function () { return this === globalThis; }).join());
run("thisArg-undef-strict", () => [1].map(function () { "use strict"; return this; }).join());
run("arrow-this", function () { return [1].map(() => this.k).join(); }.bind({ k: "K" }));
run("args", () => [7].map(function () { return arguments.length + ":" + Array.prototype.join.call(arguments, "|").slice(0, 3); }).join());
run("reduce-args", () => [1, 2].reduce(function (a, b, i, o) { return a + b + i + arguments.length + (o.length * 0); }));
run("reduce-empty", () => [].reduce((a, b) => a + b));
run("reduce-holes", () => [, , 3, , 4].reduce((a, b) => a + b));
run("throw", () => [1, 2, 3].map(x => { if (x == 2) throw new RangeError("boom" + x); return x; }));
run("throw-caught-inside", () => [1, 2].map(x => { try { throw x; } catch (e) { return e * 2; } }).join());
run("not-callable", () => [1].map(42));
run("class-ctor", () => [1].map(class C {}));
run("generator", () => [1, 2].map(function* g(x) { yield x; }).map(g => g.next().value).join());
run("async", () => [1].map(async x => x).map(p => p instanceof Promise).join());
run("bound", () => [1, 2].map(function (x) { return this.m * x; }.bind({ m: 3 })).join());
run("bound-args", () => [1].map(function (a, b, c, d) { return [a, b, c, d && d.length].join("/"); }.bind(null, "B")).join());
run("proxy", () => [1, 2].map(new Proxy(function (x) { return x + 1; }, {})).join());
run("proxy-trap", () => [1, 2].map(new Proxy(function () {}, { apply(t, th, a) { return "p" + a[0]; } })).join());
run("native", () => ["1", "2"].map(Number).join());
run("native-parseInt", () => ["10", "10", "10"].map(parseInt).join());
run("some", () => [1, 2, 3].some(x => x > 1) + "," + [].some(x => true));
run("every", () => [1, 2, 3].every(x => x > 0) + "," + [1, 2].every(x => x > 1));
run("find", () => [1, 2, 3].find(x => x == 2) + "," + [1].find(x => false));
run("findIndex", () => [1, 2, 3].findIndex(x => x == 3) + "," + [, 1].findIndex(x => x === undefined));
run("findLast", () => [1, 2, 3].findLast(x => x < 3) + "," + [1, 2, 3].findLastIndex(x => x > 5));
run("array-like", () => Array.prototype.map.call({ length: 3, 0: "a", 2: "c" }, x => x + "!").join());
run("string-this", () => Array.prototype.map.call("ab", x => x.toUpperCase()).join(""));
run("getter-elem", () => { var a = [1, 2]; Object.defineProperty(a, 0, { get() { return 9; } }); return a.map(x => x).join(); });
run("getter-throws", () => { var a = [1, 2]; Object.defineProperty(a, 1, { get() { throw new TypeError("g"); } }); return a.map(x => x).join(); });
run("species", () => { class MyA extends Array {} var m = MyA.from([1, 2, 3]).map(x => x * 2); return (m instanceof MyA) + ":" + m.join(); });
run("species-filter", () => { class MyA extends Array {} var m = MyA.from([1, 2, 3]).filter(x => x & 1); return (m instanceof MyA) + ":" + m.join(); });
run("frozen-result", () => { var a = [1, 2]; a.constructor = { [Symbol.species]: function (n) { return Object.freeze([0, 0]); } }; return a.map(x => x); });
run("nested", () => [[1, 2], [3]].map(r => r.map(x => [x].filter(y => y > 1).length).join("")).join("|"));
run("recursion", () => { function f(n) { return n ? [n].map(x => f(x - 1) + 1)[0] : 0; } return f(50); });
run("deep-recursion", () => { function f(n) { return [n].map(x => f(x + 1))[0]; } return f(0); });
run("closure-env", () => { var k = 3; return [1, 2].map(x => { let y = x * k; return () => y; }).map(g => g()).join(); });
run("modify-result", () => { var r; var a = [1, 2, 3].map((x, i, o) => { o[i + 1] = 100; return x; }); return a.join(); });
run("lazy-throw", () => [1].map(function () { return eval("1+"); }));
run("stack", () => { try { [1].map(function inner() { throw new Error("e"); }); } catch (e) { return /inner/.test(String(e.stack)); } });
// Hot loops so the callbacks are compiled and entered directly.
var a = []; for (var i = 0; i < 300; i++) a.push(i);
var tot = 0;
for (var r = 0; r < 300; r++) {
  tot += a.map(x => x + 1).length + a.filter(x => x % 3 == 0).length;
  tot += a.reduce((s, x) => s + x, 0) % 7;
  a.forEach(function (x) { if (x === 299) tot++; });
  tot += a.some(x => x > 298) ? 1 : 0;
  tot += a.every(x => x >= 0) ? 1 : 0;
  tot += a.findIndex(x => x == 150) + (a.find(x => x == 77) | 0);
  try { a.map(x => { if (x == r) throw x; return x; }); } catch (e) { tot += e; }
  tot += a.map(function (x) { "use strict"; return this === undefined ? 1 : 0; })[0];
  tot += a.map(function (x) { return this === globalThis ? 1 : 0; })[1];
  tot += a.map(function (x) { return typeof this == "object" ? 1 : 0; }, 1)[2];
  var hole = [1, , 3]; tot += hole.map(x => x).length;
  tot += a.map(x => { try { if (x == 5) throw 1; return 0; } catch (e) { return 1; } }).indexOf(1);
}
log("hot " + tot);
// hasOwnProperty misses and later additions
var RES = { key: true, ref: true };
var hits = 0;
for (var i = 0; i < 500; i++) {
  var o = { a: 1, b: 2, c: 3 };
  for (var k in o) if (Object.prototype.hasOwnProperty.call(o, k) && !RES.hasOwnProperty(k)) hits++;
  if (i == 250) RES.a = 1;
  if (i == 300) delete RES.a;
  if (i == 350) Object.prototype.b = 1;
}
log("hasOwn " + hits);
var p = {}; var q = Object.create({ z: 1 });
var ho = [];
for (var i = 0; i < 50; i++) { ho.push(p.hasOwnProperty("z") ? 1 : 0); ho.push(q.hasOwnProperty("z") ? 1 : 0); if (i == 25) { p.z = 1; q.z = 2; } }
log("hasOwn2 " + ho.join(""));
var keyed = { m: 1 }; var kk = "zz";
var kres = [];
for (var i = 0; i < 40; i++) { kres.push(keyed.hasOwnProperty(kk) ? 1 : 0); kres.push(keyed[kk] === undefined ? 0 : 1); if (i == 20) Object.prototype.zz = 5; if (i == 30) keyed.zz = 6; }
log("hasOwn3 " + kres.join(""));
// Proxy traps: data and accessor handlers, invariants.
var tgt = { a: 1 }; Object.defineProperty(tgt, "ro", { value: 2, writable: false, configurable: false });
var ph = { get(t, k) { return k === "ro" ? 3 : "g" + String(k); } };
var px = new Proxy(tgt, ph);
var pr = [];
for (var i = 0; i < 30; i++) { pr.push(px.a); if (i == 10) ph.get = function (t, k) { return "h"; }; if (i == 20) delete ph.get; }
log("proxy " + pr.join(""));
run("proxy-invariant", () => px.ro);
run("proxy-invariant2", () => { ph.get = function () { return 3; }; return px.ro; });
var ah = {}; Object.defineProperty(ah, "get", { get() { return function () { return "acc"; }; } });
log("proxy-acc " + new Proxy({}, ah).x);
run("proxy-noncallable", () => new Proxy({}, { get: 5 }).x);
run("proxy-null-trap", () => new Proxy({ x: 9 }, { get: null }).x);
delete Object.prototype.b; delete Object.prototype.zz;
print(out.join("\n"));
"###;
    let expected = r###"holes: 10,,32,,54
holes-filter: 2
proto-hole: 0,P,2
grow: 3/6
shrink: 1,2
find-shrink: 1,,
delete: 1,3
thisArg-obj: T
thisArg-sloppy-prim: object,object
thisArg-sloppy-distinct: false
thisArg-strict-prim: number
thisArg-undef-sloppy: true
thisArg-undef-strict: 
arrow-this: K
args: 3:7|0
reduce-args: 8
reduce-empty threw TypeError Reduce of empty array with no initial value
reduce-holes: 7
throw threw RangeError boom2
throw-caught-inside: 2,4
not-callable threw TypeError Array.prototype.map: callback is not a function
class-ctor threw TypeError Class constructor cannot be invoked without 'new'
generator: 1,2
async: true
bound: 3,6
bound-args: B/1/0/1
proxy: 2,3
proxy-trap: p1,p2
native: 1,2
native-parseInt: 10,NaN,2
some: true,false
every: true,false
find: 2,undefined
findIndex: 2,0
findLast: 2,-1
array-like: a!,,c!
string-this: AB
getter-elem: 9,2
getter-throws threw TypeError g
species: true:2,4,6
species-filter: true:1,3
frozen-result threw TypeError Cannot define property 0
nested: 01|1
recursion: 50
deep-recursion threw RangeError Maximum call stack size exceeded
closure-env: 3,6
modify-result: 1,100,100
lazy-throw threw SyntaxError unexpected end of input (1:3)
stack: true
hot 237450
hasOwn 1450
hasOwn2 0000000000000000000000000000000000000000000000000000111111111111111111111111111111111111111111111111
hasOwn3 00000000000000000000000000000000000000000001010101010101010101111111111111111111
proxy gagagagagagagagagagagahhhhhhhhhh111111111
proxy-invariant: 2
proxy-invariant2 threw TypeError 'get' on proxy: property is a read-only and non-configurable data property but the trap did not return its actual value
proxy-acc acc
proxy-noncallable threw TypeError get is not a function
proxy-null-trap: 9"###;
    // Deep recursion through `map` reaches the VM's 4 MiB stack limit:
    // run on a thread whose stack is larger than that (debug frames).
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(move || {
            for jit in [false, true] {
                let mut rt = Runtime::new();
                rt.set_jit(jit, 0);
                rt.eval_script(src, "t.js")
                    .unwrap_or_else(|e| panic!("jit {jit}: {e}"));
                rt.run_jobs().unwrap();
                assert_eq!(
                    rt.take_printed().join(
                        "
"
                    ),
                    expected,
                    "jit {jit}"
                );
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn sort_comparators_keep_semantics() {
    // `Array.prototype.sort` calls its comparator through the prepared
    // callback path (compiled code entered directly) and reads and writes
    // a plain Array's dense elements in place; the same sorts through a
    // Proxy without traps take the general path. Both, interpreted and
    // with every function compiled, must agree.
    let src = r###"var out = [];
function show(a) { var s = []; for (var i = 0; i < a.length; i++) s.push(i in a ? String(a[i]) : "_"); return s.join(" ") + " len" + a.length; }
function both(name, make, cmp, side) {
  var r = [];
  [false, true].forEach(function (viaProxy) {
    var a = make(), n = 0;
    var c = cmp && function (x, y) { if (side && n++ == 2) side(a); return cmp(x, y); };
    try { Array.prototype.sort.call(viaProxy ? new Proxy(a, {}) : a, c); r.push(show(a)); }
    catch (e) { r.push(e.constructor.name + " " + show(a)); }
  });
  out.push(name + (r[0] === r[1] ? ": " + r[0] : " MISMATCH " + r[0] + " vs " + r[1]));
}
function nums() { return [5, 3, 9, 1, 7, 2, 8, 6, 4, 0, 11, 10]; }
var asc = (x, y) => x - y;
both("asc", nums, asc);
both("desc", nums, function (x, y) { "use strict"; return y - x; });
both("sloppy-this", nums, function (x, y) { return this === globalThis ? x - y : 0; });
both("holes", () => [3, , undefined, 1, , 2], asc);
both("throw", nums, (x, y) => { if (x == 7) throw new TypeError("t"); return x - y; });
both("push", nums, asc, a => a.push(-1));
both("truncate", nums, asc, a => { a.length = 3; });
both("delete", nums, asc, a => { delete a[0]; });
both("freeze", nums, asc, a => Object.freeze(a));
both("bound", nums, function (x, y) { return this.k * (x - y); }.bind({ k: -1 }));
both("generic-result", nums, (x, y) => ({ valueOf() { return x - y; } }));
both("default", () => [10, 9, 1, "b", undefined, , true, null, -0], undefined);
var hot = 0;
for (var i = 0; i < 300; i++) { var a = nums(); a.sort(asc); hot += a[0] + a[11] * i; if (i == 200) Array.prototype[20] = 0; }
delete Array.prototype[20];
out.push("hot " + hot);
print(out.join("\n"));
"###;
    let expected = "asc: 0 1 2 3 4 5 6 7 8 9 10 11 len12
desc: 11 10 9 8 7 6 5 4 3 2 1 0 len12
sloppy-this: 0 1 2 3 4 5 6 7 8 9 10 11 len12
holes: 1 2 3 undefined _ _ len6
throw: TypeError 5 3 9 1 7 2 8 6 4 0 11 10 len12
push: 0 1 2 3 4 5 6 7 8 9 10 11 -1 len13
truncate: 0 1 2 3 4 5 6 7 8 9 10 11 len12
delete: 0 1 2 3 4 5 6 7 8 9 10 11 len12
freeze: TypeError 5 3 9 1 7 2 8 6 4 0 11 10 len12
bound: 11 10 9 8 7 6 5 4 3 2 1 0 len12
generic-result: 0 1 2 3 4 5 6 7 8 9 10 11 len12
default: 0 1 10 9 b null true undefined _ len9
hot 493350";
    for jit in [false, true] {
        let mut rt = Runtime::new();
        rt.set_jit(jit, 0);
        rt.eval_script(src, "t.js")
            .unwrap_or_else(|e| panic!("jit {jit}: {e}"));
        assert_eq!(rt.take_printed().join("\n"), expected, "jit {jit}");
    }
}

#[test]
fn arguments_elision_keeps_semantics() {
    // Functions whose `arguments` is only read by `.length`, `[k]` or
    // passed to `apply` get no arguments object (`LdaArgc`, `GetArgKeyed`,
    // `CallApplyArgs`); the rest keep it. Expected output: the same script
    // with `OXJS_ARGS_ELIDE=0`.
    let out = run(r#"var out = [];
function log(x) { out.push(String(x)); }
// light uses
function len() { return arguments.length; }
function idx(i) { "use strict"; return arguments[i]; }
function idx0() { return arguments[0] + arguments[1]; }
function sloppyIdxParams(a) { return arguments[0]; }          // mapped + params: not elided
function sloppyIdxAssigned(a) { a = 9; return arguments[0]; } // must be 9
function strictAssigned(a) { "use strict"; a = 9; return arguments[0]; } // must be original
function lenAssigned(a) { a = 1; return arguments.length; }
function target() { return [this && this.tag, Array.prototype.join.call(arguments, ",")].join("|"); }
function klass() { return target.apply(this, arguments); }
function klassStrict() { "use strict"; return target.apply(this, arguments); }
function oob() { return arguments[5]; }
function callee() { return arguments["callee"] === callee; }
function strictCallee() { "use strict"; try { return arguments["callee"]; } catch (e) { return e instanceof TypeError; } }
function lenKey() { return arguments["length"]; }
function symIter() { return typeof arguments[Symbol.iterator]; }
function nonApply() { var o = { apply: function (t, a) { return [t, a.length, a[0], Object.prototype.toString.call(a)].join(); } }; return o.apply(1, arguments); }
function applyNonCallable() { var o = { apply: Function.prototype.apply }; try { return o.apply(null, arguments); } catch (e) { return e instanceof TypeError; } }
function applyNative() { return Math.max.apply(Math, arguments); }
function applyClass() { class C {} try { return C.apply(null, arguments); } catch (e) { return e instanceof TypeError; } }
function arrow() { return (() => arguments[0])(); }
function nested() { return function () { return arguments.length; }(1, 2, 3) + arguments.length; }
function keyObj() { return arguments[{ toString() { return "0"; } }]; }
function withDelete() { delete arguments[0]; return arguments[0]; }
function writeIt() { arguments[0] = 5; return arguments[0]; }
function aliasOut() { var a = arguments; return a.length; }
function* gen() { yield arguments.length; yield arguments[1]; }
async function asy() { return arguments[0]; }
function evalIt() { return eval("arguments.length"); }
function defaultParam(a = arguments.length) { return a; }
function shadow() { { let arguments = [7]; return arguments[0]; } }
function tagCall() { function t(s) { return this === undefined || this === globalThis; } return arguments[0]`x`; }
function apGetter() { return arguments.length > 0 ? f2.apply(this, arguments) : 0; }
function f2(a, b) { return a * b; }
Object.prototype[7] = "proto7";
function protoIdx() { return arguments[7]; }
function negIdx() { return arguments[-1]; }
function fracIdx() { return arguments[0.5]; }

log(len()); log(len(1, 2, 3));
log(idx(1, "b")); log(idx0(3, 4)); log(sloppyIdxParams(4)); log(sloppyIdxAssigned(1));
log(strictAssigned(1)); log(lenAssigned(1, 2));
log(klass.call({ tag: "T" }, 1, 2, 3)); log(klassStrict.call({ tag: "S" }, "x"));
log(new klass(4, 5) instanceof klass);
log(oob(1)); log(callee()); log(strictCallee()); log(lenKey(1, 2)); log(symIter());
log(nonApply(8, 9)); log(applyNonCallable(1)); log(applyNative(1, 7, 3)); log(applyClass());
log(arrow(11)); log(nested(1)); log(keyObj("k")); log(withDelete(1)); log(writeIt(1)); log(aliasOut(1, 2));
var g = gen(1, 2); log(g.next().value); log(g.next().value);
log(evalIt(1, 2, 3)); log(defaultParam(undefined, 2)); log(shadow());
log(tagCall(function (s) { return typeof s; }));
log(apGetter(6, 7)); log(protoIdx()); log(negIdx(1)); log(fracIdx(1));
for (var i = 0; i < 200; i++) { if (klass.call({ tag: i }, i) !== i + "|" + i) throw new Error("jit " + i); if (idx0(i, 1) !== i + 1) throw new Error("idx0"); if (len(i, i) !== 2) throw new Error("len"); }
asy(42).then(function (v) { log(v); print(out.join("\n")); });
"#);
    assert_eq!(
        out.join(
            "
"
        ),
        r#"0
3
b
7
4
9
1
2
T|1,2,3
S|x
true
undefined
true
true
2
function
1,2,8,[object Arguments]
true
7
true
11
4
k
undefined
5
2
2
2
3
2
7
object
42
proto7
undefined
undefined
42"#
    );
}

#[test]
fn using_declarations_dispose_in_reverse_order() {
    // A hot function (compiled by the JIT tiers) with `using` in a loop
    // body, an early exit and a throw.
    assert_eq!(
        run(
            "let log = [];
             function res(n) { return { [Symbol.dispose]() { log.push(n); } }; }
             function f(i) {
               using a = res('a' + i), b = res('b' + i);
               if (i % 3 == 0) return i;
               { using c = res('c'); if (i % 3 == 1) throw new Error('x'); }
               return -i;
             }
             let s = 0;
             for (let i = 0; i < 3000; i++) { try { s += f(i); } catch (e) { s += 1; } }
             print(s, log.length, log.slice(0, 7).join());
             try {
               using x = { [Symbol.dispose]() { throw 1; } };
               using y = { [Symbol.dispose]() { throw 2; } };
               throw 3;
             } catch (e) {
               print(e instanceof SuppressedError, e.error, e.suppressed.error, e.suppressed.suppressed);
             }
             for (using r of [res('r1'), null, res('r2')]) { if (r) log.push('in'); }
             print(log.slice(-4).join());"
        ),
        ["-1000 8000 b0,a0,c,b1,a1,c,b2", "true 1 2 3", "in,r1,in,r2"]
    );
}

#[test]
fn await_using_declarations() {
    assert_eq!(
        run("let log = [];
             (async () => {
               {
                 using s = { [Symbol.dispose]() { log.push('sync'); } };
                 await using a = { async [Symbol.asyncDispose]() { log.push('async'); } };
                 await using n = null;
                 await using w = { [Symbol.dispose]() { log.push('wrapped'); } };
                 log.push('body');
               }
               log.push('after');
             })().then(() => print(log.join()));"),
        ["body,wrapped,async,sync,after"]
    );
}

/// `o["name"]` with a string literal that spells an identifier compiles as
/// `o.name`: the same property, getters, stores, updates, `delete`,
/// optional chains, calls with `this`, `arguments`, typed arrays' numeric
/// strings (`"NaN"`, `"Infinity"` stay keyed), compiled and interpreted.
#[test]
fn string_literal_members_are_named_accesses() {
    let src = r#"
        var log = [];
        var o = { get x() { log.push('get'); return 1; }, set x(v) { log.push('set' + v); }, y: 2, $_a1: 3, '1a': 4 };
        var r = [];
        for (var i = 0; i < 3000; i++) {
          r[0] = o["x"]; o["x"] = 5; o["y"]++; r[1] = o["$_a1"] + o["1a"];
          r[2] = "abc"["length"]; r[3] = (function () { return arguments["length"]; })(1, 2);
          r[4] = o?.["y"]; r[5] = null?.["y"]; r[6] = ({ m() { return this; } })["m"]() !== undefined;
        }
        print(r.join(), o.y, log.length, log[1]);
        delete o["y"];
        print('y' in o, o["__proto__"] === Object.prototype);
        var ta = new Float64Array(2);
        ta["NaN"] = 5; ta["Infinity"] = 6; ta["foo"] = 7;
        print(ta.NaN, ta.Infinity, ta.foo, Object.keys(ta).join());
        class A { m() { return 1; } }
        class B extends A { m() { return super["m"]() + 1; } }
        print(new B()["m"]());
        try { undefined["x"]; } catch (e) { print(e instanceof TypeError); }
        "use strict";
        var f = Object.freeze({ k: 1 });
        (function () { "use strict"; try { f["k"] = 2; print('no'); } catch (e) { print(e instanceof TypeError); } })();
    "#;
    for jit in [false, true] {
        let mut rt = Runtime::new();
        rt.set_jit(jit, 0);
        rt.eval_script(src, "t.js")
            .unwrap_or_else(|e| panic!("jit {jit}: {e}"));
        assert_eq!(
            rt.take_printed(),
            [
                "1,7,3,2,3002,,true 3002 6000 set5",
                "false true",
                "undefined undefined 7 0,1,foo",
                "2",
                "true",
                "true"
            ],
            "jit {jit}"
        );
    }
}

/// GetIterator's shortcut for plain Arrays (`Vm::array_values_iterator`)
/// gives way as soon as anything in the iteration protocol is replaced.
#[test]
fn array_iteration_shortcut_follows_the_protocol() {
    assert_eq!(
        run(
            "var a = [1, 2, 3]; print([...a].join(), [0, ...a, 4].length); \
             var [x, , y] = a; print(x, y); for (var v of a) print(v); \
             var h = [1, , 3]; print([...h].length, 1 in [...h]); \
             Array.prototype[1] = 'p'; print([...h].join()); delete Array.prototype[1];"
        ),
        ["1,2,3 5", "1 3", "1", "2", "3", "3 true", "1,p,3"]
    );
    assert_eq!(
        run(
            "var a = [1, 2]; a[Symbol.iterator] = function* () { yield 'own'; }; print([...a].join()); \
             class B extends Array { *[Symbol.iterator]() { yield 'sub'; } } print([...B.from([1])].join()); \
             var s = Array.prototype[Symbol.iterator]; \
             Array.prototype[Symbol.iterator] = function* () { yield 'proto'; }; print([...[1, 2]].join()); \
             Array.prototype[Symbol.iterator] = s; print([...[1, 2]].join()); \
             var ip = Object.getPrototypeOf([][Symbol.iterator]()), n = ip.next; \
             ip.next = function () { return { done: true }; }; print([...[1, 2]].length); \
             ip.next = n; print([...[1, 2]].length); \
             Object.defineProperty(Array.prototype, Symbol.iterator, { get() { print('getter'); return s; }, configurable: true }); \
             print([...[7]].join());"
        ),
        ["own", "sub", "proto", "1,2", "0", "2", "getter", "7"]
    );
}
