//! Differential tests: every script runs in the interpreter and with the
//! JIT (compiling on first execution and after a few iterations), and the
//! results must agree.

use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use oxide_js_vm::eval::ScriptError;
use oxide_js_vm::vm::HostHooks;
use oxide_js_vm::{Halt, Throw, Value, Vm};

use crate::{Jit, JitBackend, JitStats};

mod escape;
mod exceptions;
mod frames;
mod ic;
mod inlining;
mod jsir;
mod slots;

fn new_vm() -> Vm {
    let mut vm = Vm::new(HostHooks {
        init_realm: oxide_js_builtins::init_realm,
        print: None,
    });
    let realm = vm.create_realm();
    vm.realm = realm;
    vm
}

/// A VM with a JIT compiling after `threshold` calls / iterations.
fn jit_vm(threshold: u32) -> (Vm, Rc<Jit>) {
    let mut vm = new_vm();
    let jit = Rc::new(Jit::new().expect("JIT supported on this host"));
    assert!(
        jit.enable_inline_objects(&vm),
        "object layout checks failed"
    );
    vm.set_jit(Some(jit.clone() as Rc<dyn JitBackend>), threshold);
    (vm, jit)
}

/// The script's completion value as a comparable string.
fn show(vm: &mut Vm, r: Result<Value, ScriptError>) -> String {
    match r {
        Ok(Value::String(s)) => format!("string {s}"),
        Ok(Value::Object(o)) => {
            let v = Value::Object(o);
            match vm.to_string(&v) {
                Ok(s) => format!("object {s}"),
                Err(_) => "object".to_owned(),
            }
        }
        Ok(v) => format!("{v:?}"),
        Err(ScriptError::Syntax(m)) => format!("syntax error {m}"),
        Err(ScriptError::Throw(Throw::Halt(h))) => format!("halt {h:?}"),
        Err(ScriptError::Throw(Throw::Value(v))) => match vm.to_string(&v) {
            Ok(s) => format!("throw {s}"),
            Err(_) => "throw".to_owned(),
        },
    }
}

fn eval(vm: &mut Vm, src: &str) -> String {
    let realm = vm.realm;
    let r = vm.eval_script_in(src, realm);
    show(vm, r)
}

/// Runs `src` interpreted and with the JIT at several thresholds; returns
/// the (common) result and the JIT statistics of the eager run.
fn check(src: &str) -> (String, JitStats) {
    let expected = eval(&mut new_vm(), src);
    let mut stats = JitStats::default();
    for threshold in [0, 3] {
        let (mut vm, jit) = jit_vm(threshold);
        let got = eval(&mut vm, src);
        assert_eq!(got, expected, "threshold {threshold}, script:\n{src}");
        if threshold == 0 {
            stats = jit.stats();
        }
    }
    // The optimizing tier, forced (every function on its first baseline
    // entry) and after a few iterations.
    for (threshold, opt) in [(0, 0), (3, 2), (8, 20), (8, 21)] {
        let (got, _) = eval_opt(src, threshold, opt);
        assert_eq!(
            got, expected,
            "threshold {threshold}, optimizing threshold {opt}, script:\n{src}"
        );
    }
    // The template baseline (design-template-baseline.md S2): with the
    // shared stubs and with the plain helpers, alone and with the
    // optimizing tier on top (forced and after a few iterations).
    for (threshold, stubs, opt) in [
        (0, true, None),
        (3, true, None),
        (0, false, None),
        (0, true, Some(0)),
        (3, false, Some(2)),
    ] {
        let got = eval_tpl(src, threshold, stubs, opt, false);
        assert_eq!(
            got, expected,
            "template baseline, threshold {threshold}, stubs {stubs}, optimizing threshold {opt:?}, script:\n{src}"
        );
    }
    // Every function compiled by the template baseline on a worker (§9.1).
    let got = eval_tpl(src, 3, true, Some(5), true);
    assert_eq!(
        got, expected,
        "template baseline on a worker, script:\n{src}"
    );
    (expected, stats)
}

/// Runs `src` with the template baseline (`stubs`: the shared stubs in
/// its helper table; `opt`: the optimizing tier's threshold; `worker`:
/// every function compiled in the background).
fn eval_tpl(src: &str, threshold: u32, stubs: bool, opt: Option<u32>, worker: bool) -> String {
    let mut vm = new_vm();
    let jit = Rc::new(Jit::new().expect("JIT supported on this host"));
    assert!(jit.enable_inline_objects(&vm));
    jit.set_template_sync_max(Some(true), Some(stubs), worker.then_some(0));
    jit.set_background(worker);
    jit.set_opt(opt);
    vm.set_jit(Some(jit.clone() as Rc<dyn JitBackend>), threshold);
    eval(&mut vm, src)
}

/// A VM with the JIT and its optimizing tier.
fn opt_vm(threshold: u32, opt: u32) -> (Vm, Rc<Jit>) {
    let mut vm = new_vm();
    let jit = Rc::new(Jit::new().expect("JIT supported on this host"));
    assert!(jit.enable_inline_objects(&vm));
    jit.set_opt(Some(opt));
    // The threshold as given, whatever the size of the code: the scripts
    // of the tests run for a few thousand iterations.
    jit.set_opt_size_step(0);
    // An odd optimizing threshold also compiles in the background.
    jit.set_background(opt % 2 == 1 && threshold > 0);
    vm.set_jit(Some(jit.clone() as Rc<dyn JitBackend>), threshold);
    (vm, jit)
}

/// Runs `src` with the optimizing tier; returns the result and the
/// (optimized compilations, deopts) of the run.
fn eval_opt(src: &str, threshold: u32, opt: u32) -> (String, (usize, u64)) {
    let (mut vm, jit) = opt_vm(threshold, opt);
    let before = jit.opt_stats().1;
    let got = eval(&mut vm, src);
    let (c, d) = jit.opt_stats();
    (got, (c, d - before))
}

/// `check`, and the optimizing tier compiled something (forced); returns
/// the result and the (compilations, deopts) of the forced run.
fn check_opt(src: &str) -> (String, (usize, u64)) {
    let (r, _) = check(src);
    let (got, st) = eval_opt(src, 0, 0);
    assert_eq!(got, r);
    assert!(st.0 > 0, "nothing was optimized:\n{src}");
    (r, st)
}

fn check_compiled(src: &str) -> String {
    let (r, stats) = check(src);
    assert!(stats.functions > 0, "nothing was compiled:\n{src}");
    r
}

#[test]
fn layout_matches() {
    assert!(crate::rt::layout_ok());
    assert!(crate::supported());
}

#[test]
fn moves_constants_and_arguments() {
    let r = check_compiled(
        "function f(a, b, c) { var x = a; var y = x; var s = 'str'; var u; \
         var n = null; var t = true, g = false; var big = 1e300; \
         return [x, y, b, c, s, u, n, t, g, big, 12, -3].join(); } \
         f(1, 'two') + '|' + f({toString() { return 'o'; }}, 2, 3, 4)",
    );
    assert_eq!(
        r,
        "string 1,1,two,,str,,,true,false,1e+300,12,-3|o,o,2,3,str,,,true,false,1e+300,12,-3"
    );
}

#[test]
fn number_arithmetic() {
    let r = check_compiled(
        "function f(a, b) { return [a + b, a - b, a * b, a / b, a % b, -a, +a, a ** 2]; } \
         var out = []; \
         var vals = [0, -0, 1, -1, 2.5, -7, 7, 3, 1e10, -1e10, NaN, Infinity, -Infinity, 2147483647, -2147483648, 4294967296]; \
         for (var x of vals) for (var y of vals) out.push(f(x, y).map(v => Object.is(v, -0) ? '-0' : String(v)).join(' ')); \
         out.join(';').length + ':' + out[17] + ':' + out[200]",
    );
    assert!(r.starts_with("string "), "{r}");
}

#[test]
fn remainder_edge_cases() {
    check_compiled(
        "function rem(a, b) { return a % b; } var r = []; \
         for (var p of [[7, 3], [-7, 3], [7, -3], [-6, 3], [-0, 5], [0, 5], [5, 0], [6.5, 2], [2147483647, 2], [1, 2147483647], [4294967297, 7]]) { \
           var v = rem(p[0], p[1]); r.push(Object.is(v, -0) ? '-0' : String(v)); } r.join()",
    );
}

#[test]
fn bitwise_and_shifts() {
    let r = check_compiled(
        "function f(a, b) { return [a & b, a | b, a ^ b, a << b, a >> b, a >>> b, ~a, a | 0, a >>> 0, a & 255, a << 33]; } \
         var vals = [0, -0, 1, -1, 31, 32, 33, 2.9, -2.9, 2147483647, 2147483648, -2147483649, 4294967295, 4294967296, 1e20, -1e20, 9.3e18, NaN, Infinity, -Infinity]; \
         var out = []; for (var x of vals) for (var y of vals) out.push(f(x, y).join(' ')); \
         out.join(';')",
    );
    assert!(r.contains("-2147483648"), "{r}");
}

#[test]
fn comparisons_and_fused_jumps() {
    check_compiled(
        "function c(a, b) { var r = ''; \
           if (a < b) r += 'lt '; if (a > b) r += 'gt '; if (a <= b) r += 'le '; if (a >= b) r += 'ge '; \
           if (a == b) r += 'eq '; if (a != b) r += 'ne '; if (a === b) r += 'seq '; if (a !== b) r += 'sne '; \
           r += (a < b) + ' ' + (a === b); return r; } \
         var vals = [0, -0, 1, -1, NaN, Infinity, '1', 'a', null, undefined, true]; var out = []; \
         for (var x of vals) for (var y of vals) out.push(c(x, y)); out.join(';')",
    );
}

#[test]
fn loops_and_truthiness() {
    check_compiled(
        "function count(n) { var s = 0; for (var i = 0; i < n; i++) { s += i; } return s; } \
         function dw(n) { var i = 0; do { i += 2; } while (i < n); return i; } \
         function wt(v) { var k = 0; while (v) { k++; v = v > 1 ? v - 1 : 0; } return k; } \
         function truthy(v) { return v ? 1 : 0; } \
         var t = [0, -0, NaN, 1, '', 'x', null, undefined, {}, [], true, false, 0n, 1n, Symbol()].map(truthy).join(''); \
         count(10000) + ' ' + dw(101) + ' ' + wt(50) + ' ' + t + ' ' + (function () { var x = 5; if (!x) return 'no'; return !!x; })()",
    );
}

#[test]
fn unary_operators() {
    check_compiled(
        "function u(a) { var b = a; b++; var c = a; c--; return [b, c, -a, +a, ~a, !a, typeof a]; } \
         [0, -0, 1.5, -1, NaN, 2147483648, 1e20, '3', 'x', null, undefined, true, 10n] \
           .map(v => u(v).map(String).join(' ')).join(';')",
    );
}

#[test]
fn strings_and_generic_paths() {
    check_compiled(
        "function f(n) { var s = ''; for (var i = 0; i < n; i++) { s = s + i + ','; } return s; } \
         function g(a, b) { return a + b; } \
         f(20) + g('a', 1) + g(1, 'b') + g(1n, 2n) + g([1], {})",
    );
}

#[test]
fn properties_and_shape_changes() {
    // The property sites see one shape, then others (a guard failure in
    // compiled code), then a dictionary-mode object.
    check_compiled(
        "function getx(o) { return o.x; } function setx(o, v) { o.x = v; return o; } \
         var s = 0; var a = {x: 1}; \
         for (var i = 0; i < 50; i++) s += getx(a); \
         a.y = 2; for (var i = 0; i < 50; i++) s += getx(a); \
         var b = {y: 1, x: 10}; for (var i = 0; i < 50; i++) s += getx(b); \
         delete a.y; for (var i = 0; i < 50; i++) s += getx(a); \
         var p = Object.create({x: 100}); s += getx(p); \
         var d = {}; for (var i = 0; i < 2000; i++) d['k' + i] = i; d.x = 1000; s += getx(d); \
         for (var i = 0; i < 20; i++) setx(a, i); s += a.x; \
         var arr = []; for (var i = 0; i < 100; i++) arr[i] = i * 2; var t = 0; \
         for (var i = 0; i < arr.length; i++) t += arr[i]; \
         s + ' ' + t + ' ' + getx('str') + ' ' + getx([1, 2, 3])",
    );
}

#[test]
fn getters_setters_and_calls() {
    check_compiled(
        "var o = { get v() { return this._v * 2; }, set v(x) { this._v = x; }, _v: 1 }; \
         function run() { var s = 0; for (var i = 0; i < 100; i++) { o.v = i; s += o.v; s += Math.max(i, 50); } return s; } \
         function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); } \
         run() + ' ' + fib(20) + ' ' + [3, 1, 2].sort((a, b) => a - b).join() + ' ' + \
         [1, 2, 3].map(function (x) { return x * this.k; }, {k: 3}).join()",
    );
}

#[test]
fn closures_and_globals() {
    check_compiled(
        "var g = 0; let lex = 1; function make() { var c = 0; return function () { c++; g++; lex++; return c; }; } \
         var f = make(); for (var i = 0; i < 100; i++) f(); \
         f() + ' ' + g + ' ' + lex",
    );
}

#[test]
fn exceptions_from_helpers() {
    check_compiled(
        "function bad(o) { return o.x.y; } \
         function inner(n) { var r = 0; for (var i = 0; i < n; i++) { try { r += bad(i % 3 ? {x: {y: i}} : null); } catch (e) { r += 1000; } } return r; } \
         function outer() { try { bad(undefined); } catch (e) { return e instanceof TypeError; } } \
         function fin() { var log = ''; for (var i = 0; i < 3; i++) { try { if (i == 1) throw new Error('x' + i); log += 'a'; } catch (e) { log += e.message; } finally { log += 'f'; } } return log; } \
         function thrower(v) { if (v > 5) throw v; return v; } \
         function uncaught() { var s = 0; for (var i = 0; i < 10; i++) s += thrower(i); return s; } \
         var u; try { uncaught(); } catch (e) { u = e; } \
         inner(30) + ' ' + outer() + ' ' + fin() + ' ' + u",
    );
}

#[test]
fn uncaught_exception_and_errors() {
    let (r, _) =
        check("function f(a) { return a.b.c; } for (var i = 0; i < 10; i++) f({b: {c: 1}}); f({})");
    assert!(r.starts_with("throw TypeError"), "{r}");
    let (r, _) = check("'use strict'; function f() { undeclared = 1; } f()");
    assert!(r.starts_with("throw ReferenceError"), "{r}");
}

#[test]
fn recursion_depth() {
    let (r, _) = check(
        "function down(n) { return n == 0 ? 0 : 1 + down(n - 1); } \
         function inf(n) { return inf(n + 1) + 1; } \
         var e; try { inf(0); } catch (x) { e = x instanceof RangeError; } down(5000) + ' ' + e",
    );
    assert_eq!(r, "string 5000 true");
}

#[test]
fn generators_and_async_functions_are_compiled() {
    // Compiled code leaves at every suspension and resumes after it; a
    // call still creates the generator / promise.
    let (r, stats) = check(
        "function* gen(n) { for (var i = 0; i < n; i++) { var x = yield i; if (x) i += x; } return 'end'; }
         var s = 0; for (var v of gen(100)) s += v;
         var g = gen(10), log = []; log.push(g.next().value, g.next(3).value, g.next().value);
         log.push(g.return(7).value, g.next().done);
         var fins = 0; function* inner() { try { yield 1; yield 2; } finally { fins++; } }
         function* outer() { var r = yield* inner(); yield 3; }
         for (var k = 0; k < 30; k++) { var t = 0; for (var v of outer()) t += v; } log.push(t);
         var it = outer(); it.next(); log.push(it.return(9).value);
         function* thrower() { try { yield 1; } catch (e) { yield 'caught ' + e; } }
         var th = thrower(); th.next(); log.push(th.throw('x').value);
         var order = [];
         async function af(x) { order.push('a' + x); var y = await x; order.push('b' + y); return y * 2; }
         var ps = []; for (var j = 0; j < 20; j++) ps.push(af(j)); order.push('sync');
         async function* ag() { yield 1; yield await 2; }
         var agi = ag(); agi.next().then(function (r) { order.push('ag' + r.value); });
         Promise.all(ps).then(function (v) { order.push('sum' + v.reduce(function (a, b) { return a + b; })); });
         [s, log.join('/'), fins, typeof af(1).then, order.length].join()",
    );
    assert_eq!(r, "string 4950,0/4/5/7/true/6/9/caught x,31,function,22");
    assert!(stats.functions >= 3);
}

#[test]
fn gc_during_jit_execution() {
    let src = "function build(n) { var head = null; for (var i = 0; i < n; i++) { head = {v: i, next: head, s: 'k' + i}; } return head; } \
               function sum(l) { var s = 0; while (l) { s += l.v; l = l.next; } return s; } \
               var keep = build(300); var junk = 0; \
               for (var r = 0; r < 20; r++) { junk += sum(build(50)); } \
               sum(keep) + ' ' + junk + ' ' + keep.next.next.s";
    let expected = eval(&mut new_vm(), src);
    let (mut vm, jit) = jit_vm(0);
    vm.set_gc_stress(true);
    let got = eval(&mut vm, src);
    assert_eq!(got, expected);
    assert!(jit.stats().functions > 0);
}

#[test]
fn interrupt_stops_a_compiled_loop() {
    let (mut vm, jit) = jit_vm(0);
    let flag = vm.interrupt_handle();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        flag.store(true, Ordering::Relaxed);
    });
    let r = eval(
        &mut vm,
        "function spin() { var i = 0; for (;;) { i = (i + 1) | 0; } } spin()",
    );
    t.join().expect("timer thread");
    assert_eq!(r, format!("halt {:?}", Halt::Interrupted));
    assert!(jit.stats().functions > 0);
    // The VM stays usable.
    vm.interrupt_handle().store(false, Ordering::Relaxed);
    assert_eq!(eval(&mut vm, "1 + 1"), "2");
}

#[test]
fn interrupt_stops_compiled_recursion() {
    // No loops: only the per-call safepoint can notice the interrupt.
    let (mut vm, jit) = jit_vm(0);
    let flag = vm.interrupt_handle();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        flag.store(true, Ordering::Relaxed);
    });
    let r = eval(
        &mut vm,
        "function t(n) { return n < 1 ? 1 : t(n - 1) + t(n - 2); } t(60)",
    );
    t.join().expect("timer thread");
    assert_eq!(r, format!("halt {:?}", Halt::Interrupted));
    assert!(jit.stats().functions > 0);
}

#[test]
fn gc_during_compiled_recursion() {
    let src = "function tree(d) { return d == 0 ? {v: 1} : {l: tree(d - 1), r: tree(d - 1), s: 'n' + d}; }                function count(t) { return t.v ? 1 : count(t.l) + count(t.r); }                var keep = tree(8); var n = 0; for (var i = 0; i < 5; i++) n += count(tree(6));                count(keep) + ' ' + n + ' ' + keep.l.s";
    let expected = eval(&mut new_vm(), src);
    let (mut vm, _) = jit_vm(0);
    vm.set_gc_stress(true);
    assert_eq!(eval(&mut vm, src), expected);
}

#[test]
fn step_limit_applies_to_compiled_loops() {
    let (mut vm, _) = jit_vm(0);
    vm.steps_left = 100_000;
    let r = eval(&mut vm, "var i = 0; while (true) { i++; }");
    assert_eq!(r, format!("halt {:?}", Halt::StepLimit));
}

#[test]
fn compiled_code_survives_many_functions() {
    // Many distinct compiled functions (executable memory management).
    let mut src = String::new();
    for i in 0..200 {
        src.push_str(&format!("function f{i}(x) {{ return x + {i}; }}\n"));
    }
    src.push_str("var s = 0; ");
    for i in 0..200 {
        src.push_str(&format!("s += f{i}(1); "));
    }
    src.push('s');
    let (r, stats) = check(&src);
    assert_eq!(r, (200 + (0..200).sum::<i32>()).to_string());
    assert!(stats.functions > 200);
}

#[test]
fn inline_property_paths_follow_shape_and_prototype_changes() {
    check_compiled(
        "function P(x) { this.x = x; } P.prototype.get = function () { return this.x; }; \
         P.prototype.k = 5; \
         function use(o) { return o.x + o.k + o.get(); } \
         var s = 0, p = new P(1); \
         for (var i = 0; i < 60; i++) s += use(p); \
         P.prototype.k = 7; for (var i = 0; i < 60; i++) s += use(p); \
         p.k = 100; for (var i = 0; i < 60; i++) s += use(p); \
         delete p.k; for (var i = 0; i < 60; i++) s += use(p); \
         Object.setPrototypeOf(p, {k: 1, get: function () { return -1; }}); \
         for (var i = 0; i < 60; i++) s += use(p); \
         Object.defineProperty(P.prototype, 'k', {get: function () { return 1000; }}); \
         var q = new P(2); for (var i = 0; i < 60; i++) s += use(q); \
         Object.freeze(q); for (var i = 0; i < 60; i++) { q.x = 9; s += q.x; } \
         s",
    );
}

#[test]
fn polymorphic_property_sites() {
    check_compiled(
        "function getx(o) { return o.x; } function setx(o, v) { o.x = v; } \
         var objs = [{x: 1}, {a: 0, x: 2}, {b: 0, c: 0, x: 3}, {d: 0, e: 0, f: 0, x: 4}, \
                     {g: 0, x: 5}, Object.create({x: 6}), [7], function () {}]; \
         objs[6].x = 7; objs[7].x = 8; var s = 0; \
         for (var r = 0; r < 40; r++) for (var i = 0; i < objs.length; i++) { \
           setx(objs[i], getx(objs[i]) + 1); s += getx(objs[i]); } \
         s + ' ' + objs.map(getx).join()",
    );
}

#[test]
fn dense_array_fast_paths() {
    check_compiled(
        "function sum(a) { var s = 0; for (var i = 0; i < a.length + 2; i++) { var v = a[i]; s += v === undefined ? 100 : v; } return s; } \
         function fill(a, n) { for (var i = 0; i < n; i++) a[i] = i; return a; } \
         var a = fill([], 50); var t = sum(a); \
         a[70] = 1; t += sum(a); \
         delete a[3]; t += sum(a); \
         a.length = 10; t += sum(a); \
         var h = [1, , 3]; t += sum(h); \
         Array.prototype[1] = 50; t += sum(h); delete Array.prototype[1]; \
         var f = Object.freeze([1, 2, 3]); fill(f, 3); t += sum(f); \
         var o = {0: 1, 1: 2, length: 2}; t += sum(o); \
         var ta = new Int32Array(8); fill(ta, 8); t += sum(ta); \
         var g = [1, 2, 3]; Object.defineProperty(g, 1, {get: function () { return 40; }}); t += sum(g); \
         t += sum('abc'.split('')) ; t",
    );
}

#[test]
fn constructors_and_direct_calls() {
    check_compiled(
        "function A(x) { this.x = x; } \
         function B(x) { this.x = x; return {x: x * 10}; } \
         function C(x) { this.x = x; return 5; } \
         function T() { return new.target === T; } \
         class Base { constructor(v) { this.v = v; } get dbl() { return this.v * 2; } } \
         class Derived extends Base { constructor(v) { super(v + 1); this.w = v; } sum() { return this.v + this.w + this.dbl; } } \
         var s = 0; for (var i = 0; i < 80; i++) { \
           s += new A(i).x + new B(i).x + new C(i).x + (new T() ? 1 : 0) + (T() ? 1 : 0); \
           s += new Derived(i).sum(); } \
         var thrown = 0; for (var i = 0; i < 20; i++) { try { Derived(i); } catch (e) { thrown++; } } \
         s + ' ' + thrown",
    );
}

#[test]
fn equality_typeof_and_truthiness_inline() {
    check_compiled(
        "var vals = [0, -0, 1, NaN, '', 'a', 'ab', null, undefined, true, false, {}, [], Symbol.iterator, 10n, 'a' + 'b']; \
         var o = vals[11]; var out = []; \
         for (var r = 0; r < 3; r++) for (var i = 0; i < vals.length; i++) for (var j = 0; j < vals.length; j++) { \
           var a = vals[i], b = vals[j]; \
           out.push((a == b ? 1 : 0) + (a === b ? 2 : 0) + (a != b ? 4 : 0) + (a !== b ? 8 : 0) + (!a ? 16 : 0)); \
           if (r == 0 && j == 0) out.push(typeof a); } \
         out.join() + (o == o) + (o === vals[11])",
    );
}

/// Every operator the template baseline computes itself for int32 words
/// (and `===` for other kinds), with each form of right operand, alone and
/// followed by a conditional jump, on operands of every kind.
#[test]
fn operators_on_every_pair_of_kinds() {
    let r = check(
        r#"
var o = {}, sy = Symbol(), big = 10n;
var vals = [0, -0, 1, -1, 2, 31, 32, 33, 0.5, 1.5, NaN, Infinity, 2147483647, -2147483648,
  2147483648, 4294967295, undefined, null, true, false, "", "1", "ab", "a" + String("b"),
  o, {}, [1], sy, Symbol(), big, 10n * 1n, -1n, 4, Math.sqrt(16), 8 / 2, Math.sqrt(49)];
var ops = ["==", "!=", "===", "!==", "<", "<=", ">", ">=", "+", "-", "&", "|", "^", "<<", ">>", ">>>"];
function id(v) { return v; }
var h = 0;
function mix(v) {
  var t = typeof v, s = Object.is(v, -0) ? "-0" : t === "symbol" ? "sym" : t === "object" ? "obj" : String(v);
  s = t + s;
  for (var i = 0; i < s.length; i++) h = (h * 31 + s.charCodeAt(i)) % 1000003;
}
var log = [];
for (var k = 0; k < ops.length; k++) {
  var op = ops[k], src = "";
  src += "function acc(a, b) { try { return a " + op + " id(b); } catch (e) { return e.name; } }";
  src += "function reg(a, b) { var x = a, y = b; try { return x " + op + " y; } catch (e) { return e.name; } }";
  src += "function jacc(a, b) { try { if (a " + op + " id(b)) return 'T'; return 'F'; } catch (e) { return e.name; } }";
  src += "function jnot(a, b) { var n = 0; try { while (!(a " + op + " id(b))) { if (++n > 2) break; } } catch (e) { return e.name; } return n; }";
  src += "function val(a, b) { try { return a " + op + " id(b) || 'or'; } catch (e) { return e.name; } }";
  src += "function i7(a) { try { return a " + op + " 7; } catch (e) { return e.name; } }";
  src += "function i0(a) { try { return (a " + op + " 0) ? 'T' : 'F'; } catch (e) { return e.name; } }";
  src += "function a7(a) { var r = 0; try { for (var i = 0; i < 2; i++) { if (a " + op + " 7) r++; else r += 10; } } catch (e) { return e.name; } return r; }";
  src += "function im(a) { try { return a " + op + " -2147483648; } catch (e) { return e.name; } }";
  src += "return [acc, reg, jacc, jnot, val, i7, i0, im, a7];";
  var fs = new Function("id", src)(id);
  for (var i = 0; i < vals.length; i++) {
    for (var f = 5; f < 9; f++) mix(fs[f](vals[i]));
    for (var j = 0; j < vals.length; j++) for (var f = 0; f < 5; f++) mix(fs[f](vals[i], vals[j]));
  }
  log.push(op + h);
}
log.join(" ")
"#,
    );
    assert!(r.0.starts_with("string =="), "{}", r.0);
}

#[test]
fn keyed_access_agrees_with_reflect() {
    // `o[k]` in warm code against `Reflect.get`, before and after changes
    // that a cached answer must notice.
    let r = check(
        r#"
var bad = [], n = 0;
function get(o, k) { return o[k]; }
function put(o, k, v) { "use strict"; try { o[k] = v; return true; } catch (e) { return e.name; } }
function same(what, o, ks) {
  for (var j = 0; j < 30; j++) for (var i = 0; i < ks.length; i++) {
    var a = get(o, ks[i]), b = typeof o === "object" || typeof o === "function" ? Reflect.get(o, ks[i]) : Object(o)[ks[i]];
    n++;
    if (!Object.is(a, b)) { bad.push(what + ":" + String(ks[i])); return; }
  }
}
var len = ["len", "gth"].join("");
var arr = [1, 2, 3], ta = new Uint8Array(5), big = new Float64Array(2);
same("array", arr, [len, "push", "nope", 0, 7]); arr.length = 1; same("array shorter", arr, [len, 0, 1]); arr[9] = 1; same("array sparse", arr, [len, 5, 9]);
same("typed", ta, [len, 0, 9, "fill"]); same("typed 2", big, [len]);
Object.defineProperty(ta, "length", { value: "own" }); same("typed own length", ta, [len]);
same("string", "hello", [len, 0, 9, "indexOf", "nope"]); same("boxed", new String("ab"), [len, 0]);
var plain = { length: "x" }; same("plain", plain, [len]); same("arguments length", (function () { return arguments; })(1, 2), [len, 0, 1, 2]);
function f() {} f.stat = 1; same("function", f, ["stat", "prototype", "name", len, "call", "caller", "nope"]);
f.stat = 2; same("function changed", f, ["stat"]); delete f.stat; same("function deleted", f, ["stat"]);
Function.prototype.late = 5; same("function late", f, ["late", "stat"]); delete Function.prototype.late; same("function not late", f, ["late"]);
function g() {} same("prototype first", g, ["prototype"]); var arrow = () => 1; same("arrow", arrow, ["prototype", "name"]);
class A { static s = 1; static get acc() { return this.s; } } class B extends A {}
same("class", A, ["s", "acc", "prototype"]); same("subclass", B, ["s", "acc"]); A.s = 7; same("class changed", B, ["s", "acc"]);
var re = /x/g; re.own = 3; same("regexp", re, ["own", "lastIndex", "source", "flags", "exec"]); re.lastIndex = 4; same("regexp moved", re, ["lastIndex"]);
var m = new Map([[1, 2]]); m.own = 1; same("map", m, ["own", "size", "get"]); same("date", new Date(0), ["getTime", "nope"]);
same("promise", Promise.resolve(1), ["then"]); same("bound", f.bind(1), ["name", len, "call"]);
var d = {}; for (var i = 0; i < 2000; i++) d["k" + i] = i; delete d.k3; delete d.k4;
var keys = ["k1", "k3", "k1999", "toString", "nope", "k" + String(7)]; same("dict", d, keys);
d.k3 = "back"; d.k1 = "new"; same("dict changed", d, keys);
Object.defineProperty(d, "ro", { value: 1, configurable: true }); Object.defineProperty(d, "ac", { get() { return 8; }, set(v) { this.k1 = v; }, configurable: true });
same("dict attributes", d, ["ro", "ac"]);
for (var i = 0; i < 30; i++) { put(d, "k" + (i + 10), "w" + i); put(d, "ac", i); }
bad.push(put(d, "ro", 2), put(d, "ac", 3), d.k1, d.k12, d.ro, put(d, "added", 1), d.added);
Object.freeze(d); bad.push(put(d, "k12", 0), put(d, "other", 0), d.k12, "other" in d);
function mapped(a, b) { arguments[0] = "z"; b = "y"; same("mapped", arguments, [0, 1, 2, 3, 9]); delete arguments[1]; same("unmapped", arguments, [0, 1, 2]); arguments[1] = 4; same("again", arguments, [0, 1]); return a + b; }
for (var i = 0; i < 5; i++) bad.push(mapped(1, 2, 3));
Object.prototype[1] = "inherited"; same("inherited element", (function (a, b) { delete arguments[1]; return arguments; })(1, 2), [0, 1, 5]); same("inherited hole", [0, , 2], [1]); delete Object.prototype[1];
var o = {}; for (var i = 0; i < 40; i++) put(o, i, i); for (var i = 0; i < 40; i += 3) put(o, i, "s" + i); put(o, 100, 1);
bad.push(Object.keys(o).length, o[39], o[38], o[100]);
var fr = Object.freeze({ 0: 1, 1: 2 }); for (var i = 0; i < 20; i++) put(fr, 0, 9); bad.push(fr[0], put(fr, 0, 9), put(fr, 2, 9));
var got = []; Object.defineProperty(Object.prototype, "3", { set(v) { got.push(v); }, configurable: true });
var q = { 0: 0, 1: 1, 2: 2 }; put(q, 3, "setter"); bad.push(got.join(), Object.keys(q).join("")); delete Object.prototype[3];
var tgt = [1, 2, 3], lie = false, px = new Proxy(tgt, { get(t, k) { return lie ? "lie" : t[k]; } });
same("proxy", px, [0, 1, 5, len, "push"]); lie = true;
function tryGet(k) { try { return px[k]; } catch (e) { return e.name; } }
for (var i = 0; i < 20; i++) tryGet(0); bad.push(tryGet(0), tryGet(len), tryGet("push")); Object.freeze(tgt); bad.push(tryGet(0), tryGet(7), tryGet(len));
n > 1000 ? bad.join("|") : "few"
"#,
    );
    assert_eq!(
        r.0,
        "string TypeError|true|3|w2|1|true|1|TypeError|TypeError|w2|false|zy|zy|zy|zy|zy|\
         41|s39|38|1|1|TypeError|TypeError|setter|012|lie|lie|lie|TypeError|lie|TypeError"
    );
}

#[test]
fn html_dda_objects_keep_their_semantics() {
    // An [[IsHTMLDDA]] object made after code was compiled.
    let src = "function f(x) { return [x == null, x == undefined, !x, typeof x, x ? 1 : 2].join(); } \
               var r = ''; for (var i = 0; i < 50; i++) r = f({}); r";
    let (mut vm, jit) = jit_vm(0);
    assert_eq!(eval(&mut vm, src), "string false,false,false,object,1");
    let dda = vm.new_object();
    vm.set_html_dda(dda);
    let g = vm.realms[vm.realm as usize].global;
    vm.define_value(g, "dda", Value::Object(dda), oxide_js_vm::shape::attrs::WC);
    assert_eq!(
        eval(&mut vm, "f(dda) + ' ' + f({})"),
        "string true,true,true,undefined,2 false,false,false,object,1"
    );
    assert!(jit.stats().functions > 0);
}

#[test]
fn gc_stress_with_constructors_and_property_paths() {
    let src = "function N(v, next) { this.v = v; this.next = next; this.s = 's' + v; } \
               N.prototype.val = function () { return this.v; }; \
               function build(n) { var h = null; for (var i = 0; i < n; i++) h = new N(i, h); return h; } \
               function walk(l) { var t = 0; while (l) { t += l.val(); l = l.next; } return t; } \
               var keep = build(100), junk = 0; \
               for (var r = 0; r < 10; r++) { var a = []; for (var i = 0; i < 30; i++) a[i] = build(5); junk += walk(a[r]); } \
               walk(keep) + ' ' + junk + ' ' + keep.next.s";
    let expected = eval(&mut new_vm(), src);
    let (mut vm, jit) = jit_vm(0);
    vm.set_gc_stress(true);
    assert_eq!(eval(&mut vm, src), expected);
    assert!(jit.stats().functions > 0);
}

#[test]
fn step_counting_matches_the_interpreter() {
    // Compiled code charges every instruction it runs, nested calls
    // included, so a step limit stops it about when the interpreter
    // stops (within a safepoint quantum).
    let src = "function g(x) { return x + 1; } function f() { var s = 0; for (var i = 0; i < 1e9; i++) s = g(s); return s; } f()";
    let run = |vm: &mut Vm| {
        vm.steps_left = 2_000_000;
        let r = eval(vm, src);
        assert_eq!(r, format!("halt {:?}", Halt::StepLimit));
    };
    run(&mut new_vm());
    let (mut vm, jit) = jit_vm(0);
    run(&mut vm);
    assert!(jit.stats().functions > 0);
    // Without a limit, a short script needs about as many steps either way.
    let count = |vm: &mut Vm| {
        vm.steps_left = 10_000_000;
        let r = eval(
            vm,
            "function g(x) { return x + 1; } var s = 0; for (var i = 0; i < 20000; i++) s = g(s); s",
        );
        assert_eq!(r, "20000");
        10_000_000 - vm.steps_left
    };
    let interp = count(&mut new_vm());
    let (mut vm, _) = jit_vm(0);
    let jit_steps = count(&mut vm);
    assert!(
        jit_steps * 20 >= interp * 19 && jit_steps * 20 <= interp * 21,
        "interpreter {interp} steps, JIT {jit_steps}"
    );
}

#[test]
fn property_paths_on_builtin_receivers() {
    // Receivers of other ordinary-property kinds (Map, Date, RegExp,
    // errors, boxed primitives, bound functions) through the same sites.
    check_compiled(
        "function m(o) { o.tag = (o.tag || 0) + 1; return o.tag + (o.size === undefined ? 0 : o.size); } \
         var rs = [new Map([[1, 2]]), new Set(), new Date(0), /x/g, new Error('e'), new Number(1), \
                   Object(Symbol()), function () {}.bind(null), Promise.resolve(1), new WeakMap(), [1, 2]]; \
         var s = 0; for (var r = 0; r < 30; r++) for (var i = 0; i < rs.length; i++) s += m(rs[i]); \
         var mp = new Map(); for (var i = 0; i < 100; i++) { mp.set(i, i * 2); s += mp.get(i) + mp.size; } \
         s + ' ' + /x/g.lastIndex + ' ' + rs[3].lastIndex + ' ' + rs[10].length",
    );
}

#[test]
fn background_compilation_installs_code() {
    let src = "function f(a, b) { return a * b + 1; } var s = 0; for (var i = 0; i < 20000; i++) s = (s + f(i, 3)) | 0; s";
    let expected = eval(&mut new_vm(), src);
    let (mut vm, jit) = jit_vm(5);
    jit.set_background(true);
    assert_eq!(eval(&mut vm, src), expected);
    // The interpreter kept running while the workers compiled; once the
    // results are in, the VM picks them up.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        assert_eq!(eval(&mut vm, src), expected);
        let st = jit.stats();
        assert!(st.functions > 0);
        if st.ready == st.functions {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "background compilation never finished"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn large_functions_compile_without_optimizations() {
    // A large function (300+ instructions) is compiled in the background
    // without Cranelift's optimization passes: same results.
    let mut body = String::new();
    for k in 0..60 {
        body.push_str(&format!(
            "s = (s + o.a[i % 3] * {k} + g(i, {k})) | 0; if (s & {k}) {{ t += o.b; }} "
        ));
    }
    let src = format!(
        "function g(x, y) {{ return x ^ y; }} var o = {{ a: [1, 2, 3], b: 'x' }};          function big(n) {{ var s = 0, t = ''; for (var i = 0; i < n; i++) {{ {body} }} return s + t.length; }}          var r = 0; for (var j = 0; j < 30; j++) r = (r + big(50)) | 0; r"
    );
    let expected = eval(&mut new_vm(), &src);
    let (mut vm, jit) = jit_vm(5);
    jit.set_background(true);
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        assert_eq!(eval(&mut vm, &src), expected);
        let st = jit.stats();
        if st.ready == st.functions && st.instructions >= 300 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "background compilation never finished"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(eval(&mut vm, &src), expected);
}

#[test]
fn feedback_omitted_paths_still_work() {
    // Warm with dense arrays and native callees only: the compiled code
    // leaves out the typed-array and inline-call paths; a typed array and
    // a bytecode callee arriving afterwards take the VM path, same results.
    let src = "function f(a, g) { var s = 0; for (var i = 0; i < a.length; i++) { a[i] = a[i] + 1; s += a[i] + g(i); } return s; }                var plain = [1, 2, 3, 4], r = 0;                for (var k = 0; k < 300; k++) r = (r + f(plain, Math.abs)) | 0;                var ta = new Float64Array([1.5, 2.5, 3.5]);                for (var k = 0; k < 50; k++) r = (r + f(ta, function (x) { return x * 2; })) | 0;                r + ' ' + ta[0] + ' ' + plain[3]";
    let expected = eval(&mut new_vm(), src);
    let (mut vm, jit) = jit_vm(40);
    assert_eq!(eval(&mut vm, src), expected);
    assert!(jit.stats().functions > 0, "nothing was compiled");
}

#[test]
fn uncompiled_callees_run_nested() {
    // Callees that stay interpreted (`with` makes their names dynamic) and
    // getters, called from compiled code: results, exceptions and `this`
    // must match the interpreter.
    check_compiled(
        "function dyn(o, x) { with (o) { return a + x; } }          function thrower(n) { with ({}) { if (n % 7 == 3) throw new Error('e' + n); return n; } }          var o = { a: 10, get g() { with (this) { return a * 2; } } };          function run() { var s = 0, errs = '';            for (var i = 0; i < 50; i++) {              s += dyn(o, i) + o.g;              try { s += thrower(i); } catch (e) { errs += e.message; }            } return s + ' ' + errs; }          run() + ' ' + run()",
    );
    // Deep recursion alternating between compiled and interpreted frames.
    check_compiled(
        "function a(n) { return n <= 0 ? 0 : 1 + b(n - 1); }          function b(n) { with ({}) { return n <= 0 ? 0 : 1 + a(n - 1); } }          var r; try { r = a(20000); } catch (e) { r = e instanceof RangeError; }          String(a(500)) + ' ' + typeof r",
    );
}

#[test]
fn closure_prototypes_are_created_on_first_use() {
    let mut vm = new_vm();
    let realm = vm.realm;
    let f = |vm: &mut Vm, src: &str| match vm.eval_script_in(src, realm) {
        Ok(Value::Object(o)) => o,
        r => panic!("{src}: {:?}", r.map(|_| ())),
    };
    for src in [
        "(function () {})",
        "(function* () {})",
        "(async function* () {})",
    ] {
        let o = f(&mut vm, src);
        assert!(vm.prototype_pending(o), "{src}");
    }
    for src in [
        "var g = function () {}; g.prototype; g",
        "var g = function () {}; new g(); g",
        "var g = function () {}; ({}) instanceof g; g",
        "var g = function () {}; Object.keys(g); g",
        "var g = function () {}; g.x = 1; g",
        "var g = function () {}; 'prototype' in g; g",
        "var g = function () {}; Object.create(g).prototype; g",
        "var g = function () {}; g.prototype = {}; g",
    ] {
        let o = f(&mut vm, src);
        assert!(!vm.prototype_pending(o), "{src}");
    }
    // Reading `length` and `name` keeps it pending.
    let o = f(
        &mut vm,
        "var g = function abc(a, b) {}; g.length + g.name; g",
    );
    assert!(vm.prototype_pending(o));
}

#[test]
fn lazy_closure_prototypes_keep_their_semantics() {
    let r = check(
        "var out = [];
         function t(x) { out.push(JSON.stringify(x)); }
         function mk() { return function (a, b) {}; }
         t(Reflect.ownKeys(mk()));
         var f = mk(); f.x = 1; t(Reflect.ownKeys(f));
         f = mk(); Object.defineProperty(f, 'y', { value: 1 }); t(Reflect.ownKeys(f));
         f = mk(); delete f.name; t(Reflect.ownKeys(f));
         f = mk(); Object.defineProperty(f, 'length', { enumerable: true }); t(Reflect.ownKeys(f));
         f = mk(); t([f.prototype.constructor === f, Object.getPrototypeOf(f.prototype) === Object.prototype,
                     Reflect.ownKeys(f.prototype), f.prototype === f.prototype]);
         f = mk(); var d = Object.getOwnPropertyDescriptor(f, 'prototype');
         t([d.writable, d.enumerable, d.configurable]);
         f = mk(); t([f.hasOwnProperty('prototype'), 'prototype' in f, delete f.prototype]);
         function* g() { yield 1; } t([Object.getPrototypeOf(g.prototype) === Object.getPrototypeOf(g).prototype,
                                      Reflect.ownKeys(g.prototype), Object.getPrototypeOf(g()) === g.prototype]);
         f = mk(); var o = new f(); t([Object.getPrototypeOf(o) === f.prototype, o instanceof f, o.constructor === f]);
         f = mk(); var p = { a: 1 }; f.prototype = p; t([f.prototype === p, new f().a, Reflect.ownKeys(f)]);
         f = mk(); var c = Object.create(f); c.prototype = 5; t([Reflect.ownKeys(c), typeof f.prototype]);
         f = mk(); Object.freeze(f); t([Object.isFrozen(f), typeof f.prototype]);
         f = mk(); Object.preventExtensions(f); t([typeof f.prototype, Reflect.ownKeys(f)]);
         f = mk(); t(Reflect.ownKeys(new Proxy(f, {})));
         f = mk(); class B extends f {} t(Object.getPrototypeOf(B.prototype) === f.prototype);
         f = mk(); t((function () { 'use strict'; Object.freeze(f); try { f.prototype = 1; } catch (e) { return e.name; } })());
         // Property access sites seeing pending and created prototypes.
         var s = 0;
         for (var i = 0; i < 300; i++) {
           var h = mk();
           if (i % 3 == 0) h.prototype.k = i;
           if (i % 5 == 0) h.tag = i;
           s += h.length + (h.prototype.k || 0) + (h.tag || 0) + Reflect.ownKeys(h).length;
         }
         t(s);
         out.join(';')",
    )
    .0;
    assert_eq!(
        r,
        "string [\"length\",\"name\",\"arguments\",\"caller\",\"prototype\"];\
         [\"length\",\"name\",\"arguments\",\"caller\",\"prototype\",\"x\"];\
         [\"length\",\"name\",\"arguments\",\"caller\",\"prototype\",\"y\"];\
         [\"length\",\"arguments\",\"caller\",\"prototype\"];\
         [\"length\",\"name\",\"arguments\",\"caller\",\"prototype\"];\
         [true,true,[\"constructor\"],true];\
         [true,false,false];[true,true,false];[true,[],true];[true,true,true];\
         [true,1,[\"length\",\"name\",\"arguments\",\"caller\",\"prototype\"]];\
         [[\"prototype\"],\"object\"];[true,\"object\"];\
         [\"object\",[\"length\",\"name\",\"arguments\",\"caller\",\"prototype\"]];\
         [\"length\",\"name\",\"arguments\",\"caller\",\"prototype\"];true;\"TypeError\";25860"
    );
}

#[test]
fn sloppy_functions_have_caller_and_arguments() {
    // Sloppy ordinary functions have own `arguments` and `caller` (null,
    // non-writable, non-configurable, as in V8); strict functions, arrows,
    // methods, classes, generators and async functions only inherit the
    // throwing accessors of Function.prototype.
    let r = check(
        "var out = [];
         function t(x) { out.push(JSON.stringify(x)); }
         function own(f) { return [f.hasOwnProperty('caller'), f.hasOwnProperty('arguments')]; }
         function thr(f) { try { f.caller; return 'no'; } catch (e) { return e.name; } }
         function Agg() { var c = arguments.callee.caller; this.c = c; var a = Agg.arguments;
                          this.a = [a.length, a[0], a.callee === Agg, Object.prototype.toString.call(a)]; }
         var o = new Agg(5, 6); t([o.c, o.a, Agg.caller, Agg.arguments]);
         function inner() { return inner.caller; }
         function outer() { return inner(); }
         function strictOuter() { 'use strict'; return inner(); }
         function viaMap() { return inner(); }
         t([outer() === outer, strictOuter(), inner(), [1].map(viaMap)[0] === viaMap]);
         function rec(n) { if (n) return rec(n - 1); return [rec.arguments[0], rec.caller === rec]; }
         t(rec(3));
         // [[GetOwnProperty]] keeps reporting the stored null (invariants).
         function h() { return [Object.getOwnPropertyDescriptor(h, 'arguments').value,
                                Reflect.getOwnPropertyDescriptor(h, 'caller').value, h.arguments.length]; }
         t((function () { return h(1); })());
         function g(i) { return g.arguments[0] + (g.caller === sum ? 1000 : 0); }
         function sum() { var s = 0; for (var i = 0; i < 100; i++) s += g(i); return s; }
         t([sum(), g.arguments]);
         t(Object.getOwnPropertyNames(function () {}));
         var d = Object.getOwnPropertyDescriptor(function () {}, 'caller');
         t([d.value, d.writable, d.enumerable, d.configurable, 'get' in d]);
         d = Object.getOwnPropertyDescriptor(function () {}, 'arguments');
         t([d.value, d.writable, d.enumerable, d.configurable]);
         var f = function () {};
         t([delete f.caller, f.caller,
            (function () { 'use strict'; try { f.caller = 1; } catch (e) { return e.name; } })()]);
         f.arguments = 5; t(f.arguments);
         t(own(Function('return 1')));
         t(own(function () { 'use strict'; }));
         t(own(() => 1));
         t(own({ m() {} }.m));
         t(own(class {}));
         t(own(function* () {}));
         t(own(async function () {}));
         t(own(function () {}.bind(null)));
         t([thr(function () { 'use strict'; }), thr(() => 1), thr(class {}), thr({ m() {} }.m),
            thr(function* () {}), thr(async function () {})]);
         // An access site seeing pending and created functions.
         var s = 0;
         for (var i = 0; i < 100; i++) {
           var h = function () {};
           if (i % 3 == 0) h.prototype;
           s += (h.caller === null) + (h.arguments === null) + Object.getOwnPropertyNames(h).length;
         }
         t(s);
         out.join(';')",
    )
    .0;
    assert_eq!(
        r,
        "string [null,[2,5,true,\"[object Arguments]\"],null,null];[true,null,null,true];[0,true];\
         [null,null,1];[104950,null];\
         [\"length\",\"name\",\"arguments\",\"caller\",\"prototype\"];\
         [null,false,false,false,false];[null,false,false,false];\
         [false,null,\"TypeError\"];null;[true,true];[false,false];[false,false];\
         [false,false];[false,false];[false,false];[false,false];[false,false];\
         [\"TypeError\",\"TypeError\",\"TypeError\",\"TypeError\",\"TypeError\",\"TypeError\"];700"
    );
    // Creating one keeps all three pending.
    let mut vm = new_vm();
    let realm = vm.realm;
    match vm.eval_script_in("(function () {})", realm) {
        Ok(Value::Object(o)) => assert!(vm.prototype_pending(o)),
        _ => panic!("not a function"),
    }
}

/// Installs `fullGC()`, `minorGC()` and `needsBarrier(o)` on the global
/// object and turns GC verification on.
fn gc_test_vm() -> (Vm, Rc<Jit>) {
    use oxide_js_vm::vm::CollectionKind;
    let (mut vm, jit) = jit_vm(0);
    vm.set_gc_verify(true);
    let g = vm.current_realm().global;
    vm.define_method(g, "fullGC", 0, |vm, _| {
        vm.collect_garbage();
        Ok(Value::Undefined)
    });
    vm.define_method(g, "minorGC", 0, |vm, _| {
        vm.collect_garbage_of(CollectionKind::Minor);
        Ok(Value::Undefined)
    });
    vm.define_method(g, "needsBarrier", 1, |vm, c| match c.arg(0) {
        Value::Object(o) => Ok(Value::Bool(vm.jit_needs_barrier(o))),
        _ => Ok(Value::Undefined),
    });
    (vm, jit)
}

#[test]
fn compiled_stores_honor_the_write_barrier() {
    // Each store path of compiled code (inline own data property, the
    // polymorphic and add-property fast helper, dense elements) stores a
    // young object into an old one; the barrier must record the old object
    // so that the minor collection keeps the young one (GC verification
    // would panic otherwise, and reading it back would hit a stale handle).
    let (mut vm, jit) = gc_test_vm();
    assert!(vm.gc_generational());
    let src = "function setA(o, v) { o.a = v; } \
         function setP(o, v) { o.p = v; } \
         function add(o, v) { o.n = v; } \
         function setK(a, i, v) { a[i] = v; } \
         var h1 = {a: 0}, h2 = {q: 1, p: 0}, h3 = {p: 0}, arr = [0, 0, 0]; \
         for (var i = 0; i < 5; i++) { setA(h1, i); setP(h2, i); setP(h3, i); setK(arr, 1, i); add({}, i); } \
         var h4 = {}; 0";
    eval(&mut vm, src);
    // Separate scripts: objects a script allocated stay rooted (on the
    // VM's root stack) until its next safepoint or its end.
    let src = "fullGC(); \
         var before = [needsBarrier(h1), needsBarrier(h2), needsBarrier(h4), needsBarrier(arr)]; \
         setA(h1, {x: 1}); setP(h2, {x: 2}); add(h4, {x: 3}); setK(arr, 1, {x: 4}); \
         [before, [needsBarrier(h1), needsBarrier(h2), needsBarrier(h4), needsBarrier(arr)]].join(';')";
    assert_eq!(
        eval(&mut vm, src),
        "string true,true,true,true;false,false,false,false"
    );
    let src = "minorGC(); [h1.a.x, h2.p.x, h4.n.x, arr[1].x].join(';')";
    assert_eq!(eval(&mut vm, src), "string 1;2;3;4");
    let s = jit.stats();
    assert!(s.functions >= 4, "{s:?}");
    // The same stores into objects that are already remembered or young.
    let src = "for (var j = 0; j < 50; j++) { setA(h1, {x: j}); setK(arr, 2, {y: j}); minorGC(); } \
               h1.a.x + arr[2].y";
    assert_eq!(eval(&mut vm, src), "98");
}

#[test]
fn compiled_code_after_the_cell_table_shrinks() {
    // Compiled functions that read and write objects in place keep
    // running while collections cut the cell table back (the table moves
    // and its length shrinks between calls) and while it grows again.
    let (mut vm, _) = gc_test_vm();
    // The cell table only (compact objects never enter it).
    vm.set_compact(false);
    let src = "function get(o) { return o.a + o.b.c; } \
         function set(o, v) { o.a = v; o.b = {c: v}; } \
         var keep = []; for (var i = 0; i < 100; i++) keep.push({a: i, b: {c: i}}); \
         function peak(n) { var big = []; for (var i = 0; i < n; i++) big.push({a: i, b: {c: i}}); \
           var s = 0; for (var o of keep) { set(o, get(o)); s += get(o); } return s + big.length; } \
         var out = []; \
         for (var r = 0; r < 6; r++) { out.push(peak(r % 2 ? 60000 : 1000)); fullGC(); fullGC(); fullGC(); \
           var s = 0; for (var o of keep) s += get(o); out.push(s); } \
         out.join(',')";
    let expected = eval(&mut new_vm(), &format!("function fullGC() {{}} {src}"));
    assert_eq!(eval(&mut vm, src), expected);
    let stats = vm.heap_stats();
    assert!(stats.table_trims >= 2, "{stats:?}");
    assert!(stats.slots_released > 100_000, "{stats:?}");
}

#[test]
fn compiled_code_under_generational_stress() {
    // Linked structures rebuilt by compiled loops while collections (three
    // minor ones for each full one) run at every safepoint, verified.
    let src = "function Node(v, next) { this.v = v; this.next = next; } \
         var keep = []; for (var i = 0; i < 40; i++) keep.push(new Node(i, null)); \
         function churn(n) { for (var i = 0; i < n; i++) { var k = keep[i % keep.length]; \
           k.next = new Node(i, k.next && k.next.next); k['x' + (i % 3)] = [i, {i: i}]; } } \
         churn(400); \
         var s = 0; for (var k of keep) { var c = k.next; while (c) { s += c.v; c = c.next; } s += k.x0 ? k.x0[1].i : 0; } s";
    let expected = eval(&mut new_vm(), src);
    let (mut vm, _) = gc_test_vm();
    vm.set_gc_stress(true);
    assert_eq!(eval(&mut vm, src), expected);
    assert!(vm.heap_stats().minor_collections > 10);
}

// ------------------------------------------------- calls in compiled code

#[test]
fn compiled_calls_bind_this_and_arguments() {
    // The same call sites see strict and sloppy callees, primitive and
    // object receivers, missing and extra arguments, string arguments
    // (reference-counted), closures of one code with different
    // environments, and callees replaced between calls.
    check_compiled(
        "'use strict'; var out = []; \
         function sloppyThis() { return Function('return this')(); } \
         var G = sloppyThis(); \
         var sl = Function('a', 'b', 'return [this === globalThis, typeof this, a, b, arguments.length]'); \
         function st(a, b) { return [this === undefined, typeof this, a, b, arguments.length]; } \
         function mk(k) { return function (x) { return k + x; }; } \
         var fs = [mk('a'), mk('b'), mk(1), st, sl]; \
         function call(f, t, a, b, c) { return f.call(t, a, b, c); } \
         function direct(f, a) { return f(a, 'second'); } \
         for (var i = 0; i < 60; i++) { \
           var f = fs[i % fs.length]; \
           out.push(String(direct(f, 's' + i))); \
           out.push(String(call(f, i % 2 ? 'str' : {o: 1}, i, 'x' + i))); \
         } \
         var o = { m(a) { return this.v + a; }, v: 10 }; var t = 0; \
         for (var i = 0; i < 100; i++) t += o.m(i); \
         out.push(t); out.join(';')",
    );
}

#[test]
fn exceptions_unwind_through_compiled_calls() {
    let r = check_compiled(
        "function thrower(n) { if (n % 7 == 3) throw new Error('e' + n); return n; } \
         function mid(n) { return thrower(n) + 1; } \
         function mid2(n) { try { return mid(n); } finally { fin++; } } \
         var fin = 0, caught = 0, s = 0; \
         for (var i = 0; i < 100; i++) { try { s += mid2(i); } catch (e) { caught++; s += e.message.length; } } \
         function deep(n) { if (n == 0) throw new TypeError('deep'); return deep(n - 1) + 1; } \
         var msg; try { deep(200); } catch (e) { msg = e.constructor.name + ':' + e.message; } \
         [s, caught, fin, msg].join()",
    );
    assert_eq!(r, "string 4398,14,100,TypeError:deep");
}

#[test]
fn deep_compiled_recursion_throws_range_error() {
    // Past the native stack budget of direct calls the VM takes over; past
    // its frame limit the call throws a RangeError (not a native crash).
    let r = check_compiled(
        "function down(n) { return n == 0 ? 0 : 1 + down(n - 1); } \
         function inf(n) { return inf(n + 1) + 1; } \
         function infm(n) { return this.f(n + 1) + 1; } var o = { f: infm }; \
         var a, b; try { inf(0); } catch (x) { a = x instanceof RangeError; } \
         try { o.f(0); } catch (x) { b = x instanceof RangeError; } \
         [down(15000), a, b, down(10)].join()",
    );
    assert_eq!(r, "string 15000,true,true,10");
}

#[test]
fn stacks_and_caller_through_compiled_calls() {
    let r = check_compiled(
        "function c(n) { return new Error('x').stack.split('\\n').slice(1, 4).map(l => l.trim().split(' ')[1]).join('<'); } \
         function b(n) { return c(n); } function a(n) { return b(n); } \
         var s; for (var i = 0; i < 20; i++) s = a(i); \
         var o = {}; function cap() { Error.captureStackTrace(o); } function cap2() { cap(); } \
         for (var i = 0; i < 20; i++) cap2(); \
         function inner() { return inner.caller === outer ? inner.arguments[0] : -1; } \
         function outer(x) { return inner(x * 2); } var t = 0; \
         for (var i = 0; i < 50; i++) t += outer(i); \
         [s, o.stack.split('\\n')[1].trim().split(' ')[1], t].join()",
    );
    assert_eq!(r, "string c<b<a,cap,2450");
}

#[test]
fn compiled_calls_to_other_callees() {
    // Native, bound, uncompiled (generator, class constructor), proxy and
    // non-callable callees at a site that also calls compiled code, and
    // constructors.
    let r = check_compiled(
        "function add(a, b) { return a + b; } \
         var bound = add.bind(null, 100); \
         function* g() { yield 1; } class K { constructor() { this.k = 1; } } \
         var px = new Proxy(add, {}); \
         var fs = [add, Math.max, bound, px, add]; \
         function callIt(f, a, b) { return f(a, b); } var s = 0; \
         for (var i = 0; i < 100; i++) s += callIt(fs[i % fs.length], i, 1); \
         var errs = []; \
         for (var f of [g, K, 5, undefined]) { try { var v = callIt(f, 1, 2); errs.push(typeof v); } catch (e) { errs.push(e.constructor.name); } } \
         function P(x) { this.x = x; } var q = 0; for (var i = 0; i < 50; i++) q += new P(i).x; \
         [s, errs.join('/'), q].join()",
    );
    assert_eq!(r, "string 7010,object/TypeError/TypeError/TypeError,1225");
}

#[test]
fn deopt_in_compiled_callee() {
    // The callee leaves its compiled code mid-function (a `with` body runs
    // in the interpreter, a getter frame, a type change in a hot loop).
    check_compiled(
        "function leaf(o, k) { var r = 0; for (var i = 0; i < 3; i++) r += o[k] + i; return r; } \
         function viaEval(x) { return eval('x + 1'); } \
         function viaWith(o) { with (o) { return a + 1; } } \
         var o = { get g() { return 5; }, n: 1 }; var s = 0; \
         function mid(i) { return leaf(o, i % 3 == 0 ? 'g' : 'n') + viaEval(i) + viaWith({a: i}); } \
         for (var i = 0; i < 90; i++) { if (i == 60) o.n = 'str'; s += mid(i); } \
         s",
    );
}

#[test]
fn gc_during_compiled_calls() {
    // Collections at every safepoint while compiled code pushes and pops
    // frames itself (arguments and `this` must stay rooted), verified.
    let src = "function Node(v, l, r) { this.v = v; this.l = l; this.r = r; } \
         function mk(d, s) { return d == 0 ? new Node(s, null, null) : new Node('n' + d, mk(d - 1, s + 'L'), mk(d - 1, s + 'R')); } \
         function walk(n, acc) { return n.l ? walk(n.l, acc + 1) + walk(n.r, acc) : acc + n.v.length; } \
         var keep = mk(6, ''); var t = 0; \
         for (var i = 0; i < 10; i++) t += walk(mk(4, 'x' + i), 0) + walk(keep, i); t";
    let expected = eval(&mut new_vm(), src);
    let (mut vm, _) = gc_test_vm();
    vm.set_gc_stress(true);
    assert_eq!(eval(&mut vm, src), expected);
}

#[test]
fn interrupt_stops_compiled_method_recursion() {
    // Method calls (inline frame pushes) without loops.
    let (mut vm, _) = jit_vm(0);
    let flag = vm.interrupt_handle();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        flag.store(true, Ordering::Relaxed);
    });
    let r = eval(
        &mut vm,
        "var o = { t(n) { return n < 1 ? 1 : this.t(n - 1) + this.t(n - 2); } }; o.t(60)",
    );
    t.join().expect("timer thread");
    assert_eq!(r, format!("halt {:?}", Halt::Interrupted));
    vm.interrupt_handle().store(false, Ordering::Relaxed);
    assert_eq!(eval(&mut vm, "o.t(5)"), "13");
}

// ------------------------------------------------------ inline caches

#[test]
fn inline_prototype_loads_follow_mutations() {
    // Method and inherited-property loads (one and two prototype levels)
    // with the prototype chain mutated in between: properties added to,
    // shadowed on and deleted from receivers and prototypes, accessors
    // replacing data properties, and prototypes swapped.
    let r = check_compiled(
        "function A() { this.a = 1; } A.prototype.m = function () { return 'Am'; }; A.prototype.k = 10; \
         function B() { A.call(this); } B.prototype = Object.create(A.prototype); B.prototype.n = function () { return 'Bn'; }; \
         function callM(o) { return o.m(); } function getK(o) { return o.k; } \
         var out = []; var b = new B(), a = new A(); \
         function round() { var s = ''; for (var i = 0; i < 20; i++) s = callM(i % 2 ? a : b) + getK(b) + getK(a); out.push(s); } \
         round(); \
         A.prototype.k = 11; round(); \
         B.prototype.k = 20; round(); \
         delete B.prototype.k; round(); \
         Object.defineProperty(A.prototype, 'k', { get() { return 'getter' + this.a; }, configurable: true }); round(); \
         A.prototype.m = function () { return 'Am2'; }; round(); \
         b.m = function () { return 'own'; }; round(); delete b.m; round(); \
         Object.setPrototypeOf(b, { m() { return 'swapped'; }, k: 'sk' }); round(); \
         Object.setPrototypeOf(A.prototype, { inherited: 1 }); round(); \
         out.join(';')",
    );
    assert!(r.starts_with("string Am1010;Am1111;Am2011;"), "{r}");
}

#[test]
fn inline_global_variables() {
    // Global `var`s (global object in dictionary mode after many
    // definitions), lexical bindings with their TDZ and `const`, globals
    // redefined as accessors, deleted, made read-only and shadowed by a
    // later lexical declaration.
    let mut src = String::from("var out = []; ");
    for i in 0..200 {
        src.push_str(&format!("var g{i} = {i}; "));
    }
    src.push_str(
        "var counter = 0; let lex = 5; const K = 7; globalThis.h = 0; \
         function readG() { return g150 + h + counter + lex + K; } \
         function writeG(v) { counter = v; lex = v * 2; g150 = v + 1; h = v; } \
         function tdz() { try { return late; } catch (e) { return e.constructor.name; } } \
         function setConst() { try { K = 1; return 'no'; } catch (e) { return e.constructor.name; } } \
         for (var i = 0; i < 30; i++) { writeG(i); out.push(readG()); } out.push(tdz()); \
         let late = 'now'; out.push(tdz()); out.push(setConst()); \
         Object.defineProperty(globalThis, 'h', { get() { return 1000; }, configurable: true }); \
         for (var i = 0; i < 5; i++) out.push(readG()); \
         delete globalThis.h; out.push(typeof (function () { try { return readG(); } catch (e) { return e; } })()); \
         globalThis.h = 3; Object.defineProperty(globalThis, 'h', { writable: false }); \
         for (var i = 0; i < 3; i++) writeG(50); out.push(readG()); \
         out.join(',')",
    );
    let r = check_compiled(&src);
    assert!(r.ends_with(",object,211"), "{r}");
}

#[test]
fn inline_closure_variables() {
    check_compiled(
        "function counter() { var n = 0; return { inc() { n++; return n; }, get() { return n; } }; } \
         function nest(a) { var x = a; return function (b) { var y = b; return function (c) { x += c; y += c; return x * 100 + y; }; }; } \
         var c1 = counter(), c2 = counter(), s = 0; \
         for (var i = 0; i < 50; i++) { c1.inc(); if (i % 3 == 0) c2.inc(); } \
         var f = nest(1)(2); for (var i = 0; i < 10; i++) s += f(i); \
         function tdzClosure() { var g = () => v; try { g(); } catch (e) { var r = e.constructor.name; } let v = 3; return r + g(); } \
         [c1.get(), c2.get(), s, tdzClosure()].join()",
    );
}

#[test]
fn inline_dense_array_elements() {
    // Holes, out-of-bounds reads and writes, writes past `length`, sparse
    // and frozen arrays, array-likes, prototype elements behind holes,
    // non-index keys and string receivers.
    check_compiled(
        "function get(a, i) { return a[i]; } function set(a, i, v) { a[i] = v; return a; } \
         var out = []; var a = [1, 2, , 4]; \
         for (var i = -1; i < 6; i++) out.push(String(get(a, i))); \
         Array.prototype[2] = 'proto'; out.push(get(a, 2)); delete Array.prototype[2]; \
         for (var i = 0; i < 6; i++) set(a, i, 'v' + i); out.push(a.join('|'), a.length); \
         var sp = []; sp[1000000] = 1; set(sp, 5, 2); out.push(get(sp, 5), get(sp, 1000000), get(sp, 7), sp.length); \
         var fr = Object.freeze([1, 2, 3]); set(fr, 1, 9); out.push(fr.join()); \
         var o = {0: 'a', 1: 'b', length: 2}; set(o, 1, 'c'); out.push(get(o, 1), get('str', 1), get(a, 1.5), get(a, '1')); \
         var big = []; for (var i = 0; i < 100; i++) set(big, i, {i: i}); var t = 0; for (var i = 0; i < 100; i++) t += get(big, i).i; \
         out.push(t, get([], 4294967295), get(a, -0)); out.join(';')",
    );
}

#[test]
fn inline_typed_array_elements() {
    // Every element kind (inline and not), conversions on store (NaN,
    // infinities, fractions, negative values, values out of range, ties
    // for Uint8Clamped), out-of-bounds indices, length-tracking views and
    // views at an offset.
    let r = check_compiled(
        "var kinds = [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array, \
                      Float32Array, Float64Array, BigInt64Array]; \
         var vals = [0, -0, 1.5, 2.5, -1.5, 255.5, 256, -129, 65537, 2147483648, 4294967297, -1e20, 1e300, NaN, Infinity, -Infinity, 0.1]; \
         function put(t, i, v) { t[i] = v; } function at(t, i) { return t[i]; } var out = []; \
         for (var K of kinds) { var t = new K(4); var row = []; \
           for (var v of vals) { if (K === BigInt64Array) { put(t, 1, 5n); } else { put(t, 1, v); } \
             var x = at(t, 1); row.push(Object.is(x, -0) ? '-0' : String(x)); } \
           put(t, 9, K === BigInt64Array ? 1n : 1); row.push(String(at(t, 9)), String(at(t, -1)), String(at(t, 1.5))); out.push(row.join(' ')); } \
         var buf = new ArrayBuffer(16); var view = new Uint16Array(buf, 4, 3); for (var i = 0; i < 5; i++) put(view, i, i * 1000); \
         var tracking = new Float64Array(buf, 8); put(tracking, 0, 3.25); \
         out.push(Array.from(new Uint8Array(buf)).join(','), at(tracking, 0), at(view, 2)); out.join(';')",
    );
    assert!(r.contains("3.25"), "{r}");
}

#[test]
fn typed_array_detach_and_resize_during_compiled_loop() {
    // The buffer is detached (transfer) and a resizable buffer shrinks
    // while compiled loops keep reading and writing the views.
    check_compiled(
        "function sum(t, n) { var s = 0; for (var i = 0; i < n; i++) { s += t[i] === undefined ? 1000 : t[i]; } return s; } \
         function fill(t, n) { for (var i = 0; i < n; i++) t[i] = i; } \
         var out = []; var b = new ArrayBuffer(64); var f = new Float64Array(b); \
         fill(f, 8); out.push(sum(f, 8)); var b2 = b.transfer(); out.push(sum(f, 8), f.length, b.detached); fill(f, 8); out.push(sum(f, 8)); \
         out.push(sum(new Float64Array(b2), 8)); \
         var rb = new ArrayBuffer(32, { maxByteLength: 64 }); var fixed = new Int32Array(rb, 0, 8); var trk = new Int32Array(rb); \
         fill(fixed, 8); out.push(sum(fixed, 8), sum(trk, 8)); rb.resize(16); \
         out.push(sum(fixed, 8), sum(trk, 8), fixed.length, trk.length); fill(fixed, 8); fill(trk, 8); \
         rb.resize(64); out.push(sum(fixed, 8), sum(trk, 16)); \
         out.join()",
    );
}

#[test]
fn dynamic_scope_code_is_compiled() {
    // Names resolved at run time (sloppy direct eval, `with`) go through
    // the VM from compiled code; the results match the interpreter.
    let r = check_compiled(
        "var out = [];
         function viaEval(n) {
             eval('var k = 10;');
             var s = 0;
             for (var i = 0; i < n; i++) { s += k + i; if (i == 5) eval('k = 20'); }
             return s;
         }
         out.push(viaEval(10));
         var made = eval('(function made(m) { var t = 0; for (var i = 0; i < m.length; i++) t += Math.abs(m[i]); return t; })');
         out.push(made([1, -2, 3]));
         function viaWith(o, n) {
             var s = 0;
             with (o) { for (var i = 0; i < n; i++) { s += x; x = x + 1; } }
             return s;
         }
         var o = { x: 1 };
         out.push(viaWith(o, 4), o.x);
         var p = new Proxy({ y: 2 }, { has: function (t, k) { return k === 'y'; } });
         function viaProxy(n) { var s = 0; with (p) { for (var i = 0; i < n; i++) s += y; } return s; }
         out.push(viaProxy(3));
         out.join()",
    );
    assert_eq!(r, "string 185,6,10,5,6");
}

#[test]
fn call_and_apply_push_frames_directly() {
    // `f.call` / `f.apply` from bytecode push f's frame themselves when
    // that is unobservable; anything else takes the built-ins.
    let r = check_compiled(
        "var out = [];
         function f(a, b) { 'use strict'; return (this === undefined ? 'u' : typeof this) + (a + b) + arguments.length; }
         function viaArgs() { return f.apply(null, arguments); }
         function sloppy() { return typeof this; }
         var holes = [1, , 3];
         var proxied = new Proxy([5, 6], {});
         var s = '';
         for (var i = 0; i < 20; i++) {
             s = f.call(undefined, i, 1) + f.call() + f.apply(undefined, [i, 2]) + f.apply({}, null)
                 + viaArgs(i, 3, 4) + f.apply(1, holes) + f.apply(null, proxied) + f.apply(null, { length: 2, 0: 7, 1: 8 })
                 + sloppy.call(5) + sloppy.apply(null) + Math.max.apply(null, [i, 3]);
         }
         out.push(s);
         try { f.apply(null, 5); } catch (e) { out.push(e instanceof TypeError); }
         try { (class K {}).call(); } catch (e) { out.push(e instanceof TypeError); }
         out.join()",
    );
    assert_eq!(
        r,
        "string u202uNaN0u212objectNaN0object223numberNaN3object112object152objectobject19,true,true"
    );
}

// ------------------------------------------------- optimizing tier

#[test]
fn opt_int32_overflow_deopts() {
    let (r, st) = check_opt(
        "function f(n) { var x = 2147483600; for (var i = 0; i < n; i++) x = x + 1; return x; } \
         function g(n) { var x = 1; for (var i = 0; i < n; i++) x = x * 3; return x; } \
         function h(a) { var x = 0; for (var i = 0; i < 3; i++) x = a * i; return x; } \
         function m() { var x = -2147483648; return -x; } \
         [f(10), f(100), g(5), g(40), h(-1), Object.is(h(-0), -0), m(), -2147483647 - 1].join()",
    );
    assert_eq!(
        r,
        "string 2147483610,2147483700,243,12157665459056929000,-2,true,2147483648,-2147483648"
    );
    assert!(st.1 > 0, "no deopt: {st:?}");
}

/// Optimized code that left its slot (a deopt) is still freed although
/// `sweep` scans the installed code only after such an event: once the
/// deopted function runs again, nothing stale is left in `opt_code`, and
/// the scan is not repeated while nothing else is retired.
#[test]
fn opt_code_left_by_a_deopt_is_freed_and_sweeps_skip_otherwise() {
    let (mut vm, jit) = opt_vm(0, 0);
    let r = eval(
        &mut vm,
        "function f(n) { var x = 2147483600; for (var i = 0; i < n; i++) x = x + 1; return x; }          [f(10), f(100), f(10)].join()",
    );
    assert_eq!(r, "string 2147483610,2147483700,2147483610");
    assert!(jit.opt_stats().1 > 0, "no deopt");
    // Compilations and readiness checks of a new script sweep (no compiled
    // code of this JIT is running between scripts).
    eval(&mut vm, "function g(a) { return a + 1; } g(1) + g(2)");
    let inner = jit.inner.borrow();
    let inner = inner.as_ref().expect("JIT");
    if inner.arena.is_some() {
        assert!(
            inner
                .opt_code
                .iter()
                .all(|&(i, e, _)| inner.slots[i as usize].entry.get() == e),
            "stale optimized code was not freed"
        );
        assert_eq!(inner.swept, crate::opt_retired_count());
    }
}

#[test]
fn opt_temporaries_holding_objects_do_not_deopt() {
    // Bytecode temporaries hold an object (`o.a`) in one expression and a
    // Number (`o.a.x`) in another: such registers stay boxed instead of
    // failing a Number guard at each store of an object.
    let (r, st) = check_opt(
        "function f(o, n) { var s = 0; for (var i = 0; i < n; i++) { s = s + o.a.x * o.b.y - o.a.y * o.b.x; } return s; } \
         var o = { a: { x: 1.5, y: 2 }, b: { x: 3, y: 4.25 } }; \
         [f(o, 10), f(o, 1000)].join()",
    );
    assert_eq!(r, "string 3.75,375");
    assert_eq!(st.1, 0, "deopts: {st:?}");
}

#[test]
fn opt_string_builtins() {
    // `charCodeAt`, `String.fromCharCode` and string `length` run through
    // direct helpers in optimized code; misses (not a string, an index out
    // of range or NaN, a redefined built-in) deoptimize.
    let (r, _) = check_opt(
        "function h(s) { var x = 0; for (var i = 0; i < s.length; i++) x = (x * 31 + s.charCodeAt(i)) | 0; return x; }          function g(n) { var t = ''; for (var i = 0; i < n; i++) t += String.fromCharCode(65 + i % 26, 0) .charAt(0) + String.fromCharCode(0x10041 + i); return t; }          function k(s, i) { var c = s.charCodeAt(i); return c + 1; }          var a = [h('hello world'), h(''), h('\\u00e9\\u4e2d\\ud83d\\ude00'), g(5), k('abc', 1), k('abc', 7), k('abc', NaN), k('abc', -0), k('abc', 1.5)];          var old = String.prototype.charCodeAt; String.prototype.charCodeAt = function (i) { return 1000 + i; };          a.push(h('xy')); String.prototype.charCodeAt = old; a.push(h('xy'));          a.push(k(new String('q'), 0));          var of = String.fromCharCode; String.fromCharCode = function () { return '!'; }; a.push(g(2)); String.fromCharCode = of;          var len = 0; for (var j = 0; j < 30; j++) { var s = j % 3 ? 'abcd' : 'xy'; len += s.length; } a.push(len);          a.join()",
    );
    assert_eq!(
        r,
        "string 1794106052,0,27946695,AABBCCDDEE,99,NaN,98,98,99,32001,3841,114,!!!!,100"
    );
}

#[test]
fn opt_type_change_mid_loop() {
    let (r, st) = check_opt(
        "function sum(a) { var s = 0; for (var i = 0; i < a.length; i++) s = s * 1 + a[i]; return s; } \
         var a = [1, 2, 3, 4, 5, 6, 7, 8]; var r1 = sum(a); a[5] = 'x'; var r2 = sum(a); \
         a[5] = 2.5; var r3 = sum(a); var b = [1, 2]; b[1] = undefined; \
         [r1, r2, r3, sum(b)].join()",
    );
    assert_eq!(r, "string 36,NaN,32.5,NaN");
    assert!(st.1 > 0, "no deopt: {st:?}");
}

#[test]
fn opt_osr_in_a_long_loop() {
    // One call: the loop runs in the baseline, then in optimized code.
    let (r, _) = check_opt(
        "function k(n) { var s = 0, t = 1.5; for (var i = 0; i < n; i++) { s = (s + i * 7) % 1000003; t = t * 1.0000001; } return s + ':' + t.toFixed(3); } \
         k(20000)",
    );
    assert_eq!(r, "string 925803:1.503");
    let (got, st) = eval_opt(
        "function k(n) { var s = 0; for (var i = 0; i < n; i++) s = (s + i) | 0; return s; } k(5000)",
        3,
        50,
    );
    assert_eq!(got, "12497500");
    assert!(st.0 > 0, "no OSR: {st:?}");
}

#[test]
fn opt_exceptions_and_handlers() {
    check_opt(
        "function f(n) { var s = 0; for (var i = 0; i < n; i++) { try { if (i % 7 == 3) throw i; s += i; } catch (e) { s -= e * 2; } finally { s += 1; } } return s; } \
         function g(o, n) { var s = 0; for (var i = 0; i < n; i++) { try { s += o.v.w; } catch (e) { s += 100; } } return s; } \
         function h(n) { var s = 0; for (var i = 0; i < n; i++) s += i; null.x; return s; } \
         var e; try { h(5); } catch (x) { e = x instanceof TypeError; } \
         [f(50), g({v: {w: 2}}, 10), g({}, 3), e].join()",
    );
}

#[test]
fn opt_values_survive_calls_and_deep_recursion() {
    check_opt(
        "function id(x) { return x; } \
         function f(n) { var a = 1, b = 2.5, c = 7; for (var i = 0; i < n; i++) { a = a + id(i); b = b * 1.5 - id(1); c = c ^ i; } return [a, b, c].join(); } \
         function down(n) { var k = n * 2; return n == 0 ? 0 : 1 + down(n - 1) + (k - n * 2); } \
         [f(30), down(3000)].join('|')",
    );
}

#[test]
fn opt_numeric_semantics() {
    check_opt(
        "function f(x, y) { return [x + y, x - y, x * y, x / y, x % y, x & y, x | y, x ^ y, x << y, x >> y, x >>> y, \
            x < y, x <= y, x > y, x >= y, x == y, x != y, x === y, -x, ~x, +x].map(v => Object.is(v, -0) ? '-0' : String(v)).join(' '); } \
         function loop(vals) { var out = []; for (var i = 0; i < vals.length; i++) for (var j = 0; j < vals.length; j++) out.push(f(vals[i], vals[j])); return out.join(';'); } \
         var vals = [0, -0, 1, -1, 3, -7, 2.5, 2147483647, -2147483648, 4294967295, 1e20, NaN, Infinity, -Infinity, 31, 32, 33]; \
         loop(vals).length",
    );
}

#[test]
fn opt_array_elements_and_deopts() {
    check_opt(
        "function sum(a, n) { var s = 0; for (var i = 0; i < n; i++) s += a[i]; return s; } \
         function fill(a, n, v) { for (var i = 0; i < n; i++) a[i] = v + i; return a; } \
         var a = [1, 2, 3, 4, 5, 6, 7, 8]; var r = [sum(a, 8)]; \
         r.push(sum(a, 10)); var h = [1, , 3]; r.push(sum(h, 3)); \
         Object.prototype[1] = 40; r.push(sum(h, 3)); delete Object.prototype[1]; \
         fill(a, 8, 0.5); r.push(sum(a, 8)); fill(a, 8, 'x'); r.push(sum(a, 3)); \
         var objs = [{}, {}, {}]; fill(objs, 3, 1); var o2 = [0, 0, 0]; \
         for (var k = 0; k < 3; k++) { var t = [0, 0]; for (var j = 0; j < 2; j++) t[j] = {v: j}; o2[k] = t; } \
         r.push(o2[2][1].v); var big = fill(new Array(5), 5, 1); r.push(big.join('')); \
         var fr = Object.freeze([1, 2, 3]); try { (function () { 'use strict'; fill(fr, 3, 9); })(); } catch (e) { r.push(e instanceof TypeError); } \
         r.push(fr.join()); r.join()",
    );
}

#[test]
fn opt_typed_arrays() {
    // Enough iterations for interpreter feedback (typed array accesses).
    check_opt(
        "function k(dst, src, n) { for (var i = 0; i < n; i++) dst[i] = src[i] * 2 + 0.5; return dst; } \
         function s(a, n) { var t = 0; for (var i = 0; i < n; i++) t += a[i]; return t; } \
         var f64 = new Float64Array(64), i32 = new Int32Array(64), u8 = new Uint8ClampedArray(64), u16 = new Uint16Array(64); \
         for (var i = 0; i < 64; i++) f64[i] = i * 1.25 - 20; \
         var out = []; for (var rep = 0; rep < 30; rep++) { k(i32, f64, 64); k(u8, f64, 64); k(u16, f64, 64); k(f64, f64, 64); } \
         out.push(s(i32, 64), s(u8, 64), s(u16, 64), s(f64, 64), s(f64, 70)); \
         var plain = [1, 2, 3]; out.push(s(plain, 3)); k(plain, f64, 3); out.push(plain.join()); \
         f64[3] = NaN; k(i32, f64, 64); out.push(i32[3]); out.join()",
    );
}

#[test]
fn opt_math_builtins_inline_and_redefinition() {
    let (_, st) = check_opt(
        "function f(n) { var s = 0; for (var i = 0; i < n; i++) { var x = i * 0.37 - 3; \
            s += Math.sqrt(i) + Math.abs(x) + Math.floor(x) + Math.ceil(x) + Math.trunc(x) + Math.min(x, 1) + Math.max(x, -0) \
               + Math.sin(x) + Math.cos(x) + Math.tan(x) + Math.exp(x / 10) + Math.log(i + 1) + Math.atan(x) + Math.atan2(x, 2); } return s; } \
         var a = f(50); var b = [Object.is(Math.max(-0, 0), 0), Object.is(Math.min(0, -0), -0), Math.max(NaN, 1), Math.sqrt(-1)]; \
         var old = Math.sqrt; Math.sqrt = function (v) { return 1000; }; var c = f(50); Math.sqrt = old; \
         var o = { sqrt: function (v) { return -v; } }; function g(n) { var s = 0; for (var i = 0; i < n; i++) s += o.sqrt(i); return s; } \
         [a, b.join(), c, g(10), f(50)].join('|')",
    );
    assert!(st.1 > 0, "redefinition did not deopt: {st:?}");
}

#[test]
fn opt_array_length_loops() {
    check_opt(
        "function s(a) { var t = 0; for (var i = 0; i < a.length; i++) t += a[i]; return t; } \
         var a = [1, 2, 3]; var r = [s(a)]; a.push(4.5); r.push(s(a)); r.push(s('xyz')); r.push(s({length: 2, 0: 1, 1: 2})); \
         var big = []; big.length = 3; r.push(s(big)); r.join()",
    );
}

#[test]
fn opt_shapes_getters_and_callees_change() {
    check_opt(
        "function P(x, y) { this.x = x; this.y = y; } P.prototype.k = 2; \
         function f(ps) { var s = 0; for (var i = 0; i < ps.length; i++) { var p = ps[i]; s += p.x * p.k + p.y; } return s; } \
         var ps = []; for (var i = 0; i < 20; i++) ps.push(new P(i, i / 2)); var r = [f(ps)]; \
         ps[3] = {x: 1, y: 2, k: 3, extra: 0}; r.push(f(ps)); \
         Object.defineProperty(P.prototype, 'k', { get: function () { return this.x > 5 ? 10 : 1; }, configurable: true }); r.push(f(ps)); \
         ps[5].y = 'str'; r.push(f(ps)); \
         function add(a, b) { return a + b; } function g(n) { var s = 0; for (var i = 0; i < n; i++) s = add(s, i); return s; } \
         r.push(g(30)); add = function (a, b) { return a - b; }; r.push(g(30)); \
         add = function (a, b) { if (b == 7) throw new Error('seven'); return a + b; }; \
         try { g(30); } catch (e) { r.push(e.message); } r.join('|')",
    );
}

/// A small deterministic generator of random numeric programs.
struct Gen(u64);

impl Gen {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
    fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
        xs[(self.next() % xs.len() as u64) as usize]
    }
    fn expr(&mut self, depth: u32) -> String {
        if depth == 0 || self.next().is_multiple_of(3) {
            return match self.next() % 6 {
                0 => self
                    .pick(&[
                        "0",
                        "1",
                        "-1",
                        "2",
                        "7",
                        "0.5",
                        "-0",
                        "2147483647",
                        "-2147483648",
                        "1e10",
                        "NaN",
                    ])
                    .to_owned(),
                1 => format!("arr[{} & 7]", self.pick(&["i", "a", "b|0"])),
                2 => format!("ta[{} & 7]", self.pick(&["i", "c", "a|0"])),
                _ => self.pick(&["a", "b", "c", "i", "s"]).to_owned(),
            };
        }
        let l = self.expr(depth - 1);
        let r = self.expr(depth - 1);
        match self.next() % 5 {
            0 => format!("({l} < {r} ? {l} : {r})"),
            1 => format!("(-{l})"),
            2 => format!("Math.{}({l})", self.pick(&["floor", "abs", "sqrt"])),
            _ => {
                let op = self.pick(&[
                    "+", "-", "*", "/", "%", "&", "|", "^", "<<", ">>", ">>>", "+", "*",
                ]);
                format!("({l} {op} {r})")
            }
        }
    }
    /// A loop over typed arrays for stage (e) (design-jsir.md §14.29):
    /// counting up or down from random starts to random bounds (some past
    /// the arrays' ends, some NaN or fractional), with offsets, a second
    /// induction variable, int32 counters near the limits and early exits.
    fn typed_loop(&mut self) -> String {
        let start = self.pick(&["0", "1", "-1", "a|0", "c", "7", "2147483640", "-2147483647"]);
        let bound = self.pick(&[
            "8",
            "7",
            "n",
            "b",
            "c|0",
            "9",
            "NaN",
            "2147483647",
            "-2147483648",
            "0",
        ]);
        let k = self.pick(&["0", "1", "-1", "2", "c", "0.5"]);
        let (cmp, step) = if self.next().is_multiple_of(2) {
            (self.pick(&["<", "<="]), "j++")
        } else {
            (self.pick(&[">", ">="]), "j--")
        };
        let e = self.expr(1);
        let body = match self.next() % 5 {
            0 => format!("s = s + ta2[j + {k}];"),
            1 => format!("ta2[j + {k}] = {e}; s = s + (j & 3);"),
            2 => "s = (s + i8[q] + j) | 0; q = q + 1;".to_string(),
            3 => format!("s = s + ta2[j] * (j * 3 | 0); if (j == {k}) break;"),
            _ => format!("i8[(j + {k}) & 7] = j; s = (s + (j >>> 1) + (j >> 2)) | 0;"),
        };
        format!(
            "var q = 0; var lim = 0; for (var j = {start}; j {cmp} {bound}; {step}) {{ if (++lim > 12) break; {body} }} "
        )
    }

    /// A loop over dense Arrays for stage (e)'s second part (design-jsir.md
    /// §14.30). With `w` false (the first calls) every access hits: packed
    /// Arrays of at least 8 elements, indexes in bounds; with `w` true,
    /// holey and trailing-hole Arrays, an ordinary object with indexed
    /// properties, offsets and bounds past the ends, `length` stores, so
    /// the compiled accesses miss and deopt. Bodies have loads, numeric and
    /// tagged stores, `push` / `pop`, appends and an Array replaced
    /// mid-loop.
    fn dense_loop(&mut self) -> String {
        let arr = self.pick(&["da", "da", "dh", "dt", "dob"]);
        let start = self.pick(&["0", "1", "-1", "a|0", "c", "7", "da.length - 1"]);
        let bound = self.pick(&[
            "8",
            "7",
            "n",
            "b",
            "da.length",
            "dh.length",
            "dt.length",
            "9",
            "NaN",
            "0",
        ]);
        let k = self.pick(&["0", "1", "-1", "2", "c", "0.5"]);
        let (cmp, step, s0, b0) = match self.next() % 5 {
            0 => ("<", "j++", "0", "da.length"),
            1 => ("<=", "j++", "0", "da.length - 1"),
            2 => ("<", "j += 2", "0", "da.length"),
            3 => (">", "j--", "da.length - 1", "-1"),
            _ => (">=", "j--", "da.length - 1", "0"),
        };
        let e = self.expr(1);
        let body = match self.next() % 12 {
            0 | 1 => "s = s + (X[j + K] | 0);".to_string(),
            2 => "s = s + X[j] * 0.5 + (j & 3);".to_string(),
            3 => format!("X[j + K] = {e}; s = s + (j & 3);"),
            4 => "X[j] = X[j] * 2 + 1; s = (s + (X[j] | 0)) | 0;".to_string(),
            5 => "dm[j & 7] = { v: j }; dm[(j + 1) & 7] = 'x' + j; s = s + (X[j] & 1);".to_string(),
            6 => "if (da.length < 40) da.push(j); s = s + (da[j & 7] | 0) + (X[j] | 0);".to_string(),
            7 => "if (w || da.length > 8) da.pop(); s = s + (X[j] | 0) + da.length;".to_string(),
            8 => format!("if (w && j == {k}) X.length = 5; s = s + (X[j] | 0);"),
            9 => "if (da.length < 40) da[da.length] = j; s = s + da.length + (X[j] | 0);".to_string(),
            10 => "if (j == 3) da = [9, 8, 7, 6, 5, 4, 3, 2, 1]; s = s + (da[j & 7] | 0) + (X[j + K] | 0);".to_string(),
            _ => "s = s + (dh[j & 7] | 0) + (X[j] | 0) + X.length;".to_string(),
        };
        // The test on `X.length` itself, read in the loop (up loops).
        let test = if cmp.starts_with('<') && self.next().is_multiple_of(2) {
            format!("j {cmp} X.length{}", if cmp == "<=" { " - 1" } else { "" })
        } else {
            format!("j {cmp} B")
        };
        format!(
            "var X = w ? {arr} : da, K = w ? {k} : 0, S = w ? {start} : {s0}, B = w ? {bound} : {b0};              var lim = 0; for (var j = S; {test}; {step}) {{ if (++lim > 12) break; {body} }} "
        )
    }

    /// Statements for escape analysis (design-jsir.md §5.4, §14.31): small
    /// constructors run inline whose objects are only read, nested in one
    /// another, compared by identity, sometimes kept (escaping only on
    /// some calls), stored into, made reachable from themselves, and live
    /// across a check that fails once `w` is set.
    fn object_stmt(&mut self) -> String {
        let e = |g: &mut Gen| {
            g.pick(&["a", "b", "i", "(i * 0.5)", "(s % 7)", "c"])
                .to_owned()
        };
        let (x, y, z) = (e(self), e(self), e(self));
        match self.next() % 11 {
            0 => format!("var o1 = new P({x}, {y}); s = s + o1.x * 2 + o1.sum(); "),
            1 => format!(
                "var o2 = new Q(new P({x}, {y}), {z}); s = s + o2.p.y + o2.z + o2.p.sum(); "
            ),
            2 => format!(
                "var o3 = new P({x}, {y}); if (w && (i & 3) == 1) keep.push(o3); s = s + getx(o3); "
            ),
            3 => format!(
                "var o4 = new P({x}, {y}), o5 = new P({x}, {y}); s = s + (same(o4, o4) ? 1 : 0) + (same(o4, o5) ? 2 : 0) + (loose(o4, null) ? 4 : 0); "
            ),
            4 => format!("var o6 = new R({x}); s = s + o6.x + (o6.big | 0); "),
            5 => format!(
                "var o7 = new P({x}, {y}); var o7b = new Q(o7, {z}); var t7 = (w ? 'q' + i : i) * 2; s = s + o7.x + o7b.z + o7b.p.y + (t7 | 0); "
            ),
            6 => format!("last = new P({x}, {y}); s = s + last.y; "),
            7 => format!("var o8 = new P({x}, {y}); o8.x = o8.x + 1; s = s + o8.x + o8.sum(); "),
            8 => format!("var o9 = new P({x}, {y}); o9.self = o9; s = s + o9.self.x; "),
            9 => format!("var oa = new S({x}, w ? 'k' : {y}); s = s + oa.m; "),
            _ => format!(
                "var ob = new P({x}, {y}); if (ob.x > {z}) s = s + ob.y; else s = s - ob.x; "
            ),
        }
    }

    fn program(&mut self) -> String {
        let mut body = String::new();
        for _ in 0..(2 + self.next() % 4) {
            let v = self.pick(&["a", "b", "c", "s"]);
            let e = self.expr(3);
            body.push_str(&format!("{v} = {e}; "));
            if self.next().is_multiple_of(3) {
                let e2 = self.expr(2);
                body.push_str(&format!("arr[i & 7] = {e2}; "));
            }
            if self.next().is_multiple_of(4) {
                let e2 = self.expr(2);
                body.push_str(&format!("ta[(i + 1) & 7] = {e2}; "));
            }
            if self.next().is_multiple_of(5) {
                let e2 = self.expr(1);
                body.push_str(&format!("if ({e2} > 3) {{ s = s + 1; }} "));
            }
        }
        format!(
            "function f(n, a, b) {{ var c = 3, s = 0; var arr = [1, 2.5, -3, 4, 5, 6, 7, 8]; var ta = new Float64Array(8); \
             for (var i = 0; i < n; i++) {{ {body} if (!(s === s)) s = 0; if (!(a === a)) a = 1; if (!(b === b)) b = 2; if (!(c === c)) c = 3; }} \
             return [a, b, c, s, arr.join(), ta.join()].map(v => Object.is(v, -0) ? '-0' : String(v)).join(' '); }} \
             var out = []; for (var k = 0; k < 6; k++) out.push(f(k * 7, k, 2.5 - k)); out.join(';')"
        )
    }
}

#[test]
fn opt_differential_fuzz() {
    let seed = std::env::var("OPT_FUZZ_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0x5eed_1234);
    let count = std::env::var("OPT_FUZZ_COUNT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let mut g = Gen(seed);
    for _ in 0..count {
        let p = g.program();
        check(&p);
    }
}

/// The fuzzer of [`opt_differential_fuzz`] with loops over typed arrays
/// (stage (e): ranges, overflow checks, views and bounds checks in loops).
#[test]
fn opt_differential_fuzz_loops() {
    let seed = std::env::var("OPT_FUZZ_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0x10_0b5u64);
    let count = std::env::var("OPT_FUZZ_COUNT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let mut g = Gen(seed);
    for _ in 0..count {
        let mut body = String::new();
        for _ in 0..(1 + g.next() % 3) {
            body.push_str(&g.typed_loop());
        }
        let p = format!(
            "function f(n, a, b) {{ var c = 3, s = 0; var ta2 = new Float64Array(8); var i8 = new Int8Array(8); \
             for (var i = 0; i < 8; i++) {{ ta2[i] = i * 1.5 - 2; i8[i] = i * 37; }} \
             for (var i = 0; i < n; i++) {{ {body} if (!(s === s)) s = 0; }} \
             return [s, ta2.join(), i8.join()].map(v => Object.is(v, -0) ? '-0' : String(v)).join(' '); }} \
             var out = []; for (var k = 0; k < 30; k++) out.push(f((k % 6) * 7, k % 6, 8.5 - k % 6)); out.join(';')"
        );
        check(&p);
    }
    // The warm runs typed the accesses and hoisted checks (feedback needs
    // the baseline threshold of 8).
    let t = crate::ir::passes::bounds::totals();
    if crate::ir::deopt_mode().is_none()
        && crate::ir::ranges()
        && crate::ir::passes::enabled("ranges")
    {
        assert!(t[0] > 0 && t[1] > 0, "{t:?}");
    }
    eprintln!("stage (e) totals: {t:?}");
}

/// The fuzzer of [`opt_differential_fuzz`] with loops over dense Arrays
/// (stage (e), second part: dense views, Array lengths and bounds checks
/// in loops, misses that deopt).
#[test]
fn opt_differential_fuzz_dense_loops() {
    let seed = std::env::var("OPT_FUZZ_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0xde_75e5u64);
    let count = std::env::var("OPT_FUZZ_COUNT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let t0 = crate::ir::passes::bounds::totals();
    let mut g = Gen(seed);
    for _ in 0..count {
        let mut body = String::new();
        for _ in 0..(1 + g.next() % 3) {
            body.push_str(&g.dense_loop());
        }
        let p = format!(
            "function f(n, a, b, w) {{ var c = 3, s = 0; var da = [], dh = [], dt = [], dm = [], dob = {{}};              for (var i = 0; i < 8; i++) {{ da.push(i * 1.5 - 2); dh[i] = i * 3; dt.push(i); dm.push(i); dob[i] = i + 0.25; }}              delete dh[2]; delete dh[5]; dt.length = 11;              for (var i = 0; i < n; i++) {{ {body} if (!(s === s)) s = 0; }}              return [s, da.join(), dh.join(), dt.join(), dm.map(x => typeof x == 'object' ? x.v : x).join()].map(v => Object.is(v, -0) ? '-0' : String(v)).join(' '); }}              var out = []; for (var k = 0; k < 36; k++) out.push(f((k % 6) * 7 + 1, k % 6, 8.5 - k % 6, k >= 26)); out.join(';')"
        );
        if std::env::var_os("OPT_FUZZ_PRINT").is_some() {
            eprintln!("{p}");
        }
        check(&p);
    }
    let t1 = crate::ir::passes::bounds::totals();
    let t: [usize; 7] = std::array::from_fn(|i| t1[i] - t0[i]);
    if crate::ir::deopt_mode().is_none()
        && crate::ir::analysis::dense_deopts()
        && crate::ir::passes::enabled("ranges")
    {
        assert!(t[4] > 0 && t[1] > 0, "{t:?}");
    }
    eprintln!("stage (e) dense totals: {t:?}");
}

/// The fuzzer of [`opt_differential_fuzz`] with the objects of inlined
/// constructors (stage (d): escape analysis, sunk allocations built at
/// exits).
#[test]
fn opt_differential_fuzz_objects() {
    let seed = std::env::var("OPT_FUZZ_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0x0b_ec75u64);
    let count = std::env::var("OPT_FUZZ_COUNT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let t0 = crate::ir::passes::escape::totals();
    let m0 = crate::rt::MATERIALIZED_HERE.with(std::cell::Cell::get);
    let mut g = Gen(seed);
    for _ in 0..count {
        let mut body = String::new();
        for _ in 0..(1 + g.next() % 4) {
            body.push_str(&g.object_stmt());
        }
        let p = format!(
            "function P(x, y) {{ this.x = x; this.y = y; }} P.prototype.sum = function () {{ return this.x + this.y; }}; \
             function Q(p, z) {{ this.p = p; this.z = z; }} \
             function R(x) {{ this.x = x; if (x > 3) this.big = 1; }} \
             function S(x, y) {{ this.m = x * y; this.n = y; }} \
             function same(u, v) {{ return u === v; }} function loose(u, v) {{ return u == v; }} function getx(o) {{ return o.x; }} \
             var keep = [], last = null; \
             function f(n, a, b, w) {{ var c = 3, s = 0; \
               for (var i = 0; i < n; i++) {{ {body} if (!(s === s)) s = 0; }} \
               return s + ':' + keep.length + ':' + (last ? last.sum() : 0); }} \
             var out = []; for (var k = 0; k < 36; k++) out.push(f((k % 6) * 5 + 1, k % 6, 2.5 - k % 6, k >= 26)); \
             out.join(';') + '|' + keep.map(o => o.sum()).join()"
        );
        if std::env::var_os("OPT_FUZZ_PRINT").is_some() {
            eprintln!("{p}");
        }
        check(&p);
    }
    let t1 = crate::ir::passes::escape::totals();
    let m = crate::rt::MATERIALIZED_HERE.with(std::cell::Cell::get) - m0;
    let (sunk, arms) = (t1[0] - t0[0], t1[1] - t0[1]);
    if crate::ir::passes::escape::enabled()
        && crate::ir::deopt_mode().is_none()
        && crate::inline::stage_c()
    {
        assert!(sunk > 0 && m > 0, "sunk {sunk}, materialized {m}");
    }
    eprintln!("escape totals: {sunk} sunk, {arms} slow paths replaced, {m} materialized");
}

#[test]
fn opt_int_typed_arrays() {
    check_opt(
        "function h(a, n) { var x = 0; for (var i = 0; i < n; i++) x = (x * 31 + (a[i] ^ (a[(i + 1) & 15] >>> 2))) | 0; return x; } \
         var i32 = new Int32Array(16), u8 = new Uint8Array(16); for (var i = 0; i < 16; i++) { i32[i] = i * 123457 - 99999; u8[i] = i * 17; } \
         var r = []; for (var k = 0; k < 40; k++) r[0] = h(i32, 16); r.push(h(u8, 16)); \
         var f = new Float64Array(16); f[3] = 2.75; r.push(h(f, 16)); var u32 = new Uint32Array(16); u32[2] = 4000000000; r.push(h(u32, 16)); \
         r.push(h(i32, 16)); r.join()",
    );
}

/// Runs `src` interpreted and with callers optimized after their call
/// sites were captured (inlining); returns the result and the number of
/// inlined calls and deopts (bail-outs) of the optimized runs.
fn check_inline(src: &str) -> (String, usize, u64) {
    let expected = eval(&mut new_vm(), src);
    let mut inlined = 0;
    let mut deopts = 0;
    for (threshold, opt) in [(2, 30), (2, 31), (5, 100)] {
        let (mut vm, jit) = opt_vm(threshold, opt);
        let got = eval(&mut vm, src);
        assert_eq!(
            got, expected,
            "threshold {threshold}, optimizing threshold {opt}, script:\n{src}"
        );
        inlined += jit.opt_inlined();
        deopts += jit.opt_stats().1;
    }
    (expected, inlined, deopts)
}

const INLINE_PRELUDE: &str = "var HELD = 4, SUSP = 2; \
    function T(s) { this.state = s; this.prio = 3; this.name = 't' + s; } \
    T.prototype.isHeld = function () { return (this.state & HELD) != 0 || this.state == SUSP; }; \
    T.prototype.mark = function () { this.state = this.state | 1; }; \
    T.prototype.getName = function () { return this.name; }; \
    T.prototype.plus = function (x, y) { var p = this.prio; return p + x + (y === undefined ? 100 : y); }; \
    function stronger(a, b) { return a.prio < b.prio; } \
    function run(os, n) { var t = 0, s = ''; for (var i = 0; i < n; i++) { var o = os[i % os.length]; \
        if (o.isHeld()) t++; o.mark(); t += o.plus(i); s = o.getName(); if (stronger(o, os[0])) t += 2; } return t + s; } \
    var os = [new T(4), new T(2), new T(0)]; os[2].prio = 1; var r = []; \
    for (var k = 0; k < 200; k++) r.push(run(os, 6)); ";

#[test]
fn opt_inline_small_callees() {
    let (r, inlined, _) = check_inline(&format!("{INLINE_PRELUDE} r.slice(195).join()"));
    assert!(inlined > 0, "nothing inlined: {r}");
}

#[test]
fn opt_inline_bailouts_continue_in_the_interpreter() {
    // Shape changes, non-numbers, a missing argument and a callee
    // replaced after compilation: the inlined bodies bail out (or the
    // callee guard fails) and the results match the interpreter's.
    let (r, inlined, deopts) = check_inline(&format!(
        "{INLINE_PRELUDE} var odd = new T(4); delete odd.prio; odd.prio = 'x'; odd.extra = 1; r.push(run([odd, os[1]], 4)); \
         var w = new T(1); w.state = 'q'; r.push(run([w], 3)); \
         var f = new T(0); f.state = 1.5; r.push(run([f], 3)); \
         T.prototype.getName = function () {{ return 'renamed'; }}; r.push(run(os, 3)); \
         for (var k = 0; k < 100; k++) r.push(run(os, 6)); r.slice(195).join()"
    ));
    assert!(inlined > 0, "nothing inlined: {r}");
    assert!(deopts > 0, "no bail-out: {r}");
}

#[test]
fn opt_inline_exceptions_and_stack_traces() {
    // A bail-out materializes the callee's frame: exceptions thrown by
    // the callee's code come from its frame, with the same stack trace.
    let (r, inlined, _) = check_inline(&format!(
        "{INLINE_PRELUDE} var e1; try {{ run([null], 1); }} catch (e) {{ e1 = e; }} \
         var e2; try {{ run([os[0], {{ state: 1, prio: 1, isHeld: T.prototype.isHeld, mark: T.prototype.mark, \
           plus: function () {{ throw new Error('inner'); }}, getName: T.prototype.getName }}], 2); }} catch (e) {{ e2 = e; }} \
         var g = new T(0); Object.defineProperty(g, 'name', {{ get: function () {{ throw new RangeError('getter'); }} }}); \
         var e3; try {{ run([g], 1); }} catch (e) {{ e3 = e; }} \
         [String(e1).slice(0, 9), String(e2), String(e3), e3.stack.split(String.fromCharCode(10)).length, r.length].join('|')"
    ));
    assert!(inlined > 0, "nothing inlined: {r}");
}

#[test]
fn opt_inline_this_and_arguments() {
    // Sloppy callees get the global object for `this` (not inlined), strict ones
    // the value as passed; callees reading `arguments` or their function
    // are not inlined or alias the call's values.
    let (r, _, _) = check_inline(
        "function sl() { return this === undefined ? 'u' : typeof this; } \
         function st() { 'use strict'; return this === undefined ? 'u' : typeof this; } \
         function args(a, b) { return arguments.length + (b === undefined ? 'n' : b); } \
         var self = function me(x) { return me === self ? x * 2 : -1; }; \
         function loop(n) { var s = ''; for (var i = 0; i < n; i++) { s = sl() + st() + st.call(5) + sl.call(5) + args(1) + args(1, 2) + self(i); } return s; } \
         var r = []; for (var k = 0; k < 200; k++) r.push(loop(3)); r.slice(198).join()",
    );
    assert!(!r.is_empty());
}

#[test]
fn opt_array_push() {
    // Appends to dense arrays run through the helper; frozen, sealed,
    // holey, non-writable-length arrays, array-likes, a prototype with
    // elements and a replaced `push` take the call (after a deopt).
    let (r, st) = check_opt(
        "function fill(a, n, v) { for (var i = 0; i < n; i++) a.push(i * v); return a.length; } \
         function one(a, v) { var n = 0; for (var i = 0; i < 2; i++) n = a.push(v); return n; } \
         var r = []; var a = []; r.push(fill(a, 50, 1.5), a[49]); \
         var f = Object.freeze([1]); try { one(f, 2); } catch (e) { r.push(String(e).slice(0, 9)); } \
         var s = Object.seal([1]); try { one(s, 2); } catch (e) { r.push(String(e).slice(0, 9)); } \
         var h = [1, , 3]; h.length = 6; r.push(one(h, 'x'), h.length, 3 in h); \
         var nl = [1, 2]; Object.defineProperty(nl, 'length', { writable: false }); try { one(nl, 0); } catch (e) { r.push(String(e).slice(0, 9)); } \
         var like = { length: 1, push: Array.prototype.push }; r.push(one(like, 7), like[2]); \
         function Sub() {} Sub.prototype = Object.create(Array.prototype); Object.defineProperty(Sub.prototype, '0', { set: function (v) { r.push('setter ' + v); }, configurable: true }); \
         var sub = new Sub(); r.push(Array.prototype.push.call(sub, 9)); \
         var w = [9]; w.push = function (v) { return -v; }; r.push(one(w, 4)); \
         var big = []; for (var k = 0; k < 20; k++) fill(big, 10, k); r.push(big.length, big[199]); \
         var objs = []; for (var k = 0; k < 30; k++) one(objs, { k: k }); r.push(objs.length, objs[59].k); \
         r.join()",
    );
    assert!(st.0 > 0, "nothing optimized: {r}");
}

#[test]
fn opt_shape_checks_reused_and_invalidated() {
    // Reads of the same object in one run share its handle and shape
    // checks; a getter, a valueOf, a call or a store in between (which may
    // change the shape or move the object) makes the next read check again.
    let (r, _) = check_opt(
        "function P(a, b, c) { this.a = a; this.b = b; this.c = c; } \
         var q = { get g() { if (this.victim) { delete this.victim.b; this.victim.z = 1; } return 1; }, victim: null }; \
         var v = { valueOf: function () { if (q.victim) q.victim.c = 'changed'; return 2; } }; \
         function f(o, n) { var s = 0; for (var i = 0; i < n; i++) { var x = o.a + o.b * 2 + o.c; var y = q.g; var z = o.b; var w = o.a * v; s += x + y + (z === undefined ? 100 : z) + w + o.c; } return s; } \
         var ps = []; for (var i = 0; i < 10; i++) ps.push(new P(i, i + 1, i + 2)); \
         var r = []; for (var k = 0; k < 40; k++) r.push(f(ps[k % 10], 5)); \
         q.victim = ps[3]; r.push(f(ps[3], 2)); q.victim = null; \
         r.push(f({ c: 1, b: 2, a: 3 }, 2)); r.push(f(ps[4], 3)); r.join()",
    );
    assert!(!r.is_empty());
}

#[test]
fn nan_boxed_values() {
    // NaNs with payloads (typed arrays, `Math.atanh(42)` from the C
    // runtime) must stay Numbers; truthiness and equality of every kind
    // without helpers; empty strings from anywhere are falsy.
    let r = check_compiled(
        "var f64 = new Float64Array(4), u32 = new Uint32Array(f64.buffer), \
         f32 = new Float32Array(2), u32b = new Uint32Array(f32.buffer); \
         u32[0] = 0xffffffff; u32[1] = 0xffffffff; u32[2] = 1; u32[3] = 0xfffc0000; \
         u32b[0] = 0xffc00001; \
         function kinds(a) { var r = []; for (var v of a) { \
           r.push(typeof v, v ? 1 : 0, !v, v === v, v == null, v === undefined); } \
           return r.join(); } \
         function eqs(a) { var r = []; for (var x of a) for (var y of a) \
           r.push(x === y ? 1 : 0, x == y ? 1 : 0); return r.join(''); } \
         var o = {}, s = Symbol('s'); \
         var vals = [f64[0], f64[1], f32[0], Math.atanh(42), Math.min(NaN, -1.25), \
           0, -0, 1, '', 'a'.slice(1), String(''), 'ab', 'a' + 'b', true, false, \
           null, undefined, o, {}, s, 10n, 0n, [] + '']; \
         var out = ''; for (var i = 0; i < 3; i++) out = kinds(vals) + '|' + eqs(vals); \
         out.length + ':' + out.slice(0, 120)",
    );
    assert!(r.starts_with("string "), "{r}");
}

#[test]
fn opt_polymorphic_own_data_loads() {
    // Loads that saw 2-3 shapes compile to a shape chain; a new shape, a
    // dictionary-mode object, an accessor and a deleted property miss.
    let (r, _) = check_opt(
        "var objs = []; \
         for (var i = 0; i < 30; i++) { \
           if (i % 3 == 0) objs.push({ x: i, y: 1 }); \
           else if (i % 3 == 1) objs.push({ a: 0, x: i, y: 2 }); \
           else objs.push({ b: 0, c: 1, x: 'x' + i, y: 3 }); } \
         function sum(objs) { var s = ''; for (var j = 0; j < objs.length; j++) { \
           var o = objs[j]; s += o.x + ':' + o.y + ','; } return s; } \
         var out = []; for (var k = 0; k < 30; k++) out.push(sum(objs).length); \
         objs.push({ z: 1, x: 7, y: 8 }); out.push(sum(objs)); \
         var d = { x: 1, y: 2 }; delete d.x; d.x = 5; objs.push(d); out.push(sum(objs)); \
         objs.push({ get x() { return 'g'; }, y: 0 }); out.push(sum(objs)); \
         delete objs[1].x; out.push(sum(objs)); out.join('|').length + out.slice(-1)[0]",
    );
    assert!(r.starts_with("string "), "{r}");
}

#[test]
fn opt_known_shape_across_branches_and_slow_paths() {
    // The shape checked by `b.x` is reused across a branch, an element
    // load and a Number store into an own slot. A getter run by the element
    // load's slow path (a hole) moves `x` to another slot: the slow path's
    // check of the shape fails and the code leaves after the load, and the
    // recompiled code no longer keeps the shape across it. A store that
    // adds a property on one side of a branch leaves nothing known after
    // the join.
    let src = "function Box(x, y) { this.x = x; this.y = y; } \
         var box = new Box(1, 2), arr = [1, 2, 3, , 5], gets = 0; \
         var p = Object.create(Array.prototype); Object.setPrototypeOf(arr, p); \
         Object.defineProperty(p, 3, { configurable: true, \
           get: function () { gets++; if (gets == 150) { delete box.x; box.x = 1000; } return 4; } }); \
         function f(b, a, n, flag) { var s = 0; \
           for (var i = 0; i < n; i++) { \
             s += b.x; \
             if (s > 1e9) s = 0; \
             s += a[i % 5]; \
             b.y = s; \
             s += b.x * 2; \
             if (flag && i == 3) b.w = i; \
             s += b.x; } \
           return s + b.y; } \
         var out = []; \
         for (var k = 0; k < 100; k++) out.push(f(box, arr, 10, false)); \
         var c = new Box(3, 4); \
         for (var k = 0; k < 20; k++) out.push(f(c, arr, 10, k == 5)); \
         out.join()";
    let (r, _) = check_opt(src);
    assert!(r.starts_with("string "), "{r}");
    // With warm inline caches (the optimizing tier's threshold above 0):
    // JSIR keeps no shape knowledge across an instruction that may run
    // JavaScript, so the getter's change needs no deopt.
    let (got, _) = eval_opt(src, 0, 20);
    assert_eq!(got, r);
}

/// `check`, and the same result with int32 words disabled (every Number a
/// double; see `oxide_js_vm::value::int32_words`).
fn check_int32(src: &str) -> String {
    oxide_js_vm::value::set_int32_words(false);
    let off = eval(&mut new_vm(), src);
    let (forced_off, _) = eval_opt(src, 0, 0);
    oxide_js_vm::value::set_int32_words(true);
    let (r, _) = check(src);
    assert_eq!(r, off, "int32 words on / off, script:\n{src}");
    assert_eq!(r, forced_off, "int32 words on / forced off, script:\n{src}");
    r
}

/// Prelude of the int32 tests: `h` shows -0.
const H: &str =
    "function h(v) { return typeof v === 'number' && v === 0 && 1 / v < 0 ? '-0' : String(v); } ";

#[test]
fn int32_negative_zero_and_equalities() {
    let r = check_int32(&format!(
        "{H} function f(i) {{ var z = i - i, one = (i | 1) & 1, onef = 0.25 * 4, nz = (i & 0) * -1; \
           return [h(z), h(nz), h(-z), h(z * -1), h(-5 % 5), h(-2147483648 % -1), h(0 / -3), \
             one === onef, one == onef, Object.is(one, onef), one !== onef, z === nz, Object.is(z, nz), \
             Object.is(-z, -0), one == '1', z == false, z == null, typeof one, !z, !!one].join(); }} \
         var out = []; for (var i = 0; i < 40; i++) out.push(f(i)); out[0] + '|' + (out.join() === Array(41).join(out[0] + ',').slice(0, -1))"
    ));
    assert_eq!(
        r,
        "string 0,-0,-0,-0,-0,-0,-0,true,true,true,false,true,false,true,true,true,false,number,true,true|true"
    );
}

#[test]
fn int32_overflow_boundaries() {
    let r = check_int32(&format!(
        "{H} function f(k) {{ var mx = 2147483647 + k, mn = -2147483648 + k, p = mx, q = mn; p++; q--; \
           return [h(mx + 1), h(mn - 1), h(mn * -1), h(-mn), h(mn / -1), h(mx * 2), h(p), h(q), \
             h(1 << 31), h((1 << 31) >>> 0), h(-1 >>> 0), h(~mx), h(~mn), h(mx + 1 | 0), h(mn % 2), h(-mx - 1)].join(); }} \
         var out = []; for (var i = 0; i < 40; i++) out.push(f(i & 0)); out[39]"
    ));
    assert_eq!(
        r,
        "string 2147483648,-2147483649,2147483648,2147483648,2147483648,4294967294,2147483648,-2147483649,\
         -2147483648,2147483648,4294967295,-2147483648,2147483647,-2147483648,-0,-2147483648"
    );
}

#[test]
fn int32_map_set_keys() {
    let r = check_int32(&format!(
        "{H} function f(i) {{ var one = (i | 1) & 1, onef = 0.25 * 4, z = i - i, nz = (i & 0) * -1; \
           var m = new Map(); m.set(one, 'int'); m.set(onef, 'double'); m.set(z, 'zero'); m.set(nz, 'negzero'); \
           var s = new Set([one, onef, z, nz, i | 0, i * 1.0, (i << 1) >> 1]); \
           return [m.size, m.get(1), m.get(-0), [...m.keys()].map(h).join('/'), s.size, s.has(i + 0.5 - 0.5), \
             h([...new Set([nz])][0]), [one].includes(onef), [nz].includes(z), [z].indexOf(nz), [onef].indexOf(one)].join(); }} \
         var out = []; for (var i = 0; i < 40; i++) out.push(f(i)); out[0] + '|' + out[7]"
    ));
    assert_eq!(
        r,
        "string 2,double,negzero,1/0,2,true,0,true,true,0,0|2,double,negzero,1/0,3,true,0,true,true,0,0"
    );
}

#[test]
fn int32_array_and_typed_array_indices() {
    let r = check_int32(
        "function f(i) { var one = (i | 1) & 1, onef = 0.25 * 4, z = i - i, nz = (i & 0) * -1; \
           var arr = [10, 20, 30, 40], o = {}; \
           o[i & 3] = 'a'; o[(i & 3) * 1.0] = 'b'; o[nz] = 'c'; o[one] = 'd'; \
           var r = [arr[one], arr[onef], arr[z], arr[nz], Object.keys(o).join('/'), (one in arr), (onef in arr)]; \
           arr[one] = 'x'; arr[onef + 1] = 'y'; arr[arr.length] = 'z'; r.push(arr.join('/'), arr.length, arr.length - 5); \
           var ta = new Int8Array(4), u8 = new Uint8ClampedArray(4), f64 = new Float64Array(2), u32 = new Uint32Array(2); \
           ta[i & 3] = i * 50 | 0; ta[one] = 300; ta[z] = -129; u8[one] = 300; u8[z] = -5; u8[2] = 1.5; u8[3] = 2.5; \
           f64[z] = nz; f64[one] = 2147483647 + z; u32[0] = -1; u32[1] = -2147483648; \
           r.push(ta.join(), u8.join(), 1 / f64[0], f64[1], u32.join(), u32[0] | 0, 'abc'.length + one, [1, 2].length * -0); \
           return r.join(); } \
         var out = []; for (var i = 0; i < 40; i++) out.push(f(i)); out[0] + '|' + out[39]",
    );
    assert_eq!(
        r,
        "string 20,20,10,10,0/1,true,true,10/x/y/40/z,5,0,127,44,0,0,0,255,2,2,-Infinity,2147483647,4294967295,2147483648,-1,4,0\
         |20,20,10,10,0/1/3,true,true,10/x/y/40/z,5,0,127,44,0,-98,0,255,2,2,-Infinity,2147483647,4294967295,2147483648,-1,4,0"
    );
}

#[test]
fn int32_json_and_to_string() {
    let r = check_int32(&format!(
        "{H} function f(i) {{ var one = (i | 1) & 1, nz = (i & 0) * -1, mn = -2147483648 + (i & 0); \
           return [JSON.stringify({{ a: one, b: nz, c: [i - i, mn, i >> 1] }}), String(one), String(nz), nz + '', \
             (i | 0).toString(2), mn.toString(16), one.toFixed(2), (i - i).toPrecision(3), (i >>> 0).toExponential(1), \
             JSON.parse('[1,-0,1.0]').map(h).join('/'), `${{one}}`, one + 'x', [one, nz].join('/')].join(); }} \
         var out = []; for (var i = 0; i < 40; i++) out.push(f(i)); out[5]"
    ));
    assert_eq!(
        r,
        "string {\"a\":1,\"b\":0,\"c\":[0,-2147483648,2]},1,0,0,101,-80000000,1.00,0.00,5.0e+0,1/-0/1,1,1x,1/0"
    );
}

// ------------------------------------------------- OXJS_JIT_MAP

/// `OXJS_JIT_MAP` is read once per process: the test runs itself again in
/// a child process with the variable set, then reads the child's map.
#[test]
fn jit_map_records_code_regions_and_reasons() {
    const CHILD: &str = "OXJS_JIT_MAP_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let (mut vm, jit) = opt_vm(0, 0);
        let r = eval(
            &mut vm,
            "function sum(n) { var s = 0; for (var i = 0; i < n; i++) s = s + i * 0.5; return s; } \
             function grow(n) { var x = 2147483600; for (var i = 0; i < n; i++) x = x + 1; return x; } \
             function* gen() { yield 1; yield 2; } \
             var t = 0; for (const v of gen()) t += v; \
             [sum(100), grow(10), grow(100), t].join()",
        );
        assert_eq!(r, "string 2475,2147483610,2147483700,3");
        drop(vm);
        drop(jit);
        return;
    }
    let dir = std::env::temp_dir().join(format!("oxjs-jit-map-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let prefix = dir.join("m");
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::jit_map_records_code_regions_and_reasons",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .env("OXJS_JIT_MAP", &prefix)
        .output()
        .unwrap();
    assert!(out.status.success(), "child failed: {out:?}");
    let maps: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(maps.len(), 1, "{maps:?}");
    let text = std::fs::read_to_string(&maps[0]).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let lines: Vec<Vec<&str>> = text.lines().map(|l| l.split('\t').collect()).collect();
    let index_of = |name: &str| {
        lines
            .iter()
            .find(|f| f[0] == "func" && f[4] == name)
            .map(|f| (f[1], f[2]))
            .unwrap_or_else(|| panic!("no func line for {name}:\n{text}"))
    };
    let has = |kind: &str, (jit, index): (&str, &str), rest: &[&str]| {
        lines
            .iter()
            .any(|f| f[0] == kind && f[1] == jit && f[2] == index && f[3..].starts_with(rest))
    };
    let sum = index_of("sum");
    let grow = index_of("grow");
    let generator = index_of("gen");
    // The baseline's tier: `tpl` when the template baseline is on.
    assert!(
        has("code", sum, &["base"]) || has("code", sum, &["tpl"]),
        "{text}"
    );
    assert!(has("code", sum, &["jsir"]), "{text}");
    assert!(has("noopt", generator, &["generator"]), "{text}");
    assert!(has("deopt", grow, &[]), "{text}");
    assert!(
        lines.iter().any(|f| f[0] == "free" && f[1] == sum.0),
        "{text}"
    );
    // Regions are non-empty and disjoint.
    let mut regions: Vec<(u64, u64)> = lines
        .iter()
        .filter(|f| f[0] == "code")
        .map(|f| {
            let start = u64::from_str_radix(f[4], 16).unwrap();
            let len: u64 = f[5].parse().unwrap();
            assert!(start != 0 && len > 0, "{text}");
            (start, start + len)
        })
        .collect();
    regions.sort_unstable();
    assert!(regions.windows(2).all(|w| w[0].1 <= w[1].0), "{text}");
}

#[test]
fn stats_file_names_take_the_process_id() {
    let pid = std::process::id().to_string();
    assert_eq!(
        crate::stats_path("stats-{pid}.txt"),
        format!("stats-{pid}.txt")
    );
    assert_eq!(crate::stats_path("plain.txt"), "plain.txt");
    assert!(crate::unix_ms() > 1_600_000_000_000);
}

/// Built-ins that compiled calls answer without a native activation
/// (`NativeSpecial::Pure`, `hasOwnProperty` and its `.call`), the direct
/// native-call path, and their fallbacks (proxies, redefinitions, more
/// arguments than inline, throwing coercions).
#[test]
fn native_call_fast_paths() {
    check(
        "var r = []; var vs = [0, -0, NaN, 1, -1.5, 2.5, -2.5, 0.49999999999999994, -0.5, 1e300, -Infinity, \
         '1', 's', null, undefined, true, {}, [], Symbol.iterator, 10n]; \
         for (var k = 0; k < 4; k++) for (var i = 0; i < vs.length; i++) { var a = vs[i], b = vs[(i + k) % vs.length]; \
           r.push(Object.is(a, b) ? 1 : 0); r.push(Object.is(a, a) ? 1 : 0); \
           r.push(typeof a === 'symbol' || typeof a === 'bigint' ? '-' : String(Object.is(Math.round(a), -0)) + Math.round(a)); \
           r.push(typeof a === 'symbol' ? '-' : isNaN(a)); r.push(Array.isArray(a)); } \
         r.push(Object.is(), Object.is(0), Math.round(), isNaN(), Array.isArray(), Array.isArray(new Proxy([], {}))); \
         r.push(Object.is('a' + 'b', 'ab'), Object.is(2n ** 64n, 2n ** 64n), Object.is(Symbol(), Symbol())); \
         try { isNaN(Symbol()); } catch (e) { r.push(e.constructor.name); } \
         try { Math.round({ valueOf() { throw 7; } }); } catch (e) { r.push(e); } \
         r.push(Math.round({ valueOf() { return 2.5; } }), isNaN('x'), isNaN({}), Math.max(1, 2, 3, 4, 5, 6)); \
         r.join()",
    );
    check(
        "var o = { a: 1 }, p = Object.create(o); p.b = 2; var h = Object.prototype.hasOwnProperty; var r = []; \
         for (var i = 0; i < 30; i++) { r.push(p.hasOwnProperty('a'), p.hasOwnProperty('b'), h.call(p, 'b'), \
           h.call(o, 'a'), Object.prototype.hasOwnProperty.call([1, 2], i % 3), h.call('str', 1), h.apply(p, ['b'])); } \
         try { h.call(null, 'a'); } catch (e) { r.push(e.constructor.name); } \
         try { h.call(undefined); } catch (e) { r.push(e.constructor.name); } \
         r.push(h.call(new Proxy({ z: 1 }, {}), 'z'), h.call(p, { toString() { return 'b'; } })); \
         function f(x) { return x + this.k; } var t = { k: 1 }; \
         for (var j = 0; j < 20; j++) r.push(f.call(t, j), f.apply(t, [j])); \
         Math.round = function (x) { return 'mine' + x; }; Object.is = () => 'is'; \
         for (var j = 0; j < 5; j++) r.push(Math.round(j), Object.is(j, j)); \
         r.join()",
    );
}

/// The built-ins answered without an activation (`Vm::pure_native`, from
/// the interpreter and from compiled calls) give what the built-ins
/// themselves give through `Reflect.apply`, for every kind of receiver and
/// argument, and leave conversions with side effects, exceptions and
/// redefinitions to the built-ins.
#[test]
fn pure_natives_match_the_builtins() {
    let (r, _) = check(
        "var vs = [0, -0, NaN, 1, -1, 1.5, -1.5, 2.5, 0.5, -0.5, 3, 7, 65, 97, 65536, 65601, 2147483647, -2147483648, \
           4294967295, 4294967296, 9007199254740991, 9007199254740992, 1e21, 1e300, -1e-7, Infinity, -Infinity, \
           '', ' ', '1', ' 12 ', '0x10', '1e3', 'a', 'abc', 'bcabca', 'NaN', '-0', 'Infinity', '\\u00e9\\ud83d\\ude00x', \
           null, undefined, true, false, {}, [], [5], { valueOf() { return 2; } }, { toString() { return 'b'; } }, \
           function () {}, new String('abc'), new Number(5), /b/]; \
         var bad = []; var n = 0; \
         function same(x, y) { return Object.is(x, y); } \
         function ref(f, t, a) { try { return Reflect.apply(f, t, a); } catch (e) { return 'throw ' + e.constructor.name; } } \
         function ck(name, got, f, t, a) { n++; var w = ref(f, t, a); if (!same(got, w)) bad.push(name + '(' + typeof t + ' ' + String(t) + ';' + a.map(String).join() + ')=' + String(got) + ' want ' + String(w)); } \
         function t1(a) { \
           var x; \
           try { x = Math.abs(a); } catch (e) { x = 'throw ' + e.constructor.name; } ck('abs', x, Math.abs, Math, [a]); \
           try { x = Math.floor(a); } catch (e) { x = 'throw ' + e.constructor.name; } ck('floor', x, Math.floor, Math, [a]); \
           try { x = Math.ceil(a); } catch (e) { x = 'throw ' + e.constructor.name; } ck('ceil', x, Math.ceil, Math, [a]); \
           try { x = Math.trunc(a); } catch (e) { x = 'throw ' + e.constructor.name; } ck('trunc', x, Math.trunc, Math, [a]); \
           try { x = Math.sqrt(a); } catch (e) { x = 'throw ' + e.constructor.name; } ck('sqrt', x, Math.sqrt, Math, [a]); \
           try { x = Math.sign(a); } catch (e) { x = 'throw ' + e.constructor.name; } ck('sign', x, Math.sign, Math, [a]); \
           try { x = Math.fround(a); } catch (e) { x = 'throw ' + e.constructor.name; } ck('fround', x, Math.fround, Math, [a]); \
           try { x = Math.clz32(a); } catch (e) { x = 'throw ' + e.constructor.name; } ck('clz32', x, Math.clz32, Math, [a]); \
           try { x = Math.log(a); } catch (e) { x = 'throw ' + e.constructor.name; } ck('log', x, Math.log, Math, [a]); \
           try { x = Math.round(a); } catch (e) { x = 'throw ' + e.constructor.name; } ck('round', x, Math.round, Math, [a]); \
           try { x = Math.max(a); } catch (e) { x = 'throw ' + e.constructor.name; } ck('max1', x, Math.max, Math, [a]); \
           try { x = Math.min(a); } catch (e) { x = 'throw ' + e.constructor.name; } ck('min1', x, Math.min, Math, [a]); \
           try { x = isNaN(a); } catch (e) { x = 'throw ' + e.constructor.name; } ck('isNaN', x, isNaN, undefined, [a]); \
           try { x = isFinite(a); } catch (e) { x = 'throw ' + e.constructor.name; } ck('isFinite', x, isFinite, undefined, [a]); \
           ck('N.isFinite', Number.isFinite(a), Number.isFinite, Number, [a]); \
           ck('N.isNaN', Number.isNaN(a), Number.isNaN, Number, [a]); \
           ck('N.isInteger', Number.isInteger(a), Number.isInteger, Number, [a]); \
           ck('N.isSafeInteger', Number.isSafeInteger(a), Number.isSafeInteger, Number, [a]); \
           try { x = Number(a); } catch (e) { x = 'throw ' + e.constructor.name; } ck('Number', x, Number, undefined, [a]); \
           try { x = String(a); } catch (e) { x = 'throw ' + e.constructor.name; } ck('String', x, String, undefined, [a]); \
           try { x = String.fromCharCode(a); } catch (e) { x = 'throw ' + e.constructor.name; } ck('fromCharCode', x, String.fromCharCode, String, [a]); \
           try { x = a.toString(); } catch (e) { x = 'throw ' + e.constructor.name; } \
           if (typeof a === 'number') ck('toString', x, Number.prototype.toString, a, []); \
         } \
         function t2(a, b) { \
           var x; \
           try { x = Math.imul(a, b); } catch (e) { x = 'throw ' + e.constructor.name; } ck('imul', x, Math.imul, Math, [a, b]); \
           try { x = Math.max(a, b); } catch (e) { x = 'throw ' + e.constructor.name; } ck('max', x, Math.max, Math, [a, b]); \
           try { x = Math.min(a, b); } catch (e) { x = 'throw ' + e.constructor.name; } ck('min', x, Math.min, Math, [a, b]); \
           try { x = Math.max(a, b, a); } catch (e) { x = 'throw ' + e.constructor.name; } ck('max3', x, Math.max, Math, [a, b, a]); \
           try { x = Number(a, b); } catch (e) { x = 'throw ' + e.constructor.name; } ck('Number2', x, Number, undefined, [a, b]); \
           try { x = String.fromCharCode(a, b); } catch (e) { x = 'throw ' + e.constructor.name; } ck('fromCharCode2', x, String.fromCharCode, String, [a, b]); \
           if (a != null) { \
             try { x = a.charCodeAt(b); } catch (e) { x = 'throw ' + e.constructor.name; } \
             if (typeof a === 'string') ck('charCodeAt', x, String.prototype.charCodeAt, a, [b]); \
             try { x = a.includes(b); } catch (e) { x = 'throw ' + e.constructor.name; } \
             if (typeof a === 'string') ck('includes', x, String.prototype.includes, a, [b]); \
             try { x = a.indexOf(b); } catch (e) { x = 'throw ' + e.constructor.name; } \
             if (typeof a === 'string') ck('indexOf', x, String.prototype.indexOf, a, [b]); \
             try { x = a.toString(b); } catch (e) { x = 'throw ' + e.constructor.name; } \
             if (typeof a === 'number') ck('toString1', x, Number.prototype.toString, a, [b]); \
           } \
         } \
         function t3(a, b, c) { \
           var x; \
           try { x = a.includes(b, c); } catch (e) { x = 'throw ' + e.constructor.name; } ck('includes2', x, String.prototype.includes, a, [b, c]); \
           try { x = a.indexOf(b, c); } catch (e) { x = 'throw ' + e.constructor.name; } ck('indexOf2', x, String.prototype.indexOf, a, [b, c]); \
           try { x = a.charCodeAt(c, b); } catch (e) { x = 'throw ' + e.constructor.name; } ck('charCodeAt2', x, String.prototype.charCodeAt, a, [c, b]); \
         } \
         for (var i = 0; i < vs.length; i++) t1(vs[i]); \
         for (var i = 0; i < vs.length; i++) for (var j = 0; j < vs.length; j++) t2(vs[i], vs[j]); \
         var ss = ['', 'a', 'abc', 'bcabca', '\\u00e9\\ud83d\\ude00x'], qs = ['', 'a', 'bc', 'ca', 'x', '\\ude00']; \
         for (var i = 0; i < ss.length; i++) for (var j = 0; j < qs.length; j++) for (var k = 0; k < vs.length; k++) t3(ss[i], qs[j], vs[k]); \
         var x0; \
         try { x0 = Math.abs(); } catch (e) { x0 = 'throw'; } ck('abs0', x0, Math.abs, Math, []); \
         ck('imul0', Math.imul(), Math.imul, Math, []); ck('imul1', Math.imul(3), Math.imul, Math, [3]); \
         ck('max0', Math.max(), Math.max, Math, []); ck('min0', Math.min(), Math.min, Math, []); \
         ck('isNaN0', isNaN(), isNaN, undefined, []); ck('isFinite0', isFinite(), isFinite, undefined, []); \
         ck('Number0', Number(), Number, undefined, []); ck('String0', String(), String, undefined, []); \
         ck('fcc0', String.fromCharCode(), String.fromCharCode, String, []); \
         ck('cca0', 'abc'.charCodeAt(), String.prototype.charCodeAt, 'abc', []); \
         ck('inc0', 'undefined'.includes(), String.prototype.includes, 'undefined', []); \
         ck('idx0', 'xundefined'.indexOf(), String.prototype.indexOf, 'xundefined', []); \
         bad.length ? bad.slice(0, 20).join('\\n') : 'ok ' + n",
    );
    assert!(r.starts_with("string ok "), "{r}");
    // Symbols and BigInts throw (or not) as the built-ins do; conversions
    // with side effects run once and in order.
    let (r, _) = check(
        "var r = []; var log = []; \
         function t(f) { try { r.push(String(f())); } catch (e) { r.push(e.constructor.name); } } \
         for (var k = 0; k < 6; k++) { \
           t(() => Math.floor(Symbol())); t(() => Math.floor(1n)); t(() => Math.imul(1n, 2)); t(() => Math.max(1, 2n)); \
           t(() => isNaN(1n)); t(() => isFinite(Symbol())); t(() => Number(10n)); t(() => Number(Symbol())); \
           t(() => String(Symbol('s'))); t(() => String(10n)); t(() => Number.isInteger(1n)); t(() => Number.isNaN(Symbol())); \
           t(() => 'abc'.charCodeAt(1n)); t(() => 'abc'.includes(/b/)); t(() => 'abc'.indexOf(/b/)); \
           t(() => 'a1b'.includes(1)); t(() => 'a1b'.indexOf(1)); t(() => 'anullb'.indexOf(null)); \
           t(() => String.fromCharCode(1n)); t(() => (5).toString(2)); t(() => (5).toString(1)); \
           t(() => Number.prototype.toString.call('x')); t(() => String.prototype.charCodeAt.call(null, 0)); \
           var o = { valueOf() { log.push('v' + k); return 3; } }; \
           t(() => Math.imul(o, o)); t(() => Math.max(o, 1)); t(() => 'abcdef'.charCodeAt(o)); \
           t(() => 'abcdef'.indexOf('e', o)); t(() => isFinite(o)); t(() => Number(o)); \
           var q = { toString() { log.push('s' + k); return 'cd'; } }; \
           t(() => 'abcdef'.includes(q)); t(() => 'abcdef'.indexOf(q)); t(() => String(q)); \
         } \
         r.join() + '|' + log.join()",
    );
    let one = "TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,10,TypeError,Symbol(s),10,false,false,\
               TypeError,TypeError,-1,true,1,1,TypeError,101,RangeError,TypeError,TypeError,\
               9,3,100,4,true,3,true,2,cd";
    let want_r = vec![one.replace(' ', ""); 6].join(",");
    let want_log = (0..6)
        .map(|k| format!("v{k},v{k},v{k},v{k},v{k},v{k},v{k},s{k},s{k},s{k}"))
        .collect::<Vec<_>>()
        .join(",");
    assert_eq!(r, format!("string {want_r}|{want_log}"));
    // Redefined and replaced built-ins, wrong receivers, a patched
    // prototype: the call goes where the program says.
    let (r, _) = check(
        "var r = []; function f(s, i) { return s.charCodeAt(i); } function g(a, b) { return Math.imul(a, b); } \
         function h(s, q) { return s.includes(q); } function n(x) { return Number(x); } function ts(x) { return x.toString(); } \
         for (var k = 0; k < 40; k++) { \
           if (k == 20) { String.prototype.charCodeAt = function (i) { return 'cc' + i + this; }; Math.imul = (a, b) => a + '*' + b; \
             String.prototype.includes = String.prototype.indexOf; \
             Number.prototype.toString = function () { return 'n' + (this + 1); }; Number = function (x) { return 'N' + x; }; } \
           if (k == 30) { var o = { charCodeAt: ''.codePointAt, includes: [].includes, 0: 'q', length: 1 }; \
             r.push(f(o, 0), h(o, 'q'), ts(o)); } \
           r.push(f('abc', k % 4), g(k, 3), h('abc', 'c'), n('0x1' + k % 2), ts(k)); \
         } \
         var cca = 'x'.charCodeAt; \
         r.join()",
    );
    assert!(
        r.starts_with("string 97,0,true,16,0,98,3,true,17,1,"),
        "{r}"
    );
    assert!(r.contains("cc0abc,20*3,2,N0x10,n21"), "{r}");
    assert!(r.contains(",91,true,[object Object],cc2abc,30*3,"), "{r}");
}

/// Call sites of several callees (`rt::CallSite::poly`): each callee's
/// frame is pushed from its own template, whatever the order of the
/// calls, with the receiver, the arguments, the environment and the
/// realm of the function called; more callees than ways, natives, bound
/// functions, classes, throwing and recursive callees between them.
#[test]
fn polymorphic_call_sites() {
    let (r, _) = check(
        "'use strict'; var r = []; \
         function mk(k) { return function (a, b) { return k + ':' + a + ':' + b + ':' + arguments.length + ':' + (this === undefined ? 'u' : this.n); }; } \
         var fs = [mk('p'), mk('q'), function a1(a) { return 'a1' + a; }, function a3(a, b, c) { return 'a3' + a + b + c; }, \
           Function('return (function () { return typeof this + (this === globalThis); })')(), \
           (a, b) => 'arrow' + a + b, Math.max, mk('z').bind({ n: 'bound' }, 9), \
           function thrower(a) { if (a % 7 == 3) throw new Error('t' + a); return 'ok' + a; }, \
           function rec(a) { return a > 60 ? rec.call(this, a - 61) + 1 : a; }, \
           class K { constructor() { this.n = 1; } static s(a) { return 'K' + a; } }.s]; \
         function call(f, t, a, b) { return f(a, b); } \
         function callm(o, a, b) { return o.m(a, b); } \
         function run(n, order) { \
           for (var i = 0; i < 200; i++) { var k = order(i) % n; var f = fs[k]; \
             try { r.push(call(f, null, i, k)); } catch (e) { r.push('E' + e.message); } \
             try { r.push(callm({ m: f, n: 'o' + k }, i, k)); } catch (e) { r.push('E' + e.message); } } } \
         run(2, i => i); run(2, i => i >> 3); run(3, i => i * 7); run(4, i => i); run(5, i => i * 3); \
         run(fs.length, i => i); run(fs.length, i => i * i + (i >> 2)); run(1, i => 0); run(4, i => 3 - i % 4); \
         r.join()",
    );
    assert!(
        r.starts_with("string p:0:0:2:u,p:0:0:2:o0,q:1:1:2:u,q:1:1:2:o1,"),
        "{r}"
    );
    assert!(r.contains("Et52"), "{r}");
    assert!(r.contains("objectfalse"), "{r}");
    assert!(r.contains("objecttrue"), "{r}");
    // Callees replaced, recompiled and collected while a site has ways for
    // them; a callee that changes the site's callees while it runs; deep
    // recursion through a polymorphic site ends as the stack limit says.
    check(
        "var r = []; var fs = []; \
         function call(f, a) { return f(a); } \
         for (var gen = 0; gen < 30; gen++) { \
           fs = [0, 1, 2, 3, 4].map(k => Function('a', 'return a + ' + (gen * 10 + k))); \
           for (var i = 0; i < 40; i++) r.push(call(fs[i % (1 + gen % 5)], i)); \
           if (gen % 7 == 0 && typeof gc === 'function') gc(); } \
         function a(x) { if (x > 0) { fs[0] = b; return call(fs[x % 2], x - 1) + 1; } return 0; } \
         function b(x) { if (x > 0) { fs[1] = a; return call(fs[(x + 1) % 2], x - 1) + 2; } return 0; } \
         fs = [a, b]; for (var i = 0; i < 50; i++) r.push(call(fs[i % 2], i % 9)); \
         function deep1(n) { return call(n % 2 ? deep1 : deep2, n + 1); } function deep2(n) { return call(n % 3 ? deep1 : deep2, n + 1); } \
         for (var i = 0; i < 3; i++) { try { deep1(0); } catch (e) { r.push(e instanceof RangeError); } } \
         r.join()",
    );
}

/// `arguments.length` and `arguments[i]` read from the frame in compiled
/// code: indexes out of range, negative, fractional, strings and symbols,
/// more and fewer arguments than parameters, parameters assigned to,
/// strict and sloppy functions, and an arguments object that is made
/// after all (`arguments` escapes in a sibling path).
#[test]
fn arguments_read_from_the_frame() {
    let (r, _) = check(
        "var r = []; \
         function sum() { var s = 0; for (var i = 0; i < arguments.length; i++) s += arguments[i]; return s; } \
         function at(k) { return arguments[k]; } \
         function len() { return arguments.length; } \
         function copy() { for (var n = arguments.length, a = new Array(n), k = 0; k < n; k++) a[k] = arguments[k]; return a.join('/'); } \
         function mapped(a, b) { a = 'A'; var x = arguments[0]; arguments[1] = 'B'; return x + ':' + b + ':' + arguments.length; } \
         function strict(a, b) { 'use strict'; a = 'A'; return arguments[0] + ':' + arguments[1] + ':' + arguments.length; } \
         function odd() { return [arguments[-1], arguments[1.5], arguments['1'], arguments['length'], arguments[arguments.length], \
           arguments[4294967296], arguments[NaN], typeof arguments[Symbol.iterator], arguments['x']].join(); } \
         function proto() { return arguments[5]; } \
         function holes(i) { return arguments[i] === undefined; } \
         for (var k = 0; k < 40; k++) { \
           r.push(sum(), sum(k), sum(1, 2, k), sum(1, 2, 3, 4, 5, 6, 7, 8, 9, k), sum('a', k, {}), \
             at(0), at(1, 'x'), at(2, 'x'), at(k % 5, 1, 2, 3), at('1', 'q'), at(-0, 'z'), \
             len(), len(k), len(1, 2, 3), len.apply(null, new Array(k % 7)), len.call(null, 1, 2), \
             copy(), copy(k, 'b'), mapped(1, 2), mapped(1), mapped(), strict(1, 2), strict(1), \
             odd('p', 'q', 'r'), holes(0), holes(1, void 0), holes(3, 1, 2)); \
           if (k == 25) Object.prototype[5] = 'inherited'; \
           r.push(proto(), proto(0, 1, 2, 3, 4, 'own')); \
         } \
         delete Object.prototype[5]; \
         r.join()",
    );
    assert!(
        r.starts_with("string 0,0,3,45,0a0[object Object],0,x,,0,q,0,0,1,3,0,2,,0/b,A:B:2,A:undefined:1,undefined:undefined:0,1:2:2,1:undefined:1,,,q,3,,,,function,,false,true,true,,own,"),
        "{r}"
    );
    assert!(r.contains(",inherited,own,"), "{r}");
}

/// `for-of` and array destructuring over plain arrays keep no iterator
/// object (`Vm::lazy_array_iterator`): holes and inherited elements,
/// arrays changed while iterated, a `return` method that appears on the
/// iterator's prototypes (it gets the iterator object, at the right
/// position), iteration protocols that are not the built-in one,
/// generators suspended inside the loop, and other iterables.
#[test]
fn lazy_array_iteration() {
    let (r, _) = check(
        "var r = []; var AIP = Object.getPrototypeOf([][Symbol.iterator]()); \
         function d2(q) { var [a, b] = q; return a + '|' + b; } \
         function d3(q) { var [a, , c = 'dflt', ...rest] = q; return a + '|' + c + '|' + rest.join('+') + '|' + rest.length; } \
         function nest(q) { var [[a, b], [c] = ['C'], { x } = { x: 'X' }] = q; return a + b + c + x; } \
         function loop(q) { var s = ''; for (var v of q) s += v + ';'; return s; } \
         function brk(q, n) { var s = ''; for (var v of q) { if (v === n) break; s += v; } return s; } \
         function grow(q) { var s = ''; for (var v of q) { s += v; if (q.length < 6) q.push(v * 2); } return s; } \
         function shrink(q) { var s = ''; for (var v of q) { s += v; q.length = 2; } return s; } \
         function swap(a, b) { [a, b] = [b, a]; return a + ',' + b; } \
         function* gen(q) { for (var v of q) { var [x, y] = [v, yield v]; r.push('g' + x + y); } } \
         function thrower(q) { try { for (var v of q) { if (v == 2) throw new Error('boom'); } } catch (e) { return e.message; } } \
         for (var k = 0; k < 30; k++) { \
           r.push(d2([k, 2]), d2([1]), d2([]), d2([, 5]), d2('xy'), d2(new Set([7, 8, 9])), d3([1, 2, , 4, 5]), d3([1]), \
             nest([[1, 2]]), nest([[1, 2], [3], { x: 4 }]), loop([1, , 3]), loop([]), loop('ab'), brk([1, 2, 3, 4], 3), \
             grow([1, 2]), shrink([1, 2, 3, 4]), swap(k, 'z'), thrower([1, 2, 3])); \
           var g = gen([10, 20]); g.next(); g.next('a'); g.next('b'); \
           var g2 = gen([1, 2, 3]); g2.next(); g2.return(); \
           try { d2(null); } catch (e) { r.push(e.constructor.name); } \
           try { d2({}); } catch (e) { r.push(e.constructor.name); } \
           if (k == 10) { Array.prototype[1] = 'P'; r.push(d2([0]), d2([, , 3]), loop([, 2]), d3([9])); delete Array.prototype[1]; } \
           if (k == 12) { Object.defineProperty(Array.prototype, 0, { get() { r.push('get0'); return 'G'; }, configurable: true }); \
             r.push(d2([, 1]), loop([, 1])); delete Array.prototype[0]; } \
           if (k == 14) { var log = []; AIP.return = function () { log.push('ret' + typeof this.next + JSON.stringify(this.next())); return {}; }; \
             r.push(d2([1, 2, 3]), d2([1]), brk([5, 6, 7], 6), loop([1, 2]), thrower([1, 2, 3]), log.join('/')); delete AIP.return; } \
           if (k == 16) { var seen = []; Object.prototype.return = function () { seen.push(Object.getPrototypeOf(this) === AIP); return {}; }; \
             r.push(d2([1, 2, 3]), brk([5, 6, 7], 6), seen.join()); delete Object.prototype.return; } \
           if (k == 18) { var saved = Array.prototype[Symbol.iterator]; Array.prototype[Symbol.iterator] = function* () { yield 'mine'; yield this.length; }; \
             r.push(d2([1, 2, 3]), loop([1])); Array.prototype[Symbol.iterator] = saved; } \
           if (k == 20) { var savedNext = AIP.next; AIP.next = function () { return { done: false, value: 'N' }; }; \
             r.push(d2([1, 2]), brk([1, 2], 'N')); AIP.next = savedNext; } \
           if (k == 22) { var own = [1, 2]; own[Symbol.iterator] = function* () { yield 'own'; }; class Sub extends Array {} var sub = Sub.from([4, 5]); \
             r.push(d2(own), d2(sub), loop(sub), d2(new Proxy([6, 7], {}))); } \
         } \
         var s = r.join(), h = 0; for (var i = 0; i < s.length; i++) h = (h * 31 + s.charCodeAt(i)) % 1000000007; \
         h + ':' + s.length",
    );
    // What Node prints for the script (a digest of the joined results and
    // their length).
    assert_eq!(r, "string 112997334:5074");
}

/// Spread of packed arrays iterated the built-in way copies their
/// elements (`Vm::array_spread`); holes, inherited elements and getters,
/// replaced iteration protocols, other iterables and non-iterables take
/// the protocol.
#[test]
fn spread_of_arrays() {
    let (r, _) = check(
        "var r = []; \
         function f() { return arguments.length + ':' + Array.prototype.join.call(arguments, '+'); \
         } function g(a, b, ...c) { return a + '/' + b + '/' + c.join('+'); } var big = []; for (var i = 0; \
         i < 300; i++) big.push(i % 7 ? i : 's' + i); \
         var objs = [{ k: 1 }, [2], 'str', 4.5, null, undefined, 7n, Symbol.iterator]; for (var k = 0; \
         k < 30; k++) { var a = [k, 'x', 2.5], e = [], h = [1, , 3], h2 = [, ,]; h2.length = 3; \
         r.push([...a].join(), [...e].length, [0, ...a, ...e, ...a, 9].join(), [...h].join('|'), [...h2].length + String(1 in [...h2]), [...'ab', ...new Set([k, k, 1])].join(), f(...a), f(...a, ...e, k), g(...a, ...a), Math.max(...a.slice(0, 1), ...[3, 4]), [...big].length, [...big, ...big][301], [...objs].length, typeof [...objs][6], [...objs][0] === objs[0], [...[...a], ...[...[k]]].join()); \
         var c = [...a]; c.push(1); r.push(a.length, c.length); if (k == 8) { Array.prototype[1] = 'P'; \
         r.push([...h].join('|'), [...h2].join('|')); delete Array.prototype[1]; \
         } if (k == 10) { Object.defineProperty(Array.prototype, 1, { get() { r.push('get1'); \
         h.push('grown'); return 'G'; }, configurable: true }); r.push([...h].join('|')); \
         delete Array.prototype[1]; } if (k == 12) { var saved = Array.prototype[Symbol.iterator]; \
         Array.prototype[Symbol.iterator] = function* () { yield 'mine'; yield this.length; }; \
         r.push([...a].join(), f(...a)); Array.prototype[Symbol.iterator] = saved; \
         } if (k == 14) { var AIP = Object.getPrototypeOf([][Symbol.iterator]()); var sn = AIP.next; \
         var n = 0; \
         AIP.next = function () { return n++ < 2 ? { done: false, value: 'N' + n } : { done: true }; }; \
         r.push([...a].join(), [...a].join()); AIP.next = sn; } if (k == 16) { var own = [1, 2]; \
         own[Symbol.iterator] = function* () { yield 'own'; }; \
         class Sub extends Array {} var sub = Sub.from([4, 5]); var fr = Object.freeze([6, 7]); \
         r.push([...own].join(), [...sub].join(), [...fr, ...fr].join(), [...new Proxy([8, 9], {})].join(), Object.isFrozen([...fr])); \
         } if (k % 9 == 0 && typeof gc === 'function') gc(); } try { [...null]; \
         } catch (e2) { r.push(e2.constructor.name); } try { f(...5); \
         } catch (e3) { r.push(e3.constructor.name); } var s = r.join(), hh = 0; for (var i = 0; \
         i < s.length; i++) hh = (hh * 31 + s.charCodeAt(i)) % 1000000007; hh + ':' + s.length",
    );
    // What Node prints for the script (a digest of the joined results and
    // their length).
    assert_eq!(r, "string 617336074:4023");
}

/// `typeof` of objects inline: functions (plain, native, bound, class,
/// proxy of a function) and other objects, including compact ones.
#[test]
fn typeof_objects() {
    check(
        "function f() {} class C {} var vs = [{}, [], f, Math.max, f.bind(null), C, new Proxy(f, {}), \
         new Proxy({}, {}), new C(), /x/, new Date(0), null, undefined, 1, 's', true, Symbol(), 1n, \
         Object.create(null), { a: 1, b: 2 }, arguments => 0]; \
         var r = []; for (var k = 0; k < 10; k++) for (var i = 0; i < vs.length; i++) \
           { var t = typeof vs[i]; r.push(t === 'object' ? 'o' : t === 'function' ? 'f' : t); } r.join()",
    );
}

/// `ForInNext` through its light helper: keys of an unchanged object, and
/// the generic path when the object changes shape or loses keys mid-loop.
#[test]
fn for_in_light() {
    check(
        "var r = []; for (var n = 0; n < 12; n++) { var o = { a: 1, b: 2, c: 3, d: 4 }; \
           for (var k in o) { r.push(k); if (n % 3 === 1 && k === 'a') delete o.c; \
             if (n % 3 === 2 && k === 'b') o.e = 5; } \
           var p = Object.create(o); p.x = 1; for (var k in p) r.push(k); \
           for (var k in [7, 8]) r.push(k); for (var k in 'ab') r.push(k); } r.join()",
    );
}

/// Calls of bound functions whose target is a bytecode function push the
/// target's frame (bound `this`, bound arguments first); other targets go
/// through `[[Call]]`.
#[test]
fn bound_calls_inline() {
    check(
        "function f(a, b) { return [typeof this, this && this.k, a, b, arguments.length, arguments.callee === f].join(); } \
         function s(a) { 'use strict'; return [this, a].join(); } \
         class K {} var t = { k: 1 }; var r = []; \
         var g = f.bind(t), h = f.bind(t, 'x'), hh = h.bind(null, 'y'), p = f.bind(5), q = s.bind(7, 8), m = Math.max.bind(null, 3); \
         var kb = K.bind(null), ab = (() => this === undefined).bind(1); \
         for (var i = 0; i < 25; i++) { r.push(g(i), g(), h(i), h(i, 9), hh(), p(i), q(), q(i), m(i), ab()); \
           try { kb(); } catch (e) { r.push(e.constructor.name); } } \
         function rec(n) { return n === 0 ? 0 : 1 + rb(n - 1); } var rb = rec.bind(null); r.push(rb(200)); \
         var deep = f; for (var j = 0; j < 5; j++) deep = deep.bind({ k: j }, j); r.push(deep()); \
         r.push(new g(1, 2) instanceof f); r.join(';')",
    );
}

#[test]
fn prototype_getters_and_polymorphic_loads() {
    // Class getters (bytecode), native getters (`size`), getters replaced
    // or removed, prototypes swapped, dictionary-mode prototypes, getters
    // that throw, and own data loads of several shapes.
    check_compiled(
        "class P { constructor(x) { this._x = x; } get x() { return this._x; } } \
         class Q extends P { constructor(x) { super(x); this.q = 1; } } \
         function gx(o) { return o.x; } function sz(m) { return m.size; } function v(o) { return o.v; } \
         var out = [], ps = [], ms = [new Map([[1, 1]]), new Set([1, 2])]; \
         for (var i = 0; i < 40; i++) ps.push(i % 2 ? new P(i) : new Q(i)); \
         var pol = [{ v: 1 }, { a: 1, v: 2 }, { b: 1, c: 2, v: 3 }, { d: 1, v: 4 }, { e: 1, f: 2, g: 3, v: 5 }]; \
         for (var r = 0; r < 6; r++) { \
           var s = 0; for (var i = 0; i < ps.length; i++) s += gx(ps[i]); \
           for (var i = 0; i < 2; i++) s += sz(ms[i]); \
           for (var i = 0; i < 30; i++) s += v(pol[i % (r < 3 ? 3 : 5)]); \
           out.push(s); \
           if (r == 1) Object.defineProperty(P.prototype, 'x', { get() { return -this._x; }, configurable: true }); \
           if (r == 2) Object.setPrototypeOf(ps[3], { get x() { return 1000; } }); \
           if (r == 3) { delete P.prototype.foo; for (var k = 0; k < 40; k++) P.prototype['p' + k] = k; delete P.prototype.p3; } \
           if (r == 4) Object.defineProperty(P.prototype, 'x', { value: 7, configurable: true }); } \
         Object.defineProperty(P.prototype, 'x', { get() { throw new Error('g' + this._x); }, configurable: true }); \
         var caught = ''; try { gx(ps[1]); } catch (e) { caught = e.message; } \
         Object.defineProperty(P.prototype, 'x', { set(v) {}, configurable: true }); \
         out.join() + ' ' + caught + ' ' + gx(ps[1])",
    );
}

#[test]
fn string_equality_by_length() {
    // Different lengths, equal contents in different entries, ropes and
    // lazy strings (slices, numbers turned into strings), `==` and `===`.
    check_compiled(
        "var a = ['click', 'keydown', 'x', '', 'abc', 'ab' + 'c', 'abcd'.slice(0, 3), String(123), '123', 'a'.repeat(3), 'aaa']; \
         var out = []; \
         for (var r = 0; r < 3; r++) for (var i = 0; i < a.length; i++) for (var j = 0; j < a.length; j++) { \
           var x = a[i], y = a[j]; out.push((x === y ? 1 : 0) + (x == y ? 2 : 0) + (x !== y ? 4 : 0) + (x != y ? 8 : 0)); } \
         out.join('')",
    );
}

#[test]
fn builtins_recognized_at_calls() {
    // `push`, `hasOwnProperty` (direct and through `call`), `Map` `get`,
    // `Object.is`, `Array.isArray` with ordinary and unusual receivers
    // and arguments, then redefined.
    check_compiled(
        "var hop = Object.prototype.hasOwnProperty, m = new Map([['a', 1], [-0, 'z'], [NaN, 'n']]); \
         var px = new Proxy([], {}), o = { a: 1 }, frozen = Object.freeze([1]); \
         function f(i) { var a = [], s = ''; a.push(i); a.push(); a.push(1, 2); \
           s += a.length + ',' + o.hasOwnProperty('a') + hop.call(o, 'b') + hop.call(a, 0) + hop.call(a, 'length'); \
           s += m.get('a') + m.get(0) + m.get(NaN) + m.get('q'); \
           s += Object.is(i, 1) + ',' + Object.is(NaN, NaN) + Object.is(0, -0) + Object.is('ab', 'a' + 'b') + Object.is(o, o); \
           s += Array.isArray(a) + ',' + Array.isArray(px) + Array.isArray(o) + Array.isArray() + Array.isArray('x'); \
           try { frozen.push(1); } catch (e) { s += 'F'; } \
           try { m.get.call({}, 1); } catch (e) { s += 'M'; } \
           try { hop.call(null, 'a'); } catch (e) { s += 'H'; } \
           return s; } \
         var out = []; for (var i = 0; i < 30; i++) out.push(f(i)); \
         var push = Array.prototype.push; Array.prototype.push = function (v) { return push.call(this, v, v); }; \
         Array.isArray = function () { return 'redef'; }; Object.is = function () { return 'is'; }; \
         Map.prototype.get = function () { return 'get'; }; Object.prototype.hasOwnProperty = function () { return 'own'; }; \
         for (var i = 0; i < 3; i++) out.push(f(i)); \
         out.join('|')",
    );
}
