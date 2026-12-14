//! Stage (c) inlining (design-jsir.md §5.3, §7.1): callees that call,
//! allocate and throw, nested inlining, frames materialized on deopts and
//! exceptions. Each script runs in the interpreter and with the optimizing
//! tier at three thresholds (`super::check_inline`); results must agree.
//! Stage (c) is on for these tests (as by default) unless
//! `OXJS_IR_INLINE=0` asks for leaf inlining.

use super::{check_inline, eval, new_vm, opt_vm};

/// Turns stage (c) on for this thread (unless `OXJS_IR_INLINE=0`).
fn stage_c_on() {
    let on = std::env::var("OXJS_IR_INLINE").map_or(true, |v| v.trim() != "0");
    crate::inline::STAGE_C_OVERRIDE.with(|s| s.set(Some(on)));
}

/// Runs `src` with the optimizing tier warm; returns the result, the calls
/// inlined and the deopts (with `check_inline`'s comparison).
fn inl(src: &str) -> (String, usize, u64) {
    stage_c_on();
    crate::inline::GENERIC_OVERRIDE.with(|g| g.set(Some(usize::MAX)));
    let r = check_inline(src);
    crate::inline::GENERIC_OVERRIDE.with(|g| g.set(None));
    r
}

/// [`inl`] with the default budget of instructions run by the VM (0: only
/// callees without any are inlined).
fn inl_default(src: &str) -> (String, usize, u64) {
    stage_c_on();
    check_inline(src)
}

#[test]
fn nested_inlining_with_calls_and_allocations() {
    // `len` calls `sq` (inlined at depth 2) and `add` allocates (`new V`,
    // run by the VM in the materialized frames).
    let (r, inlined, _) = inl("function V(x, y) { this.x = x; this.y = y; } \
         function sq(a) { return a * a; } \
         function len(v) { return Math.sqrt(sq(v.x) + sq(v.y)); } \
         function add(a, b) { return new V(a.x + b.x, a.y + b.y); } \
         function run(n) { var p = new V(1, 2), s = 0; for (var i = 0; i < n; i++) { p = add(p, new V(i, 1)); s += len(p); } return s.toFixed(3) + ':' + p.x; } \
         var r = []; for (var k = 0; k < 120; k++) r.push(run(8)); r.slice(115).join()");
    assert!(
        inlined > 2 || !crate::inline::stage_c(),
        "nothing nested inlined ({inlined}): {r}"
    );
}

#[test]
fn deopt_in_inlined_callees_at_depth_1_and_2() {
    // `inner` runs inlined two levels down (run -> mid -> inner); the late
    // calls give it a string (a Number check fails at depth 2), then a
    // receiver of another shape (`mid`'s own load fails at depth 1).
    let (r, inlined, deopts) = inl("function inner(o) { return o.v * 2 + 1; } \
         function mid(o) { var t = o.w; return inner(o) + t; } \
         function run(os, n) { var s = 0; for (var i = 0; i < n; i++) s += mid(os[i % os.length]); return s; } \
         var os = [{ v: 1, w: 2 }, { v: 3, w: 4 }]; var r = []; \
         for (var k = 0; k < 150; k++) r.push(run(os, 6)); \
         r.push(run([{ v: 'x', w: 1 }], 2)); \
         r.push(run([{ q: 0, w: 5, v: 7 }], 3)); \
         r.push(run([{ v: 2, w: 'z' }], 2)); \
         for (var k = 0; k < 50; k++) r.push(run(os, 6)); r.slice(148).join()");
    assert!(
        inlined > 0 || !crate::inline::stage_c(),
        "nothing inlined: {r}"
    );
    assert!(
        deopts > 0 || crate::ir::deopt_mode().is_some(),
        "no deopt: {r}"
    );
}

#[test]
fn throws_through_inlined_frames_keep_stack_traces() {
    // A `throw` in an inlined callee, a TypeError of an instruction the VM
    // runs in inlined code, and an error from a call the inlined callee
    // makes: the stack traces show the inlined functions as for calls that
    // were not inlined (the expected text is the interpreter's).
    let (r, inlined, _) = inl(
        "function boom(x) { if (x > 1000) throw new RangeError('big ' + x); return x + 1; } \
         function deep(x) { return boom(x) * 2; } \
         function nul(o) { return o.k.z; } \
         function callsOut(f, x) { return f(x) + 1; } \
         function run(n, f, o) { var s = 0; for (var i = 0; i < n; i++) { s += deep(i); s += nul(o); s += callsOut(f, i); } return s; } \
         function id(x) { return x; } \
         function thrower(x) { if (x === 3) throw new Error('out ' + x); return x; } \
         var o = { k: { z: 1 } }; var r = []; \
         for (var k = 0; k < 150; k++) r.push(run(5, id, o)); \
         function show(e) { return String(e) + '|' + e.stack.split(String.fromCharCode(10)).map(function (l) { return l.trim().split(' ')[1]; }).join('>'); } \
         try { deep(5000); } catch (e) { r.push(show(e)); } \
         try { run(3, id, { k: null }); } catch (e) { r.push(show(e)); } \
         try { run(5, thrower, o); } catch (e) { r.push(show(e)); } \
         try { (function () { for (var j = 0; j < 3; j++) deep(j * 2000); })(); } catch (e) { r.push(show(e)); } \
         r.slice(148).join(' # ')",
    );
    assert!(
        inlined > 0 || !crate::inline::stage_c(),
        "nothing inlined: {r}"
    );
    assert!(r.contains("RangeError: big 2000"), "{r}");
}

#[test]
fn arguments_and_new_target_in_callees() {
    // `arguments.length` and `arguments[i]` (no object), an `arguments`
    // object that escapes (strict: unmapped, created by the VM in the
    // materialized frame), a sloppy callee with parameters and `arguments`
    // (mapped: not inlined), `new.target` in a plain call.
    let (r, inlined, _) = inl(
        "function cnt() { return arguments.length + (arguments[1] === undefined ? 0 : arguments[1]); } \
         function esc(a, b) { 'use strict'; var x = arguments; return x.length + ':' + x[0]; } \
         function mapped(a) { arguments[0] = 9; return a; } \
         function nt() { return new.target === undefined ? 'u' : 'n'; } \
         function run(n) { var s = ''; for (var i = 0; i < n; i++) s = cnt(i) + cnt(i, 2) + '/' + esc(i, 1) + '/' + mapped(i) + nt(); return s; } \
         var r = []; for (var k = 0; k < 150; k++) r.push(run(4)); r.push(new nt()); r.slice(148).join()",
    );
    assert!(
        inlined > 0 || !crate::inline::stage_c(),
        "nothing inlined: {r}"
    );
}

#[test]
fn recursive_calls_are_not_inlined_recursively() {
    let (r, _, _) = inl(
        "function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); } \
         function ev(n) { return n === 0 ? true : od(n - 1); } \
         function od(n) { return n === 0 ? false : ev(n - 1); } \
         function run(n) { var s = 0; for (var i = 0; i < n; i++) s += fib(i % 12) + (ev(i % 9) ? 1 : 0); return s; } \
         var r = []; for (var k = 0; k < 60; k++) r.push(run(14)); r.slice(55).join()",
    );
    assert!(!r.is_empty());
}

#[test]
fn redefined_callees_fail_their_guard() {
    // The callee of a nested call is replaced after compilation: its
    // `CheckFunction` fails and the call runs as a call (no deopt needed);
    // then the outer callee is replaced too.
    let (r, inlined, _) = inl("var g = function (x) { return x + 1; }; \
         var h = function (x) { return g(x) * 2; }; \
         function run(n) { var s = 0; for (var i = 0; i < n; i++) s += h(i); return s; } \
         var r = []; for (var k = 0; k < 150; k++) r.push(run(5)); \
         g = function (x) { return x - 1; }; r.push(run(5)); r.push(run(5)); \
         h = function (x) { return 'h' + x; }; r.push(run(3)); \
         for (var k = 0; k < 20; k++) r.push(run(5)); r.slice(148).join()");
    assert!(
        inlined > 0 || !crate::inline::stage_c(),
        "nothing inlined: {r}"
    );
}

#[test]
fn inlined_callees_with_closures_globals_and_keyed_access() {
    // Closure variables, global stores, keyed loads and stores, object and
    // array literals, closures created in inlined code.
    let (r, inlined, _) = inl(
        "var total = 0; var mk = (function () { var base = 10; return function (o, k) { total += 1; o[k] = base + o.n; return { a: [o[k], k], f: function () { return base; } }; }; })(); \
         function run(n) { var s = 0; for (var i = 0; i < n; i++) { var x = mk({ n: i }, 'p' + (i % 3)); s += x.a[0] + x.f(); } return s + ':' + total; } \
         var r = []; for (var k = 0; k < 150; k++) r.push(run(5)); r.slice(148).join()",
    );
    assert!(
        inlined > 0 || !crate::inline::stage_c(),
        "nothing inlined: {r}"
    );
}

#[test]
fn callee_that_deopts_inlined_stops_being_inlined() {
    // Every new shape makes the inlined load fail: after the callee's
    // deopts in inlined form it is inlined without deopting loads, then not
    // at all; the deopts stay bounded.
    let src = "function get(o) { return o.v; } \
               function run(os, n) { var s = 0; for (var i = 0; i < n; i++) s += get(os[i % os.length]); return s; } \
               var r = []; for (var k = 0; k < 400; k++) { var o = {}; o['k' + (k % 40)] = 1; o.v = k; r.push(run([o], 4)); } r.slice(395).join()";
    stage_c_on();
    let expected = eval(&mut new_vm(), src);
    let (mut vm, jit) = opt_vm(2, 30);
    assert_eq!(eval(&mut vm, src), expected);
    let deopts = jit.opt_stats().1;
    assert!(deopts <= 8 || !crate::inline::stage_c(), "{deopts} deopts");
}

#[test]
fn callees_without_vm_instructions_nest_three_levels_by_default() {
    // run -> area -> w -> get: no instruction of the chain runs in the VM,
    // so the default budget inlines all of it; then a receiver without the
    // field (a deopt at depth 3) and one with a string.
    let (r, inlined, _) = inl_default(
        "function get(o, k) { return k ? o.a : o.b; } \
         function w(o) { return get(o, true) + 1; } \
         function area(o) { return w(o) * get(o, false); } \
         function run(os, n) { var s = 0; for (var i = 0; i < n; i++) s += area(os[i % os.length]); return s; } \
         var os = [{ a: 1, b: 2 }, { a: 3, b: 4 }]; var r = []; \
         for (var k = 0; k < 150; k++) r.push(run(os, 6)); \
         r.push(run([{ b: 1 }], 2)); r.push(run([{ a: 's', b: 2 }], 2)); \
         for (var k = 0; k < 30; k++) r.push(run(os, 6)); r.slice(148).join()",
    );
    assert!(
        inlined >= 3 || !crate::inline::stage_c(),
        "not nested ({inlined}): {r}"
    );
}

#[test]
fn math_builtins_in_inlined_callees() {
    // `Math.sqrt` / `Math.max` in an inlined callee run inline; then
    // `Math.sqrt` is replaced (the identity check deopts) and a string
    // argument reaches the callee.
    let (r, inlined, _) = inl_default(
        "function mag(v) { return Math.sqrt(v.x * v.x + v.y * v.y) + Math.max(v.x, v.y); } \
         function run(vs, n) { var s = 0; for (var i = 0; i < n; i++) s += mag(vs[i % vs.length]); return s; } \
         var vs = [{ x: 3, y: 4 }, { x: 1, y: 1 }]; var r = []; \
         for (var k = 0; k < 150; k++) r.push(run(vs, 6)); \
         var old = Math.sqrt; Math.sqrt = function (q) { return -q; }; r.push(run(vs, 4)); Math.sqrt = old; \
         r.push(run([{ x: '3', y: 4 }], 2)); for (var k = 0; k < 30; k++) r.push(run(vs, 6)); r.slice(148).join()",
    );
    assert!(
        inlined > 0 || !crate::inline::stage_c(),
        "nothing inlined: {r}"
    );
}

#[test]
fn deopt_two_levels_down_in_code_entered_from_the_vm() {
    // `area` is entered from the VM (`Function.prototype.call`, a native
    // call), so its exit code goes to the interpreter: an exit two inlined
    // levels down must report the changed frame stack, not a pc (the pc
    // names the frame below the innermost, which is not `area`'s).
    let (r, inlined, _) = inl_default(
        "function get(o, k) { return k ? o.a : o.b; } \
         function w(o) { return get(o, true) + 1; } \
         function area(o) { return w(o) * get(o, false); } \
         function run(os, n) { var s = 0; for (var i = 0; i < n; i++) s += area.call(null, os[i % os.length]); return s; } \
         var os = [{ a: 1, b: 2 }, { a: 3, b: 4 }]; var r = []; \
         for (var k = 0; k < 200; k++) r.push(run(os, 6)); \
         r.push(run([{ z: 0, a: 5, b: 1 }], 2)); r.push(run([{ b: 1 }], 2)); r.push(run([{ a: 's', b: 2 }], 2)); \
         for (var k = 0; k < 30; k++) r.push(run(os, 6)); r.slice(198).join()",
    );
    assert!(
        inlined >= 2 || !crate::inline::stage_c(),
        "not nested ({inlined}): {r}"
    );
}

#[test]
fn value_operations_in_inlined_callees() {
    // Under the default budget (no instruction may run in the VM): keyed
    // loads and stores, equality of objects, `null` and strings, closure
    // variables read and written, a closure created, a `let` binding
    // checked for its temporal dead zone, a load and a store through
    // polymorphic sites (the site's fast path, then the VM); then misses
    // of each (holes, string keys, a getter, a frozen object) run by the
    // VM in the materialized frames.
    let (r, inlined, _) = inl_default(
        "var hits = 0; \
         var cl = (function () { let base = 10; return function (o, k) { hits = hits + 1; return o.a[k] + base; }; })(); \
         function put(a, k, v) { a[k] = v; return a[k]; } \
         function same(x, y) { return x === y ? 1 : (x == null ? 2 : 3); } \
         function mk(n) { return function () { return n; }; } \
         function px(o) { return o.p; } \
         function setp(o, v) { o.q = v; return o.q; } \
         function run(os, n) { var s = 0; for (var i = 0; i < n; i++) { var o = os[i % os.length]; \
           s += cl(o, i % 3) + put(o.a, i % 3, i) + same(o, os[0]) + same(o.n, null) + same('a' + i, 'a' + i) + mk(i)() + px(o) + setp(o, i); } return s + ':' + hits; } \
         var os = [{ a: [1, 2, 3], n: null, p: 1, q: 0 }, { p: 2, a: [4, 5, 6], n: 0, q: 1 }, { n: 1, p: 3, q: 2, a: [7, 8, 9] }]; \
         var r = []; for (var k = 0; k < 150; k++) r.push(run(os, 6)); \
         r.push(run([{ a: [1, , 3], n: undefined, p: 1, q: 0 }], 3)); \
         var g = { a: { 0: 'x', 1: 'y', 2: 'z' }, n: null, q: 0 }; Object.defineProperty(g, 'p', { get: function () { return 5; } }); r.push(run([g], 3)); \
         r.push(run([Object.freeze({ a: [1, 2, 3], n: null, p: 1, q: 0 })], 3)); \
         for (var k = 0; k < 20; k++) r.push(run(os, 6)); r.slice(148).join()",
    );
    assert!(
        inlined > 0 || !crate::inline::stage_c(),
        "nothing inlined: {r}"
    );
}

#[test]
fn typed_array_loads_in_inlined_callees() {
    // segmentation's `costBetween`: an element of a typed array read by an
    // inlined callee (the frame-free helper, no frame materialized), of
    // every element kind; then misses the VM runs (an index past the end,
    // a negative and a fractional index, BigInt elements).
    let (r, inlined, _) = inl_default(
        "function M(n) { this.m = []; for (var i = 0; i < n; i++) { var a = new Float32Array(n - i); for (var j = 0; j < a.length; j++) a[j] = (i + 1) / (j + 3); this.m.push(a); } } \
         M.prototype.at = function (f, t) { if (f >= this.m.length) return 0; return this.m[f][t - f]; }; \
         function el(a, i) { return a[i]; } \
         function run(m, arrs, n) { var s = 0; for (var i = 0; i < n; i++) { s += m.at(i % 5, i % 5 + i % 3); for (var k = 0; k < arrs.length; k++) s += el(arrs[k], i % 4); } return s.toFixed(4); } \
         var m = new M(6); \
         var arrs = [new Int8Array([-1, 2, -3, 4]), new Uint8ClampedArray([250, 1, 2, 3]), new Uint16Array([65535, 1, 2, 3]), new Int32Array([-7, 8, 9, 10]), new Uint32Array([4294967295, 1, 2, 3]), new Float64Array([0.5, NaN, 1.5, 2.5])]; \
         arrs[5][1] = 0.25; \
         var r = []; for (var k = 0; k < 150; k++) r.push(run(m, arrs, 12)); \
         r.push(el(new Int8Array(2), 5), el(new Int8Array(2), -1), el(new Int8Array(2), 0.5), String(el(new BigInt64Array([5n, 6n]), 1))); \
         r.push(m.at(1, 9)); \
         for (var k = 0; k < 20; k++) r.push(run(m, arrs, 12)); r.slice(148).join()",
    );
    assert!(
        inlined > 0 || !crate::inline::stage_c(),
        "nothing inlined: {r}"
    );
}

#[test]
fn construct_known_plain_and_object_returning_constructors() {
    // `new V(...)` in an inlined callee and in the compiled function: the
    // receiver from `NewObject` with the constructor's prototype, the body
    // inlined; a constructor returning an object gives that object, one
    // returning a primitive the receiver; `new.target` is the constructor.
    let (r, inlined, _) = inl_default(
        "function V(x, y) { this.x = x; this.y = y; } V.prototype.len = function () { return this.x + this.y; }; \
         function W(x) { this.x = x; if (x > 1000) return { boxed: x }; return 7; } \
         function NT() { this.ok = new.target === NT; } \
         function add(a, b) { return new V(a.x + b.x, a.y + b.y); } \
         function run(n) { var p = new V(1, 2), s = 0; for (var i = 0; i < n; i++) { p = add(p, new V(i, 1)); var w = new W(i); s += p.len() + w.x + (new NT().ok ? 1 : 0); } \
           return s + ':' + (p instanceof V) + ':' + Object.getPrototypeOf(p).len.length; } \
         var r = []; for (var k = 0; k < 150; k++) r.push(run(6)); \
         r.push(JSON.stringify(new W(2000))); \
         V.prototype = { len: function () { return -1; } }; r.push(run(3)); \
         for (var k = 0; k < 20; k++) r.push(run(6)); r.slice(148).join()",
    );
    assert!(
        inlined > 0 || !crate::inline::stage_c(),
        "nothing inlined: {r}"
    );
}

#[test]
fn construct_known_derived_classes_and_throwing_constructors() {
    // A base class constructor runs inline; a derived class's `new` is not
    // inlined (its `this` comes from `super`); a constructor that throws
    // leaves through its construct frame (the stack trace shows it); a
    // constructor whose body deopts finishes in the interpreter with the
    // receiver it was given.
    let (r, inlined, _) = inl_default(
        "class B { constructor(x) { this.x = x; } } class D extends B { constructor(x) { super(x); this.d = 1; } } \
         function P(o) { this.v = o.v * 2; if (o.v > 999) throw new RangeError('big ' + o.v); } \
         function mkB(i) { return new B(i); } function mkD(i) { return new D(i); } function mkP(o) { return new P(o); } \
         function run(n, o) { var s = 0; for (var i = 0; i < n; i++) s += mkB(i).x + mkD(i).d + mkP(o).v; return s; } \
         var r = []; for (var k = 0; k < 150; k++) r.push(run(6, { v: 1 })); \
         function show(e) { return String(e) + '|' + e.stack.split(String.fromCharCode(10)).map(function (l) { return l.trim().split(' ')[1]; }).join('>'); } \
         try { run(2, { v: 5000 }); } catch (e) { r.push(show(e)); } \
         r.push(run(2, { v: 'x' })); r.push(run(2, { q: 0, v: 3 })); \
         for (var k = 0; k < 20; k++) r.push(run(6, { v: 1 })); r.slice(148).join(' # ')",
    );
    // Only the constructors can be inlined here (`OXJS_IR_INLINE_OPS=0`:
    // no `ConstructKnown`).
    assert!(
        inlined > 0 || !crate::inline::stage_c() || !crate::inline::value_ops(),
        "nothing inlined: {r}"
    );
    assert!(r.contains("RangeError: big 5000"), "{r}");
}

/// Whether calls out of inlined code use lazy frames in these tests (stage
/// (c) and `OXJS_IR_LAZY` on).
fn lazy_on() -> bool {
    crate::inline::stage_c() && crate::inline::lazy_frames()
}

/// A callee that is never inlined (it has a loop), called from inlined
/// code: `mid` is inlined into `run`, its call of `work` runs with lazy
/// inlined frames (design-jsir.md §14.25).
const LAZY_PRELUDE: &str = "function work(n) { var s = 0; for (var i = 0; i < 2; i++) s += i; \
       if (n === 7001) return new Error('e' + n).stack; \
       if (n === 7002) throw new RangeError('r' + n); \
       if (n === 7003) return (work.caller === mid ? 'mid' : String(work.caller && work.caller.name)) + ':' + mid.arguments.length + ':' + mid.arguments[1] + ':' + (mid.caller === run); \
       return s + n; } \
     function mid(o, n) { var a = o.x; return work(n) + a; } \
     function run(o, n, from) { var r = 0; for (var i = from || 0; i < n; i++) r = mid(o, i); return r; } \
     function show(e) { return String(e) + '|' + e.stack.split(String.fromCharCode(10)).map(function (l) { return l.trim().split(' ')[1]; }).join('>'); } \
     var o = { x: 1 }; var r = []; for (var k = 0; k < 150; k++) r.push(run(o, 6)); ";

#[test]
fn stack_traces_and_caller_through_lazy_frames() {
    // `Error().stack` created in a callee of inlined code shows the inlined
    // frame; `f.caller` and `f.arguments` see it too.
    let (r, inlined, _) = inl_default(&format!(
        "{LAZY_PRELUDE} r.push(run(o, 7002, 7001)); r.push(run(o, 7004, 7003)); \
         for (var k = 0; k < 20; k++) r.push(run(o, 6)); r.slice(148).join(' # ')"
    ));
    assert!(inlined > 0 || !lazy_on(), "nothing inlined: {r}");
    assert!(r.contains("mid:2:7003:true"), "{r}");
    assert!(
        r.contains("at work") || r.contains(">work") || r.contains("work"),
        "{r}"
    );
}

#[test]
fn exceptions_unwind_through_lazy_frames_into_handlers() {
    // The callee of inlined code throws: the compiled function's handler
    // catches it (its registers as written), then a handler further out.
    let (r, inlined, _) = inl_default(&format!(
        "{LAZY_PRELUDE} function guarded(o, n, from) {{ var t = 0; for (var i = from; i < n; i++) {{ try {{ t += mid(o, i); }} catch (e) {{ t += 1000; r.push(show(e)); }} }} return t; }} \
         for (var k = 0; k < 150; k++) r.push(guarded(o, 6, 0)); \
         r.push(guarded(o, 7003, 7000)); \
         try {{ run(o, 7003, 7002); }} catch (e) {{ r.push(show(e)); }} \
         for (var k = 0; k < 20; k++) r.push(guarded(o, 6, 0)); r.slice(295).join(' # ')"
    ));
    assert!(inlined > 0 || !lazy_on(), "nothing inlined: {r}");
    assert!(r.contains("RangeError: r7002|"), "{r}");
}

#[test]
fn collections_during_calls_out_of_inlined_code() {
    // Objects that only inlined code holds (in virtual frames and values
    // live across the call) survive collections the callee causes; with GC
    // stress every allocation collects.
    let src = "function churn(n) { var a = []; for (var i = 0; i < 3; i++) a.push({ i: i, s: 'x' + i + n }); return a.length; } \
         function P(n) { this.v = n; this.w = n + 1; } \
         function mid(o, n) { var t = new P(n); var k = o.k; var c = churn(n); return t.v + t.w + c + k.z + o.k.z; } \
         function run(o, n) { var r = 0; for (var i = 0; i < n; i++) r += mid({ k: { z: i } }, i); return r; } \
         var r = []; for (var k = 0; k < 60; k++) r.push(run(null, 5)); r.slice(55).join()";
    stage_c_on();
    let expected = eval(&mut new_vm(), src);
    for (threshold, opt) in [(2, 30), (2, 31)] {
        let (mut vm, _) = opt_vm(threshold, opt);
        vm.set_gc_stress(true);
        assert_eq!(
            eval(&mut vm, src),
            expected,
            "threshold {threshold}, opt {opt}"
        );
    }
    let (r, inlined, _) = inl_default(src);
    assert!(inlined > 0 || !lazy_on(), "nothing inlined: {r}");
}

#[test]
fn callee_of_inlined_code_deopts() {
    // `work` gets optimized code of its own, which deopts when it sees a
    // string; it was called from inlined code with lazy frames.
    let (r, inlined, _) = inl_default(
        "function work(n) { var s = 0; for (var i = 0; i < 3; i++) s = s + n * i; return s; } \
         function mid(o, n) { var a = o.x; return work(n) + a; } \
         function run(o, xs) { var r = 0; for (var i = 0; i < xs.length; i++) r = mid(o, xs[i]) + r; return r; } \
         var o = { x: 1 }, xs = [1, 2, 3, 4, 5, 6]; var r = []; \
         for (var k = 0; k < 200; k++) r.push(run(o, xs)); \
         r.push(run(o, [1, 'a', 2])); r.push(run(o, [2.5, 1e300, -0])); \
         for (var k = 0; k < 20; k++) r.push(run(o, xs)); r.slice(198).join()",
    );
    assert!(inlined > 0 || !lazy_on(), "nothing inlined: {r}");
}

#[test]
fn polymorphic_call_sites_dispatch_with_a_fallback() {
    // `area` sees three receiver classes (three callees inlined behind
    // their guards, at the top and inside an inlined callee); later a
    // fourth class and a redefined method take the fallback (a call), and
    // one arm deopts on a string.
    let (r, inlined, _) = inl_default(
        "function Sq(s) { this.s = s; } Sq.prototype.area = function () { return this.s * this.s; }; \
         function Ci(r) { this.r = r; } Ci.prototype.area = function () { return 3 * this.r * this.r; }; \
         function Re(w, h) { this.w = w; this.h = h; } Re.prototype.area = function () { return this.w * this.h; }; \
         function Tr(b) { this.b = b; } Tr.prototype.area = function () { return this.b / 2; }; \
         function one(x) { return x.area() + 1; } \
         function run(xs) { var s = 0; for (var i = 0; i < xs.length; i++) s += xs[i].area() + one(xs[i]); return s; } \
         var xs = [new Sq(2), new Ci(1), new Re(2, 3), new Sq(3)]; var r = []; \
         for (var k = 0; k < 200; k++) r.push(run(xs)); \
         r.push(run([new Tr(4), new Sq(1)])); \
         Ci.prototype.area = function () { return -1; }; r.push(run(xs)); \
         r.push(run([new Sq('a'), new Re(1, 1)])); \
         for (var k = 0; k < 20; k++) r.push(run(xs)); r.slice(198).join()",
    );
    assert!(
        inlined > 0 || !crate::inline::stage_c(),
        "nothing inlined: {r}"
    );
}

#[test]
fn getters_and_setters_in_inlined_callees_throw_and_deopt() {
    // Prototype getters and setters read and written by inlined callees:
    // they run with lazy inlined frames; later a getter throws (its stack
    // trace shows the inlined frame), a setter deopts on a string, and a
    // receiver of another shape takes the VM's path.
    let (r, inlined, _) = inl_default(
        "function P(x) { this._x = x; } \
         Object.defineProperty(P.prototype, 'x', { get: function () { if (this._x === 999) throw new TypeError('bad ' + this._x); return this._x * 2; }, \
           set: function (v) { var s = 0; for (var i = 0; i < 2; i++) s += i; this._x = v * 1 + s; } }); \
         function rd(p) { return p.x + 1; } \
         function wr(p, v) { p.x = v; return p._x; } \
         function run(ps, n) { var s = 0; for (var i = 0; i < n; i++) { var p = ps[i % ps.length]; s += rd(p) + wr(p, i); } return s; } \
         function show(e) { return String(e) + '|' + e.stack.split(String.fromCharCode(10)).map(function (l) { return l.trim().split(' ')[1]; }).join('>'); } \
         var ps = [new P(1), new P(2)]; var r = []; \
         for (var k = 0; k < 150; k++) r.push(run(ps, 6)); \
         try { run([new P(999)], 1); } catch (e) { r.push(show(e)); } \
         r.push(run([new P(1)], 3)); \
         var q = new P(3); q.y = 1; r.push(run([q, { x: 5, _x: 6 }], 4)); \
         r.push(wr(new P(1), '7')); \
         for (var k = 0; k < 20; k++) r.push(run(ps, 6)); r.slice(148).join(' # ')",
    );
    assert!(
        inlined > 0 || !crate::inline::stage_c() || !crate::inline::lazy_accessors(),
        "nothing inlined: {r}"
    );
    assert!(r.contains("TypeError: bad 999|"), "{r}");
}

#[test]
fn apply_with_the_inlined_frames_arguments() {
    // prototype.js's `Class.create`: the constructor forwards its arguments
    // to `initialize` with `apply`; it is inlined (`ConstructKnown`) and the
    // forwarded call runs with lazy frames and the inlined frame's
    // arguments. Then `apply` is replaced (the VM runs the instruction) and
    // `initialize` throws (the stack trace shows the inlined constructor).
    let (r, inlined, _) = inl_default(
        "var Class = { create: function () { return function () { this.initialize.apply(this, arguments); }; } }; \
         var V = Class.create(); V.prototype = { initialize: function (x, y) { var s = 0; for (var i = 0; i < 2; i++) s += i; \
           if (x === 999) throw new Error('init ' + x); this.x = x; this.y = y + s; } }; \
         function mk(i) { return new V(i, i + 1); } \
         function run(n) { var s = 0; for (var i = 0; i < n; i++) { var v = mk(i); s += v.x + v.y; } return s; } \
         function show(e) { return String(e) + '|' + e.stack.split(String.fromCharCode(10)).map(function (l) { return l.trim().split(' ')[1]; }).join('>'); } \
         var r = []; for (var k = 0; k < 150; k++) r.push(run(6)); \
         try { mk(999); } catch (e) { r.push(show(e)); } \
         var ap = Function.prototype.apply; Function.prototype.apply = function (t, a) { return ap.call(this, t, [a[0] * 10, a[1]]); }; \
         r.push(run(3)); Function.prototype.apply = ap; \
         for (var k = 0; k < 20; k++) r.push(run(6)); r.slice(148).join(' # ')",
    );
    assert!(
        inlined > 0 || !crate::inline::stage_c() || !crate::inline::lazy_apply(),
        "nothing inlined: {r}"
    );
    assert!(r.contains("Error: init 999|"), "{r}");
}

#[test]
fn not_callable_callees_of_inlined_code_name_the_inlined_call() {
    // A call out of inlined code whose callee becomes something that is not
    // callable: the TypeError is named after the inlined callee's call
    // expression (as the interpreter names it) and its stack shows the
    // inlined frame.
    let (r, inlined, _) = inl_default(
        "var h = { work: function (n) { var s = 0; for (var i = 0; i < 2; i++) s += i; return s + n; } }; \
         function mid(o, n) { var a = o.x; return h.work(n) + a; } \
         function run(o, n) { var r = 0; for (var i = 0; i < n; i++) r = mid(o, i); return r; } \
         function show(e) { return String(e) + '|' + e.stack.split(String.fromCharCode(10)).map(function (l) { return l.trim().split(' ')[1]; }).join('>'); } \
         var o = { x: 1 }; var r = []; for (var k = 0; k < 150; k++) r.push(run(o, 6)); \
         h.work = 7; try { run(o, 2); } catch (e) { r.push(show(e)); } \
         h.work = function (n) { return -n; }; for (var k = 0; k < 20; k++) r.push(run(o, 6)); r.slice(148).join(' # ')",
    );
    assert!(inlined > 0 || !lazy_on(), "nothing inlined: {r}");
    assert!(r.contains("h.work is not a function|"), "{r}");
}

#[test]
fn calls_out_of_inlined_code_keep_a_template_per_callee() {
    // `mid` is inlined into `run`; its call `f(n)` runs with lazy frames.
    // The site names one callee while `run` is compiled, then alternates
    // between five (more than `rt::LAZY_WAYS` templates: ways are reused in
    // turn), a native function and a callee that throws (design-jsir.md
    // §14.26).
    let (r, inlined, _) = inl_default(
        "function w1(n) { var s = 0; for (var i = 0; i < 2; i++) s += i; return s + n; } \
         function w2(n) { var s = 1; for (var i = 0; i < 2; i++) s *= 2; return s - n; } \
         function w3(n) { var s = ''; for (var i = 0; i < 2; i++) s += i; return s + n; } \
         function w4(n) { for (var i = 0; i < 2; i++) n = n + 1; if (n === 1000) throw new Error('w4 ' + n); return n; } \
         function w5(n) { var a = []; for (var i = 0; i < 2; i++) a.push(n); return a.length; } \
         function mid(o, f, n) { var a = o.x; return f(n) + a; } \
         function run(o, fs, n) { var r = 0; for (var i = 0; i < n; i++) r = mid(o, fs[i % fs.length], i) + r; return r; } \
         function show(e) { return String(e) + '|' + e.stack.split(String.fromCharCode(10)).map(function (l) { return l.trim().split(' ')[1]; }).join('>'); } \
         var o = { x: 1 }; var r = []; for (var k = 0; k < 150; k++) r.push(run(o, [w1], 6)); \
         for (var k = 0; k < 30; k++) r.push(run(o, [w1, w2, w3], 7)); \
         for (var k = 0; k < 30; k++) r.push(run(o, [w1, w2, w3, w4, w5, Math.abs], 13)); \
         try { run(o, [w4], 999); } catch (e) { r.push(show(e)); } \
         for (var k = 0; k < 10; k++) r.push(run(o, [w5, w4], 5)); r.slice(148).join(' # ')",
    );
    assert!(inlined > 0 || !lazy_on(), "nothing inlined: {r}");
    assert!(r.contains("Error: w4 1000|"), "{r}");
}

#[test]
fn function_call_out_of_inlined_code_is_forwarded() {
    // `mid` (inlined) calls `F.call(o, n)`: forwarded to `F` with `this` =
    // `o` (design-jsir.md §14.26). Then `call` is replaced, `F` changes,
    // a callee throws and `call` gets no arguments.
    let (r, inlined, _) = inl_default(
        "function A(n) { var s = 0; for (var i = 0; i < 2; i++) s += i; this.v = n + s; return this.v; } \
         function B(n) { for (var i = 0; i < 2; i++) n = n * 2; if (n === 4000) throw new Error('B ' + n); return n + (this === undefined ? 0 : 1); } \
         function mid(o, F, n) { var a = o.x; return F.call(o, n) + a; } \
         function none(F) { return F.call(); } \
         function run(o, Fs, n) { var r = 0; for (var i = 0; i < n; i++) r = mid(o, Fs[i % Fs.length], i) + r; return r; } \
         function show(e) { return String(e) + '|' + e.stack.split(String.fromCharCode(10)).map(function (l) { return l.trim().split(' ')[1]; }).join('>'); } \
         var o = { x: 1, v: 0 }; var r = []; for (var k = 0; k < 150; k++) r.push(run(o, [A], 6)); \
         for (var k = 0; k < 30; k++) r.push(run(o, [A, B], 7)); \
         try { run(o, [B], 1001); } catch (e) { r.push(show(e)); } \
         var c = Function.prototype.call; Function.prototype.call = function (t, n) { return -n; }; r.push(run(o, [A], 4)); Function.prototype.call = c; \
         r.push(String(none(function () { 'use strict'; return this; }))); \
         for (var k = 0; k < 10; k++) r.push(run(o, [B, A], 5)); r.slice(148).join(' # ')",
    );
    assert!(inlined > 0 || !lazy_on(), "nothing inlined: {r}");
    assert!(r.contains("Error: B 4000|"), "{r}");
}

#[test]
fn getter_and_setter_bodies_inlined() {
    // Class and `defineProperty` accessors read and written by inlined
    // callees run inline (design-jsir.md §14.26). Later: a getter's
    // arithmetic deopts inside its body (a string), a setter deopts while
    // its result is discarded (the assignment's value is the stored one),
    // a getter throws (its frame is in the stack trace), the getter is
    // replaced (the guard fails: the accessor is called), and a receiver of
    // another shape misses the site.
    let (r, inlined, _) = inl_default(
        "class P { constructor(x) { this._x = x; } get x() { if (this._x === 999) throw new TypeError('bad ' + this._x); return this._x * 2 + 1; } \
           set x(v) { this._x = v * 3; return 'ignored'; } } \
         function Q(y) { this._y = y; } Object.defineProperty(Q.prototype, 'y', { get: function () { return this._y + 1; }, set: function (v) { this._y = v - 1; } }); \
         function rd(p) { return p.x + 1; } \
         function wr(p, v) { var t = (p.x = v); return t; } \
         function rq(q) { q.y = q.y * 2; return q.y; } \
         function run(ps, q, n) { var s = 0; for (var i = 0; i < n; i++) { var p = ps[i % ps.length]; s += rd(p) + wr(p, i) + rq(q); } return s; } \
         function show(e) { return String(e) + '|' + e.stack.split(String.fromCharCode(10)).map(function (l) { return l.trim().split(' ')[1]; }).join('>'); } \
         var ps = [new P(1), new P(2)], q = new Q(1); var r = []; \
         for (var k = 0; k < 150; k++) { q._y = 1; r.push(run(ps, q, 6)); } \
         var s1 = new P(1); r.push(rd(s1)); s1._x = 'a'; r.push(rd(s1)); r.push(wr(s1, 'b'), s1._x); \
         try { run([new P(999)], q, 1); } catch (e) { r.push(show(e)); } \
         Object.defineProperty(P.prototype, 'x', { get: function () { return -1; }, set: function (v) { this._x = -v; } }); \
         r.push(run(ps, q, 4)); \
         var o2 = new P(3); o2.z = 1; r.push(run([o2, { x: 5, _x: 6 }], q, 4)); \
         for (var k = 0; k < 20; k++) { q._y = 1; r.push(run(ps, q, 6)); } r.slice(148).join(' # ')",
    );
    assert!(
        inlined > 0 || !crate::inline::stage_c() || !crate::inline::inline_accessors(),
        "nothing inlined: {r}"
    );
    assert!(r.contains("TypeError: bad 999|"), "{r}");
}

#[test]
fn apply_and_call_targets_inlined() {
    // prototype.js-style constructors forward to `initialize` through
    // `apply` (three classes: polymorphic), and constructors chain to a
    // superclass with `call`: the targets run inline (design-jsir.md
    // §14.26). Later an `initialize` deopts on a string, one throws (its
    // frame is in the stack trace), one is replaced, and a fourth class
    // and a class with another argument count come in.
    let (r, inlined, _) = inl_default(
        "var Class = { create: function () { return function () { this.initialize.apply(this, arguments); }; } }; \
         var A = Class.create(); A.prototype = { initialize: function (x, y) { this.x = x * 2; this.y = y; } }; \
         var B = Class.create(); B.prototype = { initialize: function (x, y) { if (x === 999) throw new Error('B ' + x); this.x = x + 1; this.y = y; } }; \
         var C = Class.create(); C.prototype = { initialize: function (x) { this.x = x; this.y = arguments.length; } }; \
         function Base(a, b) { this.a = a; this.b = b * 2; } \
         function Sub(a, b, c) { Base.call(this, a, b); this.c = c; } \
         function Sub2(a) { Base.call(this, a, a + 1); this.c = 0; } \
         function mk(K, i) { return new K(i, i + 1); } \
         function sub(K, i) { var s = new K(i, i, 1); return s.a + s.b + s.c; } \
         function run(Ks, n) { var s = 0; for (var i = 0; i < n; i++) { var v = mk(Ks[i % Ks.length], i); s += v.x + v.y + sub(i % 2 ? Sub : Sub2, i); } return s; } \
         function show(e) { return String(e) + '|' + e.stack.split(String.fromCharCode(10)).map(function (l) { return l.trim().split(' ')[1]; }).join('>'); } \
         var r = []; for (var k = 0; k < 150; k++) r.push(run([A, B, C], 6)); \
         r.push(String(mk(A, 'a').x)); \
         try { mk(B, 999); } catch (e) { r.push(show(e)); } \
         B.prototype.initialize = function (x) { this.x = -x; this.y = 0; }; r.push(run([A, B], 4)); \
         var D = Class.create(); D.prototype = { initialize: function () { this.x = 1; this.y = 2; } }; r.push(run([D, A, C], 5)); \
         r.push(sub(Sub, 'q')); \
         for (var k = 0; k < 20; k++) r.push(run([A, B, C], 6)); r.slice(148).join(' # ')",
    );
    assert!(
        inlined > 0 || !crate::inline::stage_c(),
        "nothing inlined: {r}"
    );
    assert!(r.contains("Error: B 999|"), "{r}");
}

#[test]
fn store_misses_of_inlined_callees_run_with_lazy_frames() {
    // `init` (inlined) adds properties to receivers of several shapes (its
    // stores' sites miss); later it meets a frozen object (sloppy: ignored;
    // strict: a TypeError naming the inlined frame), a setter on another
    // receiver's prototype, and a primitive (design-jsir.md §14.26).
    let (r, inlined, _) = inl_default(
        "function init(o, v) { o.a = v; o.b = v + 1; return o.a + o.b; } \
         function sinit(o, v) { 'use strict'; o.a = v; return o.a; } \
         function run(n) { var s = 0; for (var i = 0; i < n; i++) { var o = i % 3 == 0 ? {} : i % 3 == 1 ? { x: 1 } : { y: 1, z: 2 }; s += init(o, i) + sinit(o, i); } return s; } \
         function show(e) { return String(e) + '|' + e.stack.split(String.fromCharCode(10)).map(function (l) { return l.trim().split(' ')[1]; }).join('>'); } \
         var r = []; for (var k = 0; k < 150; k++) r.push(run(7)); \
         var f = Object.freeze({ a: 5, b: 6 }); r.push(init(f, 1)); \
         try { sinit(f, 2); } catch (e) { r.push(show(e)); } \
         var log = []; var P = { set a(v) { log.push(v); }, get a() { return 40; } }; var q = Object.create(P); r.push(init(q, 3), log.join()); \
         try { sinit('str', 4); } catch (e) { r.push(String(e).split(':')[0]); } \
         for (var k = 0; k < 20; k++) r.push(run(7)); r.slice(148).join(' # ')",
    );
    assert!(
        inlined > 0 || !crate::inline::stage_c(),
        "nothing inlined: {r}"
    );
    assert!(r.contains("TypeError"), "{r}");
}

/// Runs `src` with baseline threshold `threshold` and optimizing
/// threshold `opt` (even: compilations on the thread, so the order of
/// events is fixed), frame templates waited for `wait` ms (design-jsir.md
/// §14.32; `None`: `OXJS_IR_TEMPLATE_RETRY=0`); checks the result against
/// the interpreter's and returns the calls inlined and the
/// (deferred tier-ups, redone compilations).
fn template_run(src: &str, threshold: u32, opt: u32, wait: Option<u64>) -> (usize, (usize, usize)) {
    let expected = eval(&mut new_vm(), src);
    stage_c_on();
    crate::inline::TEMPLATE_OVERRIDE.with(|o| o.set(Some(wait.is_some())));
    crate::inline::TEMPLATE_WAIT_OVERRIDE.with(|o| o.set(wait));
    let (mut vm, jit) = opt_vm(threshold, opt);
    let got = eval(&mut vm, src);
    crate::inline::TEMPLATE_OVERRIDE.with(|o| o.set(None));
    crate::inline::TEMPLATE_WAIT_OVERRIDE.with(|o| o.set(None));
    assert_eq!(got, expected, "templates {wait:?}, script:\n{src}");
    (jit.opt_inlined(), jit.template_stats())
}

/// `run` calls `f` every fourth call: `f` reaches the baseline threshold
/// long after `run` reaches the optimizing one, so `run`'s first JSIR
/// request finds its call site without a template ("no template").
const TEMPLATE_LATE: &str = "function f(x) { return x * 2 + 1; } \
    function run(x) { var s = x; if ((x & 3) == 0) s += f(x); return s; } \
    var t = 0; for (var i = 0; i < 2000; i++) t += run(i); t";

#[test]
fn template_race_refuses_the_call_without_the_retry() {
    // The old behaviour (`OXJS_IR_TEMPLATE_RETRY=0`): the compilation keeps
    // its "no template" refusal.
    let (inlined, (polls, redone)) = template_run(TEMPLATE_LATE, 5, 4, None);
    assert_eq!((polls, redone), (0, 0));
    if crate::inline::stage_c() && crate::ir::deopt_mode().is_none() {
        assert_eq!(inlined, 0, "inlined without a template");
    }
}

#[test]
fn template_race_waits_for_the_template() {
    // The request waits (the window is long) until `f` has baseline code
    // and the site its template: no compilation is redone.
    let (inlined, (polls, redone)) = template_run(TEMPLATE_LATE, 5, 4, Some(60_000));
    assert!(polls > 0, "the request did not wait");
    assert_eq!(redone, 0);
    assert!(
        inlined > 0 || !crate::inline::stage_c(),
        "the call was not inlined"
    );
}

#[test]
fn template_race_redoes_the_compilation_once() {
    // No waiting: the first compilation refuses `f` for "no template" and
    // is redone when the site gets its template, which inlines `f`.
    let (inlined, (polls, redone)) = template_run(TEMPLATE_LATE, 5, 4, Some(0));
    assert_eq!(polls, 0);
    if crate::inline::stage_c() {
        assert_eq!(redone, 1, "not redone once");
        assert!(inlined > 0, "the call was not inlined after the redo");
    }
}

#[test]
fn template_race_redo_is_bounded_per_function() {
    // Two sites get their templates at different times (`g` is called half
    // as often as `f`): the compilation is redone once, at the first, not
    // again at the second.
    let src = "function f(x) { return x * 2 + 1; } function g(x) { return x - 3; } \
        function run(x) { var s = x; if ((x & 3) == 0) s += f(x); if ((x & 7) == 0) s += g(x); return s; } \
        var t = 0; for (var i = 0; i < 2000; i++) t += run(i); t";
    let (inlined, (_, redone)) = template_run(src, 5, 4, Some(0));
    if crate::inline::stage_c() {
        assert_eq!(redone, 1, "redone more than once");
        assert!(inlined > 0, "nothing inlined after the redo");
    }
}

#[test]
fn handler_above_a_call_out_of_inlined_code_returns_into_its_frames() {
    // The pattern of JetStream's WSL parser that the template retry exposed
    // (design-jsir.md §14.32.1; it does not depend on the retry): `scope`
    // inlines `post`, which calls `term` with lazy frames; `term` reaches
    // the inner `scope2`, whose own call out of its inlined `post2` throws.
    // Compiled code passes the exception up as an exit code, so `scope2`'s
    // handler runs only once frames are unwound: that must happen before
    // the outer call out of inlined code finishes, while the virtual frame
    // of `post` exists, so that `term` returns into it (before the fix the
    // handler ran from the interpreter's top-level unwind, `term`'s caller
    // was gone and the parse went wrong: "want ) got a").
    let (r, inlined, _) = inl_default(
        "function SErr(m) { this.m = m; } \
         function Lexer(toks) { this.toks = toks; this.i = 0; } \
         Lexer.prototype.next = function () { return this.i >= this.toks.length ? null : this.toks[this.i++]; }; \
         Lexer.prototype.peek = function () { return this.i >= this.toks.length ? null : this.toks[this.i]; }; \
         Lexer.prototype.fail = function (m) { throw new SErr(m); }; \
         Lexer.prototype.scope = function (cb) { var s = this.i; try { return cb(); } catch (e) { if (e instanceof SErr) { this.i = s; return null; } throw e; } }; \
         Lexer.prototype.scope2 = function (cb) { var s = this.i; try { return cb(); } catch (e) { if (e instanceof SErr) { this.i = s; return null; } throw e; } }; \
         function parse(toks) { \
           var lexer = new Lexer(toks); \
           function consume(t) { var n = lexer.next(); if (n !== t) lexer.fail('want ' + t + ' got ' + n); return n; } \
           function term() { if (lexer.peek() == '(') { consume('('); var e = expr2(); consume(')'); return '(' + e + ')'; } return lexer.next(); } \
           function term2() { return lexer.next(); } \
           function post() { var l = term(); var t = consume('++'); return l + t; } \
           function post2() { var l = term2(); var t = consume('++'); return l + t; } \
           function expr2() { var r = lexer.scope2(post2); if (r) return r; return term2(); } \
           function expr() { var r = lexer.scope(post); if (r) return r; return term(); } \
           var e = expr(); consume(';'); return e; } \
         var src = ['(', 'a', ')', ';'], bad = 0, last = ''; \
         for (var k = 0; k < 400; k++) { var v; try { v = parse(src); } catch (e) { v = e.m; } if (v !== '(a)') { bad++; last = v; } } \
         bad + ':' + last + ':' + parse(['x', '++', ';'])",
    );
    assert!(inlined > 0 || !lazy_on(), "nothing inlined: {r}");
    assert_eq!(r, "string 0::x++");
}
