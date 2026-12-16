//! Exceptions raised in inlined callees and caught (or not) by handlers of
//! the function they are inlined into: which handler runs is looked up by
//! the pc of the compiled function's frame, so whatever runs with lazy
//! inlined frames (design-jsir.md §14.25: calls, accessors, generic loads
//! and stores) must leave it at the call the inlined code hangs from. Each
//! script runs in the interpreter, with the optimizing tier forced and at
//! the default thresholds; results must agree.

use super::{check, check_inline, eval, eval_opt, new_vm, opt_vm};

/// Runs `src` in every configuration and checks the result against
/// `expected` (the interpreter's is checked too). `src` must get calls
/// inlined at the default thresholds.
fn exc(src: &str, expected: &str) {
    let on = std::env::var("OXJS_IR_INLINE").map_or(true, |v| v.trim() != "0");
    crate::inline::STAGE_C_OVERRIDE.with(|s| s.set(Some(on)));
    // Without lazy frames fewer callees are inlined.
    let on = on && crate::inline::lazy_frames();
    let expected = format!("string {expected}");
    assert_eq!(eval(&mut new_vm(), src), expected, "interpreter:\n{src}");
    // Low thresholds, synchronous and in the background.
    let (_, inlined, _) = check_inline(src);
    assert!(inlined > 0 || !on, "nothing inlined:\n{src}");
    // Forced, and the optimizing tier almost at once.
    for (threshold, opt) in [(0, 0), (3, 2), (8, 4)] {
        assert_eq!(
            eval_opt(src, threshold, opt).0,
            expected,
            "threshold {threshold}, optimizing threshold {opt}, script:\n{src}"
        );
    }
    // The default thresholds, synchronous and (odd) in the background.
    let (t, o) = (crate::DEFAULT_THRESHOLD, crate::DEFAULT_OPT_THRESHOLD);
    for opt in [o, o | 1] {
        let (mut vm, jit) = opt_vm(t, opt);
        assert_eq!(
            eval(&mut vm, src),
            expected,
            "default thresholds (optimizing: {opt}), script:\n{src}"
        );
        assert!(
            jit.opt_inlined() > 0 || opt != o || !on,
            "nothing inlined at the default thresholds:\n{src}"
        );
    }
}

/// `bad` throws a TypeError for `null`; it is inlined into its callers.
const BAD: &str = "function bad(o) { return o.x; } ";

#[test]
fn a_load_of_an_inlined_callee_throws_into_the_callers_catch() {
    exc(
        &format!(
            "{BAD} function inner(n) {{ var r = 0, m; for (var i = 0; i < n; i++) {{ var a = i % 3 ? {{ x: 1 }} : null; \
               try {{ r += bad(a); }} catch (e) {{ r += 1000; m = e.message; }} }} return r + ':' + m; }} inner(6000)"
        ),
        "2004000:Cannot read properties of null (reading 'x')",
    );
}

#[test]
fn locals_changed_before_the_throw_are_seen_by_the_catch() {
    // Unboxed, tagged and block-scoped locals, the loop going on after the
    // catch.
    exc(
        &format!(
            "{BAD} function run(n) {{ var s = 0, t = '', d = 0.5, k, wrong = 0; \
               for (var i = 0; i < n; i++) {{ k = i * 3; let z = d; var v = i & 1 ? {{ x: i }} : null; \
                 try {{ k = k + 1; d = d * 0.5 + i; z = d + i; t = 't' + i % 7; s += bad(v); k = -1; z = 0; }} \
                 catch (e) {{ s++; if (k !== i * 3 + 1 || z !== d + i || t !== 't' + i % 7) wrong++; }} }} \
               return [s, k, d, t, wrong].join(); }} run(6000)"
        ),
        "9003000,-1,11996,t0,0",
    );
}

#[test]
fn throws_two_and_three_levels_down() {
    exc(
        "function l3(o, v) { if (v % 7 === 0) throw new RangeError('r' + v); return o.x; } \
         function l2(o, v) { return l3(o, v) + 1; } function l1(o, v) { return l2(o, v) + 1; } \
         function run(n) { var r = 0, t = 0, g = 0, m = ''; for (var i = 1; i < n; i++) { \
           var a = i % 5 ? { x: 1 } : undefined; \
           try { r += l1(a, i); } catch (e) { if (e instanceof RangeError) g++; else t++; m = e.message; } \
           try { r += l2(a, i); } catch (e) { if (e instanceof RangeError) g++; else t++; } } \
           return [r, t, g, m].join(); } run(6000)",
        "20570,2056,1714,r5999",
    );
}

#[test]
fn the_innermost_of_several_handlers_catches() {
    // With the frame's pc left at an earlier call, another handler of the
    // function (or none) was found.
    exc(
        &format!(
            "{BAD} function run(n) {{ var a = 0, b = 0, c = 0; for (var i = 0; i < n; i++) {{ \
               var o = i % 3 ? {{ x: 1 }} : null, p = i % 5 ? {{ x: 1 }} : null; bad({{ x: 1 }}); \
               try {{ a += bad(p); }} catch (e) {{ try {{ b += bad(o); }} catch (f) {{ c++; }} b += 3; }} \
               try {{ bad({{ x: 0 }}); for (var j = 0; j < 3; j++) {{ try {{ c += bad(j == i % 4 ? null : {{ x: 2 }}); }} catch (e) {{ c += 7; continue; }} }} }} \
               catch (e) {{ a = -1e9; }} }} return [a, b, c].join(); }} run(6000)"
        ),
        "4800,4400,58900",
    );
}

#[test]
fn finally_blocks_of_the_caller_run() {
    exc(
        &format!(
            "{BAD} function one(a, L) {{ var q = 1; try {{ q = 2; q += bad(a); q = 100; }} finally {{ L.n += q; q = 7; }} return q; }} \
             function two(n) {{ var f = 0, c = 0; for (var i = 0; i < n; i++) {{ \
               try {{ try {{ f += bad(i % 3 ? {{ x: 1 }} : null); }} finally {{ f += 2; }} }} catch (e) {{ c++; }} finally {{ f += 4; }} }} return f + ':' + c; }} \
             function run(n) {{ var L = {{ n: 0 }}, c = 0, r = 0; for (var i = 0; i < n; i++) {{ \
               try {{ r += one(i % 4 ? {{ x: i }} : null, L); }} catch (e) {{ c++; }} }} return r + ':' + c + ':' + L.n; }} \
             function swallow(n) {{ var f = 0; for (var i = 0; i < n; i++) {{ \
               l: try {{ f += bad(i % 3 ? {{ x: 1 }} : null); }} finally {{ f += 2; break l; }} }} return f; }} \
             [run(6000), two(6000), swallow(6000)].join()"
        ),
        "31500:1500:453000,40000:2000,16000",
    );
}

#[test]
fn handlers_of_the_callee_itself_and_rethrows() {
    // `own` has a handler (not inlined itself, but `bad` is inlined into
    // it); `par` calls it out of inlined code.
    exc(
        &format!(
            "{BAD} function own(o) {{ try {{ return bad(o); }} catch (e) {{ return -1; }} }} \
             function again(o) {{ try {{ return own(o) + bad(o); }} catch (e) {{ throw e; }} }} \
             function other(o) {{ try {{ return bad(o); }} catch (e) {{ throw new RangeError('o'); }} }} \
             function par(o) {{ return own(o) + bad(o); }} \
             function run(n) {{ var r = 0, c = 0; for (var i = 0; i < n; i++) {{ var o = i % 3 ? {{ x: 1 }} : null; r += own(o); \
               try {{ r += again(o); }} catch (e) {{ c += e instanceof TypeError ? 1 : 1e6; }} \
               try {{ r += other(o); }} catch (e) {{ c += e instanceof RangeError ? 1e3 : 1e6; }} \
               try {{ r += par(o); }} catch (e) {{ c += e instanceof TypeError ? 1 : 1e6; }} }} return r + ':' + c; }} run(6000)"
        ),
        "22000:2004000",
    );
}

#[test]
fn constructors_run_inline_throw() {
    exc(
        "function P(o) { this.a = o.x; this.b = 2; } \
         class A { constructor(o) { this.v = o.x; } } class B extends A { constructor(o) { super(o); this.w = o.x + 1; } } \
         function run(n) { var r = 0, c = 0; for (var i = 0; i < n; i++) { var o = i % 3 ? { x: 1 } : null, p; \
           try { p = 5; p = new P(o); r += p.a; } catch (e) { c += p; } \
           try { r += new A(o).v; } catch (e) { c += 100; } \
           try { r += new B(o).w; } catch (e) { c += 1000; } } return r + ':' + c; } run(6000)",
        "16000:2210000",
    );
}

#[test]
fn accessors_of_inlined_callees_throw() {
    // Bodies run inline, accessors called with lazy frames, generic
    // `[[Set]]` failures of strict code.
    exc(
        "function C(v) { this._v = v; } \
         Object.defineProperty(C.prototype, 'g', { get: function () { return this._v.x; }, set: function (o) { this._v = o; this._k = o.x; } }); \
         function rd(p) { return p.g; } function wr(p, o) { p.g = o; return 1; } \
         var t = { i: 0, get a() { if (this.i % 3 === 0) throw new RangeError('a' + this.i); return 1; }, set a(v) { if (v % 5 === 0) throw new RangeError('s' + v); } }; \
         function ga(o) { return o.a; } function sa(o, v) { o.a = v; return 1; } \
         function sq(o, v) { 'use strict'; o.q = v; return 1; } var fr = Object.freeze({ q: 1 }); \
         function run(n) { var r = 0, c = 0, d = 0, m = '', p = new C({ x: 1 }); for (var i = 0; i < n; i++) { var o = i % 3 ? { x: 2 } : null; t.i = i; \
           try { r += wr(p, o); } catch (e) { c += 1; } try { r += rd(p); } catch (e) { c += 1e4; } \
           try { r += ga(t); } catch (e) { d += 1; m = e.message; } try { r += sa(t, i); } catch (e) { d += 1e4; m += e.message; } \
           try { r += sq(i % 3 ? { q: 0 } : fr, i); } catch (e) { c += 1e8; } try { r += sq(i % 3 ? { q: 0 } : null, i); } catch (e) { d += 1e8; } } \
           return [r, c, d, m].join(); } run(6000)",
        "28800,200020002000,200012002000,a5997",
    );
}

#[test]
fn builtins_and_calls_of_inlined_callees_throw() {
    exc(
        "function rep(s, n) { return s.repeat(n).length; } function cal(f) { return f(); } function met(o) { return o.m(1); } \
         function und(x) { return undefinedName + x; } function idx(o, i) { return o[i]; } function sid(o, i) { o[i] = 1; return 1; } \
         function has(o) { return 'a' in o ? 1 : 0; } function mix(a, b) { return Number(a + b); } function nw(F) { return new F().x; } \
         function num(o) { return +o; } function boom(v) { if (v % 3 === 0) throw v; return 1; } function bom2(v) { return boom(v); } \
         var evil = { valueOf: function () { throw new EvalError('vo'); } }; function one() { return 1; } function X() { this.x = 1; } var M = { m: function (x) { return x; } }; \
         function run(n) { var r = 0, c = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], prims = 0; for (var i = 0; i < n; i++) { var y = i % 3 !== 0; \
           try { r += rep('x', y ? 1 : -1); } catch (e) { c[0] += e instanceof RangeError; } \
           try { r += cal(y ? one : {}); } catch (e) { c[1] += e instanceof TypeError; } \
           try { r += met(y ? M : {}); } catch (e) { c[2] += e instanceof TypeError; } \
           try { r += und(1); } catch (e) { c[3] += e instanceof ReferenceError; } \
           try { r += idx(y ? [1, 1] : null, 1); } catch (e) { c[4] += e instanceof TypeError; } \
           try { r += sid(y ? [1, 2] : undefined, 1); } catch (e) { c[5] += e instanceof TypeError; } \
           try { r += has(y ? { a: 1 } : 5); } catch (e) { c[6] += e instanceof TypeError; } \
           try { r += mix(1n, y ? 0n : 1); } catch (e) { c[7] += e instanceof TypeError; } \
           try { r += nw(y ? X : 5); } catch (e) { c[8] += e instanceof TypeError; } \
           try { r += num(y ? 1 : evil); } catch (e) { c[9] += e instanceof EvalError; } \
           try { r += bom2(i); } catch (e) { c[10]++; prims += e === i; } } return r + ':' + c + ':' + prims; } run(3000)",
        "20000:1000,1000,1000,3000,1000,1000,1000,1000,1000,1000,1000:1000",
    );
}

#[test]
fn apply_call_and_polymorphic_callees_throw() {
    exc(
        "function A() {} function B() {} function D() {} \
         A.prototype.f = function (o) { return o.x; }; B.prototype.f = function (o) { return o.y.z; }; D.prototype.f = function (o) { return o.q(); }; \
         function tgt(o) { return o.x; } function ap() { return tgt.apply(this, arguments); } function cl(o) { return tgt.call(this, o); } \
         function run(n) { var os = [new A(), new B(), new D()], r = 0, c = 0; for (var i = 0; i < n; i++) { \
           var v = i % 12 === 0 ? null : i % 4 ? { x: 1, y: { z: 2 }, q: function () { return 3; } } : {}; \
           try { r += os[i % 3].f(v) | 0; } catch (e) { c++; } \
           try { r += ap(v) | 0; } catch (e) { c += 1e4; } try { r += cl(v) | 0; } catch (e) { c += 1e8; } } return r + ':' + c; } run(6000)",
        "18000:50005001500",
    );
}

#[test]
fn iterators_close_when_an_inlined_callee_throws() {
    // The close of `for`-`of` is a handler of the loop's function: with the
    // wrong pc the exception skipped it silently.
    exc(
        &format!(
            "{BAD} function It(L) {{ this.i = 0; this.L = L; }} \
             It.prototype.next = function () {{ return {{ done: this.i >= 5, value: this.i++ }}; }}; \
             It.prototype[Symbol.iterator] = function () {{ return this; }}; \
             It.prototype['return'] = function () {{ this.L.c++; return {{}}; }}; \
             function run(n) {{ var L = {{ c: 0 }}, r = 0, c = 0; for (var i = 0; i < n; i++) {{ \
               try {{ for (var v of new It(L)) r += bad(v === i % 7 ? null : {{ x: v }}); }} catch (e) {{ c++; }} }} return [r, c, L.c].join(); }} \
             function arr(n) {{ var r = 0, c = 0, A = [{{ x: 1 }}, null, {{ x: 3 }}]; for (var i = 0; i < n; i++) {{ \
               try {{ for (var v of A) r += bad(v); }} catch (e) {{ c++; }} }} return r + ':' + c; }} \
             [run(2100), arr(2100)].join('|')"
        ),
        "9000,1500,1500|2100:2100",
    );
}

#[test]
fn arguments_and_closures_in_the_catch() {
    exc(
        &format!(
            "{BAD} function one(a, b) {{ try {{ b = b + 1; return bad(a); }} catch (e) {{ return arguments.length * 100 + arguments[1] * 10 + b; }} }} \
             function str(a, b) {{ 'use strict'; try {{ b = b + 1; return bad(a); }} catch (e) {{ return arguments.length * 100 + arguments[1] * 10 + b; }} }} \
             function env(n) {{ var r = 0, f; for (let i = 0; i < n; i++) {{ let z = i % 10; \
               try {{ let y = z * 2; f = function () {{ return y + z; }}; r += bad(i % 3 ? {{ x: 1 }} : null); }} \
               catch (e) {{ let y = z + 5; f = function () {{ return y - z + (e ? 1 : 0); }}; }} r += f(); }} return r; }} \
             function run(n) {{ var r = 0; for (var i = 0; i < n; i++) {{ r += one(i % 3 ? {{ x: 1 }} : null, 3); r += str(i % 3 ? {{ x: 1 }} : null, 3, 5); }} return r; }} \
             [run(6000), env(6000)].join()"
        ),
        "1164000,70000",
    );
}

#[test]
fn generators_and_async_functions_catch_throws_of_inlined_callees() {
    exc(
        &format!(
            "{BAD} function step(i) {{ try {{ return bad(i % 3 ? {{ x: 1 }} : null); }} catch (e) {{ return 10; }} }} \
             function* g(n) {{ for (var i = 0; i < n; i++) {{ try {{ yield bad(i % 3 ? {{ x: 1 }} : null); }} catch (e) {{ yield 10; }} }} }} \
             function run(n) {{ var s = 0; for (var v of g(n)) s += v; for (var i = 0; i < n; i++) s += step(i); return s; }} String(run(6000))"
        ),
        "48000",
    );
}

#[test]
fn throws_after_deopts_of_inlined_code() {
    // Warm on one shape, then exits out of the inlined code (another
    // shape, not a Number) and exceptions in the same activation.
    exc(
        "function f(o) { return o.x + 1; } function g(o) { return f(o) * 2; } \
         function run(os, n) { var r = 0, c = 0; for (var i = 0; i < n; i++) { var k = i; try { k += 1; r += g(os[i % os.length]); } catch (e) { c += k; } } return r + ':' + c; } \
         var A = [{ x: 1 }, { x: 2 }], o = []; for (var j = 0; j < 120; j++) run(A, 50); \
         o.push(run([{ x: 1 }, { y: 1, x: 'a' }], 20)); o.push(run([{ x: 1 }, null], 20)); \
         o.push(run([{ get x() { throw 5; } }, { z: 1, x: 2 }], 20)); o.push(run([{ x: 1 }, { x: Symbol() }, { x: 2n }], 21)); \
         for (j = 0; j < 120; j++) run([{ x: 1 }, null, { x: 1.5 }], 50); o.push(run([{ x: 1 }, null, { x: 1.5 }], 50)); o.join()",
        "NaN:0,40:110,60:100,28:161,148:442",
    );
}

#[test]
fn stack_traces_name_the_line_of_the_inlined_call() {
    // An error thrown by the inlined callee, and one created in a getter it
    // calls with lazy frames (nothing thrown: only the stack walk reads the
    // compiled frame's pc).
    exc(
        "function bad(o) {\n return o.x; }\n\
         function mid(o) {\n return bad(o); }\n\
         function G() {} Object.defineProperty(G.prototype, 'g', { get: function () { var s = 0; for (var i = 0; i < 2; i++) s += i;\n  return new Error('q').stack; } });\n\
         function rd(o) {\n  return o.g; }\n\
         function at(s) { return s.split(String.fromCharCode(10)).map(function (l) { var p = l.match(/:(\\d+):\\d+\\)?$/); return p ? p[1] : ''; }).join('/'); }\n\
         function run(n) { var seen = {}, g = new G(), pad = 0, k;\n\
         for (var i = 0; i < n; i++) { var a = i % 3 ? { x: 1 } : null;\n\
         pad += at.length;\n\
         try {\n\
           mid(a);\n\
           pad += 2;\n\
         } catch (e) { k = at(e.stack); seen[k] = (seen[k] || 0) + 1; }\n\
         pad += rep(3);\n\
         k = rd(g);\n\
         pad += rep(4); k = at(k); seen[k] = (seen[k] || 0) + 1;\n\
         }\n\
         return Object.keys(seen).map(function (k) { return k + '=' + seen[k]; }).join(); }\n\
         function rep(x) { return x; }\n\
         run(3000)",
        "/2/4/14/23=1000,/6/8/18/23=3000",
    );
}

#[test]
fn stack_overflow_through_inlined_accessors_is_caught() {
    // The frame limit is lowered while virtual frames exist: it must be
    // what it was after the exception, or later calls run out of frames.
    // (A thread of its own: the VM's stack limit is larger than a test
    // thread's stack.)
    let run = || {
        exc(
            "function R() {} Object.defineProperty(R.prototype, 'g', { get: function () { return deep(this) + 1; } }); \
         function deep(o) { return o.g; } function bad(o) { return o.x; } \
         function down(k) { return k === 0 ? 0 : 1 + down(k - 1); } \
         function run(n) { var c = 0, r = new R(); for (var i = 0; i < n; i++) { try { bad(i % 2 ? { x: 1 } : null); } catch (e) { c++; } \
           if (i % 400 === 399) try { deep(r); } catch (e) { c += e instanceof RangeError ? 1000 : 1e9; } } return c + ':' + down(200); } run(2000)",
            "6000:200",
        )
    };
    std::thread::Builder::new()
        .stack_size(32 << 20)
        .spawn(run)
        .expect("a thread")
        .join()
        .expect("no panic");
}

#[test]
fn getters_pushed_by_compiled_code_throw() {
    // The frame of a getter the stubs push (`rt::getter_sites`): its
    // exceptions reach the caller's handlers with the caller's pc at the
    // load, whether thrown by the getter, by a call in it or by the frame
    // limit; `finally`, stack traces and calls after the exception are
    // unaffected.
    let src = "class T { constructor(i) { this.i = i; } get a() { if (this.i % 3 === 0) throw new RangeError('a' + this.i); return 1; }\n\
         get b() { return this.o.x; }\n\
         get c() { try { return this.a; } finally { T.n++; } }\n\
         get e() { return new Error('e').stack; } } T.n = 0;\n\
         var own = Object.defineProperty({}, 'p', { get() { throw new TypeError('own'); } });\n\
         function at(s) { return s.split(String.fromCharCode(10)).slice(0, 2).map(function (l) { var p = l.match(/:(\\d+):\\d+\\)?$/); return p ? p[1] : ''; }).join('/'); }\n\
         function run(n) { var r = 0, c = [0, 0, 0, 0], m = '', t, lines = {};\n\
         for (var i = 0; i < n; i++) { t = new T(i); t.o = i % 2 ? { x: 2 } : null;\n\
         try { r += t.a; } catch (e) { c[0]++; m = e.message; }\n\
         try { r += 1; r += t.b;\n\
           r += 10; } catch (e) { c[1]++; lines[at(e.stack)] = 1; }\n\
         try { try { r += t.c; } finally { c[2]++; } } catch (e) { c[2] += 1000; }\n\
         try { own.p; c[3] = NaN; } catch (e) { c[3]++; }\n\
         lines[at(t.e)] = 1;\n\
         } return [r, c, m, T.n, Object.keys(lines)].join(); }\n\
         run(300)";
    let (r, _) = check(src);
    assert!(
        r.starts_with("string 2500,100,150,100300,300,a297,300,"),
        "{r}"
    );
    // Deep recursion through a getter, then shallow calls again.
    let run = || {
        let (r, _) = check(
            "class R { get g() { return this.g + 1; } get h() { return 5; } } var r = new R(), n = 0; \
             function f() { try { return r.g; } catch (e) { return e instanceof RangeError ? 1 : 1e6; } } \
             for (var i = 0; i < 6; i++) { n += f(); n += r.h; } n",
        );
        assert_eq!(r, "36");
    };
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(run)
        .expect("a thread")
        .join()
        .expect("no panic");
}
