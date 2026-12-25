//! JSIR (`docs/design-jsir.md`): each script runs in the interpreter, then
//! with the optimizing tier cold (on the first baseline entry, no feedback)
//! and warm (after feedback, synchronously and in the background); the
//! results must agree, and JSIR must have compiled something without
//! refusing anything.

use std::rc::Rc;

use super::{eval, new_vm};
use crate::{Jit, JitBackend};

/// A VM with the optimizing tier on.
fn vm(threshold: u32, opt: u32) -> (oxide_js_vm::Vm, Rc<Jit>) {
    let mut vm = new_vm();
    let jit = Rc::new(Jit::new().expect("JIT supported on this host"));
    assert!(jit.enable_inline_objects(&vm));
    jit.set_opt(Some(opt));
    jit.set_background(opt % 2 == 1 && threshold > 0);
    vm.set_jit(Some(jit.clone() as Rc<dyn JitBackend>), threshold);
    // The root check (`OXJS_IR_ROOT_CHECK=1`) needs a collection at every
    // safepoint (`crate::install` sets it for the shell).
    if crate::ir::root_check() {
        vm.set_gc_stress(true);
    }
    (vm, jit)
}

/// Runs `src` everywhere; returns the result and the deopts of the cold
/// JSIR run.
fn check_jsir(src: &str) -> (String, u64) {
    let expected = eval(&mut new_vm(), src);
    let mut deopts = 0;
    for (threshold, opt) in [(0, 0), (3, 21), (3, 20)] {
        let (mut vm, jit) = vm(threshold, opt);
        let before = jit.opt_stats().1;
        let got = eval(&mut vm, src);
        assert_eq!(got, expected, "threshold {threshold}, opt {opt}:\n{src}");
        let (compiled, refused) = jit.jsir_stats();
        assert_eq!(refused, 0, "JSIR refused a function:\n{src}");
        if threshold == 0 {
            assert!(compiled > 0, "JSIR compiled nothing:\n{src}");
            deopts = jit.opt_stats().1 - before;
        }
    }
    (expected, deopts)
}

#[test]
fn numbers_in_loops() {
    let (r, _) = check_jsir(
        "function f(n) { var s = 0, t = 0.5; for (var i = 0; i < n; i++) { s = (s + i * 3) | 0; t = t * 1.5 - i; } return s + ':' + t; } \
         var out = []; for (var k = 0; k < 30; k++) out.push(f(k)); out.join()",
    );
    assert!(r.starts_with("string 0:0.5"), "{r}");
}

#[test]
fn int32_overflow_and_negative_zero_deopt() {
    let (r, deopts) = check_jsir(
        "function f(a, b) { var x = a | 0, y = b | 0; for (var i = 0; i < 3; i++) x = x * y; return x; } \
         var out = []; for (var k = 0; k < 20; k++) out.push(f(k, 2)); \
         out.push(f(1e5, 1e5), f(0, -1), 1 / f(0, -1), f(-7, 0)); out.join()",
    );
    assert!(r.contains("100000000000000000000,0,-Infinity"), "{r}");
    // Forced exits (`OXJS_IR_DEOPT`) record no deopt.
    assert!(deopts > 0 || crate::ir::deopt_mode().is_some(), "no deopt");
}

#[test]
fn remainders_shifts_and_bit_operators() {
    check_jsir(
        "function f(x, y) { return [x % y, x >> 2, x >>> 1, x << 3, x & y, x | y, x ^ y, ~x, -x, +x]; } \
         var out = []; for (var k = -5; k < 20; k++) out.push(f(k, 3).join(':')); \
         out.push(f(-7, 2).join(':'), f(-0, 5).join(':'), f(2147483647, 1).join(':')); out.join()",
    );
}

#[test]
fn comparisons_and_branches() {
    check_jsir(
        "function f(a, b) { var n = 0; if (a < b) n += 1; if (a >= b) n += 2; if (a == b) n += 4; \
           if (a != b) n += 8; if (!(a > b)) n += 16; return n; } \
         var out = []; for (var k = 0; k < 40; k++) out.push(f(k % 7, 3), f(k * 0.5, 2.5)); \
         out.push(f(NaN, 1), f('a', 'b')); out.join()",
    );
}

#[test]
fn generic_instructions_through_the_bridge() {
    check_jsir(
        "function f(o, n) { var s = ''; for (var i = 0; i < n; i++) { s += o.name + i; o.count = (o.count | 0) + 1; \
           if (typeof o.k === 'undefined') o.k = [i]; else o.k.push(i); } return s + o.count + o.k.length; } \
         var out = []; for (var k = 0; k < 10; k++) out.push(f({name: 'x'}, k)); out.join('|')",
    );
}

#[test]
fn exceptions_with_unboxed_registers() {
    check_jsir(
        "function g(i) { if (i % 5 == 4) throw new Error('e' + i); return i; } \
         function f(n) { var s = 0, c = 0; for (var i = 0; i < n; i++) { try { s += g(i) * 2; } catch (e) { c += i; } } return s + ':' + c; } \
         var out = []; for (var k = 0; k < 25; k++) out.push(f(k)); out.join()",
    );
}

#[test]
fn osr_entry_with_unboxed_registers() {
    // One call: the loop runs in the baseline, then enters JSIR code at its
    // header with the registers checked and unboxed.
    let (mut vm, jit) = vm(3, 50);
    let src = "function k(n) { var s = 0, t = 1.5; for (var i = 0; i < n; i++) { s = (s + i * 7) % 1000003; t = t * 1.0000001; } return s + ':' + t.toFixed(3); } \
               k(20000)";
    assert_eq!(eval(&mut vm, src), "string 925803:1.503");
    assert!(jit.jsir_stats().0 > 0, "JSIR compiled nothing");
}

#[test]
fn math_and_string_built_ins() {
    check_jsir(
        "function f(s, n) { var h = 0, out = ''; for (var i = 0; i < n; i++) { \
             h = (h * 31 + s.charCodeAt(i % s.length)) | 0; out += String.fromCharCode(65 + i % 26); \
             h += Math.floor(Math.sqrt(i)) + Math.max(i, 3) - Math.abs(-i); } return h + out.length + out; } \
         var a = []; function p(n) { for (var i = 0; i < n; i++) a.push(i * 2); return a.length; } \
         var out = []; for (var k = 0; k < 20; k++) out.push(f('hello', k), p(k)); \
         Math.sqrt = function (x) { return -x; }; out.push(f('ab', 4)); out.join()",
    );
}

#[test]
fn field_loads_speculated_by_shape() {
    let (r, deopts) = check_jsir(
        "function P(x, y) { this.x = x; this.y = y; } \
         function len(p) { return Math.sqrt(p.x * p.x + p.y * p.y); } \
         function sum(ps) { var s = 0; for (var i = 0; i < ps.length; i++) s += len(ps[i]); return s; } \
         var ps = []; for (var i = 0; i < 50; i++) ps.push(new P(i, i + 1)); \
         var out = [sum(ps)]; for (var k = 0; k < 10; k++) out.push(sum(ps)); \
         ps[3] = {y: 4, x: 3}; out.push(sum(ps)); ps[4] = {x: 'a', y: 1}; out.push(sum(ps)); out.join()",
    );
    assert!(r.contains("NaN"), "{r}");
    // Forced exits (`OXJS_IR_DEOPT`) may leave before the shape miss.
    assert!(
        deopts > 0 || crate::ir::deopt_mode().is_some(),
        "no deopt on the new shape"
    );
}

#[test]
fn typed_arrays_and_lengths_through_bridges() {
    check_jsir(
        "function h(a, n) { var x = 0; for (var i = 0; i < n; i++) x = (x * 31 + (a[i] ^ (a[(i + 1) & 15] >>> 2))) | 0; return x + a.length; } \
         var i32 = new Int32Array(16), u32 = new Uint32Array(16); for (var i = 0; i < 16; i++) i32[i] = i * 123457 - 99999; \
         u32[2] = 4000000000; var r = []; for (var k = 0; k < 30; k++) r[0] = h(i32, 16); \
         r.push(h(u32, 16), h(new Float64Array(16), 16), h([1, 2, 3], 3), h(i32, 20)); r.join()",
    );
}

#[test]
fn dense_elements_inline_with_the_bridge_on_misses() {
    check_jsir(
        "function sum(a, n) { var s = 0; for (var i = 0; i < n; i++) { var x = a[i]; s += (x === undefined ? 100 : x); } return s; } \
         function fill(a, n, v) { for (var i = 0; i < n; i++) a[i] = v + i; return a; } \
         var a = [1, 2, 3, 4, 5, 6, 7, 8]; var out = []; for (var k = 0; k < 20; k++) out.push(sum(a, 8)); \
         out.push(sum([1, , 3], 3), sum(a, 12), sum({0: 5, 1: 6, length: 2}, 2), sum('abc', 3)); \
         var b = fill([0, 0, 0, 0], 4, 10); out.push(b.join(':')); fill(b, 6, 1); out.push(b.join(':')); \
         var f = Object.freeze([1, 2, 3]); try { fill(f, 3, 7); } catch (e) { out.push('frozen'); } out.push(f.join(':')); \
         var o = [{}, {}]; fill(o, 2, 'x'); out.push(o.join(':')); out.join()",
    );
}

#[test]
fn numeric_named_stores_with_misses() {
    check_jsir(
        "function P() { this.x = 0; this.y = 0; } \
         function step(p, n) { for (var i = 0; i < n; i++) { p.x = p.x + 1.5; p.y = i * 2; } return p.x + p.y; } \
         var p = new P(), out = []; for (var k = 0; k < 20; k++) out.push(step(p, 10)); \
         var q = {y: 1, x: 2}; out.push(step(q, 3)); \
         var r = {get x() { return 7; }, set x(v) { out.push('set ' + v); }, y: 0}; out.push(step(r, 2)); \
         var s = Object.freeze(new P()); out.push(step(s, 2)); out.join()",
    );
}

#[test]
fn registers_live_at_the_entry() {
    // `t` and `u` are read before they are written: live at pc 0, so the
    // entry passes their (undefined) values to the first block.
    check_jsir(
        "function f(n) { var t, u; for (var i = 0; i < n; i++) { if (t === undefined) t = 0; t += i; u = u || 'x'; } return t + u; } \
         var out = []; for (var k = 0; k < 20; k++) out.push(f(k)); out.join()",
    );
}

#[test]
fn inlined_calls_bail_out_through_their_frame() {
    // `get` is inlined into the loop; when `p` changes shape the inlined
    // load fails and the callee's frame is rebuilt (a deopt only an
    // inlined call can make: a generic call takes the slow path).
    let src = "function get(p, k) { var t = p.x; if (k > 2) t = t + k; return t * 2; } \
         function sum(p, n) { var s = 0; for (var i = 0; i < n; i++) s += get(p, i); return s; } \
         var p = {x: 1}, out = []; for (var j = 0; j < 30; j++) out.push(sum(p, 10)); \
         var q = {y: 0, x: 5}; out.push(sum(q, 10)); \
         function thrower(o) { return o.x.y; } function call(o) { try { return thrower(o); } catch (e) { return String(e.stack).indexOf('thrower') >= 0; } } \
         for (var j = 0; j < 30; j++) call({x: {y: j}}); out.push(call({x: null})); out.join()";
    let (r, _) = check_jsir(src);
    assert!(r.ends_with("true"), "{r}");
    // Warm (synchronous): the call sites have their templates, so the
    // calls are inlined.
    let (mut vm, jit) = vm(3, 20);
    assert_eq!(eval(&mut vm, src), r);
    assert!(
        jit.opt_stats().1 > 0 || crate::ir::deopt_mode().is_some(),
        "no bail-out"
    );
}

#[test]
fn phi_representations_per_value() {
    check_jsir(
        "function f(n) { var t = 0; for (var i = 0; i < n; i++) { t = t + i * 0.5; } return t.toFixed(2); } \
         function g(n, s) { var t = 0, u = 1; for (var i = 0; i < n; i++) { t = t + 0.5; u = u * 2 | 0; if (s && i == 3) t = 'x' + t; } return t + ':' + u; } \
         function h(n) { var t = 0; for (var i = 0; i < n; i++) t += i & 7; return t; } \
         var out = []; for (var k = 0; k < 30; k++) out.push(f(k), g(k, k > 20), h(k)); out.push(h(30000)); out.join()",
    );
}

#[test]
fn shape_facts_and_load_forwarding() {
    // Repeated loads of one object's fields across branches and joins (the
    // facts pass removes the later checks and forwards the loads), shape
    // changes by a call between two loads (a bridge: the facts die), a
    // store of a field between two loads of it, polymorphic receivers.
    check_jsir(
        "function P(x, y) { this.x = x; this.y = y; } \
         function f(p, q, c) { var a = p.x + p.y; if (c) a += p.x * 2; else a -= p.y; a += p.x + p.y; \
           if (q) { a += q.x; p.x = p.x + 1; a += p.x; } return a + p.y; } \
         function g(p, h) { var a = p.x; h(p); return a + p.x + p.y; } \
         function addz(p) { p.z = 1; } function noop(p) {} \
         var out = [], p = new P(1, 2), q = new P(3, 4); \
         for (var k = 0; k < 40; k++) { out.push(f(p, k & 1 ? q : null, k & 2)); out.push(g(new P(k, 1), noop)); } \
         out.push(g(new P(5, 6), addz), g({y: 1, x: 2}, noop), f({x: 7, y: 8}, q, 1), f({y: 1, x: 'a'}, null, 0)); \
         function del(p) { delete p.x; p.x = 100; } out.push(g(new P(1, 1), del)); out.join()",
    );
}

#[test]
fn redundant_parameters_around_loops() {
    // Loop-invariant registers (an object, a bound) are parameters of the
    // loop header that the back-edge passes unchanged.
    check_jsir(
        "function P() { this.v = 2.5; this.w = 1; } \
         function f(o, n) { var s = 0; for (var i = 0; i < n; i++) { if (i & 1) s += o.v; else s -= o.w; s += o.v * o.w; } return s; } \
         var o = new P(), out = []; for (var k = 0; k < 30; k++) out.push(f(o, k)); \
         var o2 = new P(); o2.extra = 1; out.push(f(o2, 5), f({w: 2, v: 3}, 4)); out.join()",
    );
}

#[test]
fn shape_checks_hoisted_out_of_loops() {
    // Invariant objects read in loops without calls: their checks move to
    // the preheader. `g` reads `q` only on a branch the loop rarely takes:
    // the hoisted check fails for an object of another shape that the
    // branch never reads (a deopt, then no hoisting there). `h` changes a
    // shape in the loop (nothing is hoisted). `k` nests loops (entries
    // into the inner loop bypass the outer preheader).
    check_jsir(
        "function P(x, y) { this.x = x; this.y = y; } \
         function f(p, n) { var s = 0; for (var i = 0; i < n; i++) s += p.x * i + p.y; return s; } \
         function g(p, q, n) { var s = 0; for (var i = 0; i < n; i++) { s += p.x; if (i == 1000) s += q.y; } return s; } \
         function h(p, n) { var s = 0; for (var i = 0; i < n; i++) { s += p.x; if (i == 3) p.z = i; } return s; } \
         function k(p, n) { var s = 0; for (var i = 0; i < n; i++) { for (var j = 0; j < n; j++) s += p.x * j; s += p.y; } return s; } \
         var out = [], p = new P(2, 3); \
         for (var r = 0; r < 30; r++) out.push(f(p, 20), g(p, p, 20), h(new P(1, 1), 6), k(p, 5)); \
         out.push(f({y: 1, x: 2}, 5), g(p, {a: 1, y: 2}, 10), g(p, {a: 1, y: 2}, 1001), h({x: 4}, 5), k(new P(1.5, 'a'), 3)); \
         out.join()",
    );
}

#[test]
fn tagged_field_stores_with_barriers() {
    // `SetNamed` of objects, strings and other words into existing data
    // properties (the write barrier and the escape marking of strings),
    // with misses on a frozen object, a setter and another shape; many
    // allocations so that collections run between the stores.
    check_jsir(
        "function N(v) { this.v = v; this.next = null; this.s = ''; } \
         function link(a, n) { var h = new N(0), c = h; for (var i = 1; i < n; i++) { var m = new N(i); c.next = m; c.s = 'n' + i; c.v = [i]; c = m; } return h; } \
         function walk(h) { var s = 0, t = ''; while (h) { s += h.v.length || h.v; t = h.s; h = h.next; } return s + t; } \
         var out = []; for (var k = 0; k < 40; k++) out.push(walk(link(null, 30))); \
         function set(o, x) { o.next = x; o.s = x; return o.next === x; } \
         var o = new N(1); for (var k = 0; k < 30; k++) out.push(set(o, k & 1 ? {} : 'q' + k)); \
         out.push(set(Object.freeze(new N(2)), 1)); \
         var w = {v: 0, s: '', set next(x) { out.push('setter'); }}; out.push(set(w, 3)); \
         out.push(set({s: 1, next: 2, v: 3}, 'z')); out.join()",
    );
}

#[test]
fn prototype_data_loads_and_missing_properties() {
    // Loads from one and two levels up the chain and of a missing
    // property, then: a prototype property's value changes (read in
    // place), the prototype gets a property (its shape changes), an own
    // property shadows, `Object.setPrototypeOf` (the receiver's shape
    // changes), an object with a null prototype.
    check_jsir(
        "function A() { this.a = 1; } A.prototype.k = 10; A.prototype.f = 2.5; \
         function B() { A.call(this); this.b = 2; } B.prototype = Object.create(A.prototype); B.prototype.m = 100; \
         function f(o, n) { var s = 0; for (var i = 0; i < n; i++) { s += o.a + o.k + o.m + o.f; if (o.zz !== undefined) s += 1000; } return s; } \
         var out = [], b = new B(); for (var r = 0; r < 30; r++) out.push(f(b, 10)); \
         A.prototype.k = 20; out.push(f(b, 3)); B.prototype.extra = 1; out.push(f(b, 3)); \
         b.m = 7; out.push(f(b, 3)); var c = new B(); A.prototype.zz = 1; out.push(f(c, 2)); \
         Object.setPrototypeOf(c, {k: 1, m: 2, f: 3}); out.push(f(c, 2)); \
         var d = Object.create(null); d.a = 1; out.push(f(d, 2)); out.join()",
    );
}

#[test]
fn one_osr_entry_per_compilation() {
    // Long loops in one activation (each compilation has one OSR entry:
    // the loop that asked; other loops get theirs by recompilation), a
    // nested loop entered from its inner loop, and shape facts from before
    // a loop that reach it now that it is not an entry.
    let src = "function P() { this.x = 1; this.y = 2; } \
         function f(p, n) { var s = 0; for (var i = 0; i < n; i++) s += p.x; for (var j = 0; j < n; j++) s += p.y * j; \
           for (var k = 0; k < 30; k++) for (var m = 0; m < n; m++) s = (s + p.x * m) % 1000003; return s; } \
         function g(p, n) { var s = p.x; for (var i = 0; i < n; i++) s += p.x + p.y; return s; } \
         var p = new P(), out = [f(p, 3000), f(p, 5)]; for (var r = 0; r < 40; r++) out.push(g(p, 20)); \
         out.push(g({y: 1, x: 2}, 3), f({x: 0.5, y: 'a'}, 4)); out.join()";
    check_jsir(src);
    let (mut vm, jit) = vm(3, 50);
    let expected = eval(&mut new_vm(), src);
    assert_eq!(eval(&mut vm, src), expected);
    assert!(jit.jsir_stats().0 > 0, "JSIR compiled nothing");
}

/// [`check_jsir`] with the VM in GC stress mode (a collection at every
/// safepoint, every back-edge reaching one): a reference compiled code
/// holds across a safepoint without keeping it in scanned storage is freed
/// there, and its next use deoptimizes or fails.
fn check_jsir_gc_stress(src: &str) -> String {
    let expected = eval(&mut new_vm(), src);
    for (threshold, opt) in [(0, 0), (3, 20)] {
        let (mut vm, jit) = vm(threshold, opt);
        vm.set_gc_stress(true);
        let got = eval(&mut vm, src);
        assert_eq!(
            got, expected,
            "GC stress, threshold {threshold}, opt {opt}:\n{src}"
        );
        assert_eq!(jit.jsir_stats().1, 0, "JSIR refused a function:\n{src}");
    }
    expected
}

#[test]
fn home_slot_stores_elided_and_rooted_at_safepoints() {
    // `c = c.next` in a loop without bridges: the register's value is not
    // stored to its home slot at the write (home-slot store elision); the
    // node it holds is the only reference to the rest of the list (the head
    // was dropped), so the back-edge safepoint must write it to the frame
    // before it collects. Then the same with a deopt in the loop (the exit
    // writes the dirty registers), a bridge in the loop (it stores them
    // first), and a handler around the loop.
    let r = check_jsir_gc_stress(
        "function mk(n) { var h = null; for (var i = 0; i < n; i++) h = {v: i, next: h}; return {h: h}; } \
         function sum(b) { var c = b.h; b.h = null; var s = 0; while (c) { s += c.v; c = c.next; } return s; } \
         function sum2(b, k) { var c = b.h; b.h = null; var s = 0, d = c; \
           while (c) { s += c.v; d = c; c = c.next; if (s > k) s = s + 0.5; } return s + ':' + d.v; } \
         function sum3(b) { var c = b.h; b.h = null; var s = 0; while (c) { s += c.v; c = c.next; if (c && c.v % 7 == 0) s += String(c.v).length; } return s; } \
         function sum4(b) { var c = b.h; b.h = null; var s = 0; try { while (c) { s += c.v; c = c.next; if (c && c.v == 3) throw c; } } catch (e) { s += e.v * 1000; } return s; } \
         var out = []; for (var r = 0; r < 12; r++) { out.push(sum(mk(60)), sum2(mk(40), 500), sum3(mk(50)), sum4(mk(30))); } out.join()",
    );
    assert!(r.starts_with("string 1770,"), "{r}");
}

#[test]
fn field_loads_forwarded_and_hoisted_across_safepoints() {
    // Loads of fields no store in the loop writes are hoisted to the
    // preheader (with their checks) and forwarded inside the loop, across
    // its back-edge safepoint: the forwarded values are in no register's
    // slot and get extra root slots. Then a store into the slot inside the
    // loop (nothing hoisted), and an object whose shape differs (the
    // hoisted check fails).
    let r = check_jsir_gc_stress(
        "function P(q) { this.q = q; this.w = 1; } \
         function f(o, n) { var s = 0; for (var i = 0; i < n; i++) { s += o.q.k + o.q.k * i; } return s; } \
         function g(o, n) { var s = 0, t; for (var i = 0; i < n; i++) { t = o.q; s += t.k; if (i == 3) o.w = i; } return s + o.w; } \
         function h(o, n) { var s = 0; for (var i = 0; i < n; i++) { s += o.q.k; if (i == 4) o.q = {k: 100}; } return s; } \
         var out = []; for (var r = 0; r < 25; r++) { out.push(f(new P({k: r}), 30), g(new P({k: 2}), 10), h(new P({k: 1}), 8)); } \
         out.push(f({q: {k: 3}, w: 2}, 5), f({w: 0, q: {k: 0.5}}, 4)); out.join()",
    );
    assert!(r.starts_with("string 0,"), "{r}");
}

#[test]
fn stable_prototype_shapes_and_lazy_invalidation() {
    // Prototype-chain objects with stable shapes are not checked; a call in
    // the loop then changes them: a value (read in place), a new property
    // (a transition out of the shape), a deleted one (dictionary mode: the
    // old slot must not be read), a prototype change two levels up, a
    // property that was missing added up the chain. The code must notice
    // after the call (the stable epoch) and leave.
    let (r, _) = check_jsir(
        "function A() { this.a = 1; } A.prototype.k = 10; A.prototype.j = 3; \
         function B() { A.call(this); } B.prototype = Object.create(A.prototype); B.prototype.m = 100; \
         function f(o, n, g) { var s = 0; for (var i = 0; i < n; i++) { s += o.k + o.m + o.j; if (o.zz !== undefined) s += 1000; if (i == 5) g(); } return s; } \
         var out = [], b = new B(), nop = function () {}; for (var r = 0; r < 30; r++) out.push(f(b, 10, nop)); \
         out.push(f(b, 10, function () { A.prototype.k = 20; })); \
         out.push(f(b, 10, function () { B.prototype.x = 1; })); \
         for (var r = 0; r < 20; r++) out.push(f(b, 10, nop)); \
         out.push(f(b, 10, function () { delete A.prototype.j; A.prototype.j = 7; })); \
         for (var r = 0; r < 20; r++) out.push(f(b, 10, nop)); \
         out.push(f(b, 10, function () { Object.setPrototypeOf(A.prototype, {zz: 1}); })); \
         for (var r = 0; r < 20; r++) out.push(f(b, 10, nop)); \
         out.push(f(b, 10, function () { Object.defineProperty(B.prototype, 'm', {value: 5, writable: false}); })); \
         out.push(f(b, 4, nop)); out.join()",
    );
    assert!(r.starts_with("string 1130,"), "{r}");
}

#[test]
fn number_checks_hoisted_out_of_loops() {
    // The Number check of a value the loop does not change runs once, in
    // the preheader: a field hoisted with its check, a parameter, one under
    // a branch; then the value is not a Number (the hoisted check fails,
    // the next compilation keeps the check in the loop), and a loop that
    // never runs its body with a non-Number.
    check_jsir(
        "function P(v) { this.v = v; } \
         function u(o, x, n) { var s = 0; for (var i = 0; i < n; i++) { s += o.v * i; if (i > 2) s -= x; } return s; } \
         var out = []; for (var r = 0; r < 30; r++) out.push(u(new P(r), 0.5, 10)); \
         out.push(u(new P('a'), 1, 4), u(new P(2), 'b', 6), u(new P(3), {}, 2), u(new P(1), 1, 5)); \
         for (var r = 0; r < 10; r++) out.push(u(new P(r), r, 7)); out.push(u(new P(null), 'z', 0)); out.join()",
    );
}

#[test]
fn named_loads_follow_sites_whose_shapes_change() {
    // Constructors created again on every run (as benchmark harnesses do):
    // every run has new shapes, so the field operations deopt; the
    // recompiled code reads the sites at run time and runs the bridge on a
    // miss (which updates the site), own and prototype data properties.
    // Then a receiver that is not an object and a getter at the same site.
    let (r, _) = check_jsir(
        "function run(k) { function B(x) { this.x = x; this.y = 2; } B.prototype.z = 5; \
           function sum(bs) { var s = 0; for (var i = 0; i < bs.length; i++) { var b = bs[i]; s += b.x + b.y * b.z; } return s; } \
           var bs = []; for (var i = 0; i < 20; i++) bs.push(new B(i + k)); return sum(bs); } \
         function g(o) { return o.x; } \
         var out = []; for (var r = 0; r < 25; r++) out.push(run(r)); \
         for (var r = 0; r < 20; r++) out.push(g({x: r}), g({y: 1, x: r})); \
         out.push(g(7), g({get x() { return 'getter'; }}), g(Object.create({x: 'proto'}))); out.join()",
    );
    assert!(r.starts_with("string 390,"), "{r}");
}

#[test]
fn churned_shapes_recompile_a_bounded_number_of_times() {
    // A constructor created again on every run gives its objects new
    // shapes each time; `f` reads and writes eight sites of them and two
    // of a literal whose shape never changes. A failed site turns off the
    // field operations of the sites that saw its shapes (design-jsir.md
    // §14.16), not one recompilation per site (which ran into
    // `MAX_RECOMPILES` and left the function unoptimized) and not every
    // named load of the code.
    let src = "function run(k) { function P(a) { this.a = a; this.b = a + 1; this.c = a + 2; this.d = 3; } \
           function f(ps, q) { var s = 0; for (var i = 0; i < ps.length; i++) { var p = ps[i]; \
             s += p.a + p.b * p.c - p.d + q.u; p.d = p.a + p.b + p.c + p.d; s += p.a * 2 + p.b + p.c + p.d + q.v; } return s; } \
           var ps = []; for (var i = 0; i < 8; i++) ps.push(new P(i + k)); return f(ps, {u: 1, v: 2}); } \
         var out = []; for (var r = 0; r < 40; r++) out.push(run(r)); out.join()";
    let (r, _) = check_jsir(src);
    assert!(r.starts_with("string "), "{r}");
    let (mut vm, jit) = vm(3, 20);
    let before = jit.opt_stats().1;
    assert_eq!(eval(&mut vm, src), r);
    let deopts = jit.opt_stats().1 - before;
    if crate::ir::deopt_mode().is_none() {
        assert!(deopts <= 3, "{deopts} deopts");
    }
}

#[test]
fn own_data_field_operations_accept_shapes_of_the_same_layout() {
    // Objects of a constructor created again on every run: new shapes
    // (new prototypes) with the same layout each time, so the own-data
    // loads and stores of `f` pass their layout checks without a deopt
    // (design-jsir.md §14.17). Then receivers that must not pass as they
    // did: a null-prototype object of the same layout (passes, same
    // slots), a dictionary-mode one, an Array with the same properties, a
    // different layout, a getter.
    let src = "function f(bs) { var s = 0; for (var i = 0; i < bs.length; i++) { var b = bs[i]; b.y = b.y + 1; s += b.x * b.y; } return s; } \
         function run(k) { function B(x) { this.x = x; this.y = 2; } B.prototype.m = function () { return this.x; }; \
           var bs = []; for (var i = 0; i < 10; i++) bs.push(new B(i + k)); return f(bs) + bs[3].m(); } \
         var out = []; for (var r = 0; r < 40; r++) out.push(run(r)); \
         var n = Object.create(null); n.x = 5; n.y = 1; \
         var d = {x: 1, y: 2, z: 3}; delete d.z; \
         var a = []; a.x = 7; a.y = 3; \
         var g = {get x() { return 100; }, y: 1}; \
         out.push(f([n]), f([d]), f([a]), f([{y: 4, x: 2}]), f([g]), f([n, d, a, g])); out.join()";
    let (r, _) = check_jsir(src);
    assert!(r.ends_with(",1347,10,3,28,10,200,354"), "{r}");
    // Only the runs, without prototype accesses (a fresh prototype's
    // method or a lazy `prototype` property do deopt): no deopt at all.
    let runs = "function f(bs) { var s = 0; for (var i = 0; i < bs.length; i++) { var b = bs[i]; b.y = b.y + 1; s += b.x * b.y; } return s; }          function run(k) { function B(x) { this.x = x; this.y = 2; }            var bs = new Array(10); for (var i = 0; i < 10; i++) bs[i] = new B(i + k); return f(bs); }          var out = []; for (var r = 0; r < 40; r++) out.push(run(r)); out.join()";
    let (mut vm, jit) = vm(3, 20);
    // Compact receivers are not taken by field operations yet.
    vm.set_compact(false);
    let before = jit.opt_stats().1;
    let warm = eval(&mut vm, runs);
    let deopts = jit.opt_stats().1 - before;
    if crate::ir::deopt_mode().is_none()
        && std::env::var("OXJS_IR_LAYOUT").map_or(true, |v| v != "0")
    {
        assert_eq!(deopts, 0, "{warm}");
    }
}

#[test]
fn field_operations_accept_receivers_the_sites_accept() {
    // Own data properties of Arrays (SunSpider 3d-cube's `Q.LastPx` on
    // `var Q = new Array()`), functions and arguments objects take the field
    // operations like ordinary objects (design-jsir.md §14.19): no deopt
    // over the runs. Then receivers of the same sites that must not pass
    // as they did: an ordinary object of another layout, a String wrapper
    // and a Proxy with the same property, an Array at a `length` site
    // warmed with ordinary objects, a frozen Array.
    let src = "function f(q, n) { for (var i = 0; i < n; i++) { q.LastPx = q.LastPx + i; q.Line[i % 3] = q.LastPx; } return q.LastPx + q.Line[1]; }          function len(o) { return o.length + o.x; }          function fn() {} fn.LastPx = 3; fn.Line = [0, 0, 0];          function args() { arguments.LastPx = 1; arguments.Line = [1, 1, 1]; return f(arguments, 5); }          var out = []; for (var r = 0; r < 30; r++) { var Q = new Array(); Q.LastPx = r; Q.Line = [0, 0, 0]; out.push(f(Q, 20), len({length: r, x: 1})); }          out.push(f(fn, 4), args(), len([1, 2, 3]), len({x: 2, length: 9}), len(new String('abc')));          var s = new String('ab'); s.LastPx = 2; s.Line = [5, 5, 5]; out.push(f(s, 3));          var p = new Proxy({LastPx: 4, Line: [1, 2, 3]}, {}); out.push(f(p, 3));          var z = new Array(); z.LastPx = 1; z.Line = [0, 0, 0]; Object.freeze(z);          try { out.push(f(z, 2)); } catch (e) { out.push('frozen'); }          out.push(f({Line: [1, 1, 1], LastPx: 2}, 3)); out.join()";
    let (r, _) = check_jsir(src);
    assert!(r.ends_with(",30,13,22,NaN,11,NaN,8,12,2,8"), "{r}");
    // The Array runs alone: no deopt.
    let runs = "function f(q, n) { for (var i = 0; i < n; i++) { q.LastPx = q.LastPx + i; q.Line[i % 3] = q.LastPx; } return q.LastPx + q.Line[1]; }          var out = []; for (var r = 0; r < 40; r++) { var Q = new Array(); Q.LastPx = r; Q.Line = [0, 0, 0]; out.push(f(Q, 20)); } out.join()";
    let (mut vm, jit) = vm(3, 20);
    let before = jit.opt_stats().1;
    let warm = eval(&mut vm, runs);
    let deopts = jit.opt_stats().1 - before;
    if crate::ir::deopt_mode().is_none() {
        assert_eq!(deopts, 0, "{warm}");
    }
}

#[test]
fn object_code_without_numbers_is_worth_compiling() {
    // Generic object code that unboxes nothing: opt1's rule refused it;
    // JSIR's (design-jsir.md §14.20) counts the field operations and the
    // shape checks the facts pass removes, so the function is compiled
    // (also above opt1's 500-instruction limit, up to 2 200).
    let src = "function Node(a, b) { this.a = a; this.b = b; this.next = null; }          function f(n) { var s = ''; while (n !== null) { s = n.a; n.a = n.b; n.b = s; n = n.next; } return s; }          var h = null; for (var i = 0; i < 5; i++) { var x = new Node('a' + i, 'b'); x.next = h; h = x; }          var out = []; for (var r = 0; r < 60; r++) out.push(f(h)); out.length + out[59]";
    let (mut vm, jit) = vm(3, 20);
    let r = eval(&mut vm, src);
    assert_eq!(r, eval(&mut new_vm(), src));
    assert_eq!(r, "string 60b", "{r}");
    if std::env::var("OXJS_IR_USEFUL").is_err() {
        assert!(jit.jsir_stats().0 > 0, "JSIR compiled nothing: {r}");
    }
}

#[test]
fn loop_invariant_registers_stay_in_their_slots() {
    // A register the loop does not write is stored once on the way into
    // the loop (home-slot store elision), not before each bridge or dense
    // element access inside it; the values must still be in the frame at
    // the bridges, the deopts and the collections (GC stress), also when
    // the loop is entered through OSR and when an inner loop writes it.
    let r = check_jsir_gc_stress(
        "function f(a, n) { var o = {k: [1, 2, 3]}; var s = 0; \
           for (var i = 0; i < n; i++) { a[i % a.length] = i; s += a[(i + 1) % a.length]; \
             if (i % 5 == 0) s += String(o.k.length).length; if (i == n - 3) s += 0.5; } return s + o.k[1]; } \
         function h(a, n) { var o = a; var s = 0; for (var i = 0; i < n; i++) { for (var j = 0; j < 3; j++) { o = [j, i]; s += o[0]; } s += o.length + a[0]; } return s; } \
         var out = []; for (var r = 0; r < 12; r++) out.push(f([1, 2, 3, 4], 40 + r), h([7], 30)); out.join()",
    );
    assert!(!r.is_empty(), "{r}");
}

#[test]
fn named_loads_of_generic_code_do_not_deopt() {
    // Straight-line object code (admitted for its field operations, not
    // for a loop) reads its sites without a deopt on a miss
    // (design-jsir.md §14.22): the field operations on a hit, the site and
    // the bridge otherwise. After warming with one shape: other shapes,
    // other layouts, a prototype property, a getter, a missing property,
    // a primitive receiver and a dictionary at the same sites; a
    // prototype load whose receiver shadows it.
    let src = "function get(o, out) { out.a = o.name; out.b = o.kind; out.c = o.name; return out; } \
         function m(o) { return o.toString === Object.prototype.toString; } \
         var out = {a: 0, b: 0, c: 0}; var s = []; \
         for (var r = 0; r < 40; r++) { get({name: 'n' + r, kind: r}, out); s.push(out.a, out.b, m({r: r})); } \
         var odd = [{kind: 1, name: 'x'}, {z: 0, name: 'y', kind: 2}, Object.create({name: 'p', kind: 3}), \
           {get name() { return 'g'; }, kind: 4}, {kind: 5}, 7, (function () { var d = {name: 'd', kind: 6, q: 1}; delete d.q; return d; })()]; \
         for (var r = 0; r < 3; r++) for (var i = 0; i < odd.length; i++) { get(odd[i], out); s.push(out.a, out.b, out.c, m(odd[i])); } \
         s.push(m({toString: 1}), m(Object.create(null))); s.join()";
    crate::opt::SOFT_OVERRIDE.with(|m| m.set(Some(crate::opt::SoftMode::Func)));
    let (r, _) = check_jsir(src);
    assert!(r.starts_with("string n0,0,true,"), "{r}");
    let (mut vm, jit) = vm(3, 20);
    let before = jit.opt_stats().1;
    assert_eq!(eval(&mut vm, src), r);
    let deopts = jit.opt_stats().1 - before;
    if crate::ir::deopt_mode().is_none() && std::env::var("OXJS_IR_USEFUL").is_err() {
        assert!(jit.jsir_stats().0 > 0, "JSIR compiled nothing: {r}");
        // One deopt is allowed: the script's own loop (compiled through OSR)
        // meets the odd objects; `get` and `m` have none.
        assert!(deopts <= 1, "{deopts} deopts: {r}");
    }
}

// ------------------------------------------------- stage (e): ranges, bounds

/// Runs `src` warm (synchronously) with stage (e) on; returns the result
/// (checked against the interpreter and the other modes by
/// [`check_jsir`]), the deopts of the warm run and its stage (e) totals
/// (views hoisted, checks hoisted, overflow checks and bounds checks
/// removed, dense views, Array lengths and `CheckPacked`s hoisted).
fn warm_deopts(src: &str) -> (String, u64, [usize; 7]) {
    let (r, _) = check_jsir(src);
    // A baseline threshold of at least 4: code compiled sooner is never
    // watched, and without feedback element accesses are not typed.
    let (mut vm, jit) = vm(10, 20);
    let before = jit.opt_stats().1;
    let t0 = crate::ir::passes::bounds::totals();
    assert_eq!(eval(&mut vm, src), r, "warm:\n{src}");
    let t1 = crate::ir::passes::bounds::totals();
    let totals = std::array::from_fn(|i| t1[i] - t0[i]);
    (r, jit.opt_stats().1 - before, totals)
}

/// Whether deopt counts mean anything (no forced exits, stage (e) on).
fn counted() -> bool {
    crate::ir::deopt_mode().is_none() && crate::ir::ranges() && crate::ir::passes::enabled("ranges")
}

#[test]
fn typed_loops_with_hoisted_views_and_bounds() {
    // Counting up and down, `<` / `<=` / `>` / `>=`, int32 and double
    // induction variables, constant and invariant offsets, a second
    // induction variable, stores, an empty loop and empty arrays: the
    // views and bounds checks move to the preheaders and nothing deopts.
    let (r, deopts, totals) = warm_deopts(
        "function up(a, n, base) { var s = 0; for (var i = 0; i < n; i++) s += a[base + i]; return s; } \
         function le(a, n) { var s = 0; for (var i = 1; i <= n; i++) s += a[i - 1] * a[i]; return s; } \
         function down(a, n) { var s = 0; for (var j = n - 1; j >= 0; j--) s = s * 0.5 + a[j]; return s; } \
         function gt(a, n) { var s = 0; for (var j = n; j > 0; j--) s += a[j - 1]; return s; } \
         function two(a, b, n, off) { var k = off; for (var i = 0; i < n; i++) { b[k] = a[i] + 1; b[k + 1] = a[i] - 1; k += 2; } return b[off] + b[k - 1]; } \
         function fl(a, n, w) { var s = 0; var x = w * 2; for (var j = 0; j < w; j++) { s += a[x]; x++; } return s; } \
         var f64 = new Float64Array(64), i32 = new Int32Array(64), u8 = new Uint8Array(64), e = new Float64Array(0); \
         for (var k = 0; k < 64; k++) { f64[k] = k * 0.25; i32[k] = k * 1000003; u8[k] = k * 7; } \
         var out = []; \
         for (var k = 0; k < 60; k++) { \
           out[0] = up(f64, 20, k % 40); out[1] = up(i32, 32, 3); out[2] = le(u8, 63); out[3] = down(f64, 64); \
           out[4] = gt(i32, 64); out[5] = two(f64, new Float64Array(70), 30, 5); out[6] = fl(f64, 0, 20); \
           out[7] = up(e, 0, 0); out[8] = down(e, 0); out[9] = gt(u8, 0); out[10] = fl(u8, 0, 0); } \
         out.join()",
    );
    assert!(r.starts_with("string "), "{r}");
    if counted() {
        assert_eq!(deopts, 0, "{r}");
        // Every function's view and check leave its loop (`two`: both
        // arrays, three accesses).
        assert!(totals[0] >= 7 && totals[1] >= 8, "{totals:?}");
    }
}

#[test]
fn hoisted_bounds_check_fails_once_and_is_not_hoisted_again() {
    // The loop leaves before it reads past the end, but its test allows
    // more iterations than the array has elements: the hoisted check fails
    // (where the access's own check never would), the function deopts
    // once, and the next compilation keeps the check in the loop.
    let (r, deopts, totals) = warm_deopts(
        "function f(a, n, stop) { var s = 0; for (var i = 0; i < n; i++) { if (i >= stop) break; s += a[i]; } return s; } \
         var ta = new Float64Array(16); for (var k = 0; k < 16; k++) ta[k] = k + 0.5; \
         var r = 0; for (var k = 0; k < 1500; k++) r += f(ta, 16, 8); \
         for (var k = 0; k < 1500; k++) r += f(ta, 100, 12); r",
    );
    if counted() {
        assert_eq!(deopts, 1, "{r} {totals:?}");
        // The first compilation hoisted the check, the second did not.
        assert_eq!(totals[1], 1, "{totals:?}");
    }
}

#[test]
fn typed_accesses_out_of_bounds_and_odd_indexes() {
    // Reads past either end, fractional and negative indexes, -0, NaN
    // bounds, a bound that is not an int32, a double counter too large to
    // count (another one goes on): the hoisted checks fail and the loops
    // deopt (once each), with the interpreter's results.
    let (_, _, totals) = warm_deopts(
        "function past(a, n) { var s = 0; for (var i = 0; i < n; i++) s += a[i + 1]; return s; } \
         function neg(a, n) { var s = 0; for (var j = n; j >= -2; j--) s += a[j] | 0; return s; } \
         function frac(a, n, b) { var s = 0; for (var i = 0; i < n; i++) s += a[i + b] === undefined ? 1 : 2; return s; } \
         function z(a, n) { var s = 0; for (var i = -0; i < n; i++) s += a[i * 1]; return s; } \
         function big(a, n) { var s = 0; for (var i = 0; i < n; i++) { if (i > 5) break; s += a[i]; } return s; } \
         function huge(a, p0) { var s = 0, q = 0; for (var p = p0; p < p0 + 4; p++) { if (q > 30) break; s += a[q]; q++; } return s; } \
         var ta = new Int16Array(8), fa = new Float64Array(8).fill(1); for (var k = 0; k < 8; k++) ta[k] = k * 300 - 1000; \
         var out = []; \
         for (var k = 0; k < 50; k++) { out[0] = past(ta, 7); out[1] = neg(ta, 7); out[2] = frac(ta, 7, 1); out[3] = z(ta, 8); out[4] = big(ta, 8); out[5] = huge(fa, k & 3); } \
         out.push(past(ta, 8), neg(ta, 9), frac(ta, 7, 0.5), frac(ta, 7, -0), frac(ta, 7, NaN), big(ta, 1e10), big(ta, NaN), big(ta, Infinity), z(ta, 8.5), huge(fa, 2 ** 53), huge(fa, -(2 ** 53) - 2)); \
         out.join()",
    );
    if counted() {
        assert!(totals[0] > 0 && totals[1] > 0, "{totals:?}");
    }
}

#[test]
fn typed_views_after_detach_resize_and_kind_changes() {
    // A loop that calls a function keeps its views in the loop (the call
    // may detach the buffer: the reads after it see a detached array); a
    // buffer detached or shrunk between calls fails the hoisted view; a
    // length-tracking view never passes it; another element kind at the
    // same access is read as that kind.
    let (_, _, totals) = warm_deopts(
        "function sum(a, n, g) { var s = 0; for (var i = 0; i < n; i++) { s += a[i] | 0; if (i == 3) g(a); } return s; } \
         function plain(a, n) { var s = 0; for (var i = 0; i < n; i++) s += a[i]; return s; } \
         function fill(a, n, v) { for (var i = 0; i < n; i++) a[i] = v + i; return a[n - 1]; } \
         var out = []; var nop = function () {}; var det = function (a) { a.buffer.transfer(); }; \
         var b1 = new Float64Array(8); for (var k = 0; k < 40; k++) { out[0] = sum(b1, 8, nop); out[1] = plain(b1, 8); out[2] = fill(b1, 8, k); } \
         out.push(sum(new Float64Array(8).fill(2), 8, det)); \
         var b2 = new Float64Array(8).fill(3); b2.buffer.transfer(); out.push(plain(b2, 8), plain(b2, 0)); \
         var rb = new ArrayBuffer(64, { maxByteLength: 128 }); var fixed = new Float64Array(rb, 0, 8); var track = new Float64Array(rb); \
         fill(fixed, 8, 1); out.push(plain(fixed, 8), plain(track, 8)); rb.resize(32); out.push(plain(fixed, 8), plain(fixed, 4), plain(track, 4), fill(track, 4, 9)); \
         rb.resize(128); out.push(plain(track, 16), fill(fixed, 8, 5)); \
         var i8 = new Int8Array(8).fill(-3), u32 = new Uint32Array(8).fill(4000000000); out.push(plain(i8, 8), plain(u32, 8), fill(u32, 8, -1), fill(new Uint8ClampedArray(8), 8, 250)); \
         var dv = new Float32Array(new Float64Array(8).fill(1.5).buffer, 8, 4); out.push(plain(dv, 4), fill(dv, 4, 0.1)); \
         out.join()",
    );
    if counted() {
        assert!(totals[0] > 0 && totals[1] > 0, "{totals:?}");
    }
}

#[test]
fn int32_overflow_checks_removed_only_when_proved() {
    // Counters under int32 bounds lose their overflow checks; counters
    // that can reach the limit, products that may be -0 or overflow, and
    // `>>>` results keep theirs (or need none), with the interpreter's
    // results at the limits.
    check_jsir(
        "function cnt(n) { var s = 0; for (var i = 0; i < n; i++) s = (s + i) | 0; return s; } \
         function top(x) { var c = 0; for (var i = x; i <= 2147483647; i++) { c++; if (c > 20) break; } return c + ':' + i; } \
         function bot(x) { var c = 0; for (var i = x; i >= -2147483648; i--) { c++; if (c > 20) break; } return c + ':' + i; } \
         function mul(a, n) { var s = []; for (var i = -3; i < n; i++) s.push(1 / (i * a), (i & 7) * (i & 3), (i | 0) * 46341); return s.join(); } \
         function sh(x, n) { var s = 0; for (var i = 0; i < n; i++) { var u = (x + i) >>> 1; var v = (x - i) >>> 0; s = (s + (u >> 3) + (v & 15)) | 0; } return s + ':' + ((x >>> 0) + 1); } \
         function dec(n) { var s = 0; for (var j = n; j >= 0; j--) s = (s + j * 3) | 0; return s; } \
         function rem(n) { var s = 0; for (var i = 0; i < n; i++) s = (s + (i % 7) - 3) | 0; return s; } \
         var out = []; \
         for (var k = 0; k < 40; k++) { out[0] = cnt(100); out[1] = top(2147483640 - k); out[2] = bot(-2147483640 + k); out[3] = mul(0, 4); \
           out[4] = sh(-5, 10); out[5] = dec(50); out[6] = rem(30); } \
         out.push(top(2147483647), bot(-2147483648), mul(-1, 3), mul(46341, 2), sh(2147483647, 4), sh(-2147483648, 4), cnt(65536 * 2), dec(-1)); \
         out.join('|')",
    );
}

// ------------------------------------------- stage (e), part 2: dense arrays

/// Whether dense accesses deopt on misses (`OXJS_IR_DENSE`).
fn dense_counted() -> bool {
    counted() && crate::ir::analysis::dense_deopts()
}

#[test]
fn dense_loops_with_hoisted_views_lengths_and_bounds() {
    // Loops over Arrays whose accesses never miss: the views and lengths
    // leave the loops, `i < a.length` proves the accesses in bounds (a
    // packed check), other tests hoist the check, a dense loop with a
    // typed-array access no longer runs JavaScript (its view leaves too),
    // tagged stores take the write barrier, and nothing deopts.
    let (r, deopts, totals) = warm_deopts(
        "function sum(a) { var s = 0; for (var i = 0; i < a.length; i++) s += a[i]; return s; } \
         function scale(a, n, f) { for (var i = 0; i < n; i++) a[i] = a[i] * f; return a[0] + a[n - 1]; } \
         function down(a) { var s = 0; for (var j = a.length - 1; j >= 0; j--) s = s * 0.5 + a[j]; return s; } \
         function mix(a, t, n) { var s = 0; for (var i = 0; i < n; i++) s += a[i] * t[i]; return s; } \
         function copy(a, b) { for (var i = 0; i < a.length; i++) b[i] = a[i]; return b[b.length - 1]; } \
         function obj(o, n) { var s = 0; for (var i = 0; i < n; i++) s += o[i]; return s; } \
         function step2(a) { var s = 0; for (var i = 0; i < a.length; i += 2) s += a[i] + a[i + 1]; return s; } \
         function inner(m) { var s = 0; for (var i = 0; i < m.length; i++) { var row = m[i]; for (var j = 0; j < row.length; j++) s += row[j] * (i + 1); } return s; } \
         var a = [], t = new Float64Array(32), o = {}, objs = [], m = []; \
         for (var k = 0; k < 32; k++) { a.push(k * 0.5); t[k] = k; o[k] = k + 1; objs.push({ v: k }); } \
         for (var k = 0; k < 4; k++) m.push([k, k + 1, k + 2]); \
         var out = []; \
         for (var k = 0; k < 60; k++) { \
           out[0] = sum(a); out[1] = scale(a.slice(), 32, 1.5); out[2] = down(a); out[3] = mix(a, t, 32); \
           var b = objs.map(function () { return 0; }); out[4] = copy(objs, b).v; out[5] = obj(o, 32); \
           out[6] = step2(a); out[7] = inner(m); out[8] = sum([]); out[9] = down([]); } \
         out.join()",
    );
    assert!(r.starts_with("string "), "{r}");
    if dense_counted() {
        assert_eq!(deopts, 0, "{r} {totals:?}");
        // Views of every loop's arrays, `a.length` in sum, down, copy,
        // step2 and inner, packed checks with them; the typed view of mix.
        // (`down` reads `a.length` before its loop; `inner`'s outer loop
        // does not keep `m` invariant: the inner loop's entry reloads it.)
        assert!(
            totals[4] >= 8 && totals[5] >= 4 && totals[6] >= 4,
            "{totals:?}"
        );
        assert!(totals[0] >= 1, "{totals:?}");
        // Hoisted for every loop but step2's (its test steps by 2).
        assert!(totals[1] >= 7, "{totals:?}");
    }
}

#[test]
fn dense_misses_deopt_and_then_take_the_bridge() {
    // Holes, reads past the end, other receivers (a typed array, an
    // ordinary object for a store, a string, a sparse array, a frozen
    // array), an indexed getter on Array.prototype seen through a hole:
    // the first miss deopts, the next compilation bridges them, and the
    // results are the interpreter's.
    let (r, deopts, _) = warm_deopts(
        "function sum(a, n) { var s = 0; for (var i = 0; i < n; i++) { var x = a[i]; s += (x === undefined ? 100 : x); } return s; } \
         function fill(a, n, v) { for (var i = 0; i < n; i++) a[i] = v + i; return a; } \
         var a = [1, 2, 3, 4, 5, 6, 7, 8], out = []; \
         for (var k = 0; k < 40; k++) { out[0] = sum(a, 8); out[1] = fill([0, 0, 0, 0], 4, k).join(':'); } \
         out.push(sum([1, , 3], 3), sum(a, 12), sum(new Float64Array(4).fill(2), 4), sum({ 0: 5, 1: 6 }, 2), sum('abc', 3)); \
         var sp = []; sp[100000] = 1; out.push(sum(sp, 3)); \
         var b = fill([0, 0, 0, 0], 4, 10); out.push(b.join(':')); fill(b, 6, 1); out.push(b.join(':')); \
         var f = Object.freeze([1, 2, 3]); try { fill(f, 3, 7); } catch (e) { out.push('frozen'); } out.push(f.join(':')); \
         var ne = Object.preventExtensions([1, 2, 3]); fill(ne, 3, 7); out.push(ne.join(':')); \
         var oo = { 0: 1, 1: 2 }; fill(oo, 2, 9); out.push(oo[0] + ':' + oo[1]); \
         Object.defineProperty(Array.prototype, 1, { get: function () { return 42; }, set: function (v) { out.push('set' + v); }, configurable: true }); \
         out.push(sum([1, , 3], 3)); fill([0, , 0], 3, 5); \
         for (var k = 0; k < 40; k++) { out[2] = sum(a, 8); out[3] = sum([7, , 7], 3); } \
         out.join()",
    );
    assert!(r.contains("set6"), "{r}");
    if dense_counted() {
        // Each function: a failed hoisted check at most, then its dense
        // deopt; after that the bridge.
        assert!(deopts <= 4, "{deopts} deopts: {r}");
    }
}

#[test]
fn dense_lengths_that_change_inside_loops() {
    // `push`, `pop`, appends, `length` stores and callees that shrink the
    // array inside the loop: the views stay in the loop (or the bridge
    // takes the access) and every access sees the current elements; an
    // Array with trailing holes fails the packed check once.
    let (r, _, totals) = warm_deopts(
        "function pushes(a, n) { var s = 0; for (var i = 0; i < n; i++) { a.push(i * 2); s += a[i]; } return s + ':' + a.length; } \
         function pops(a) { var s = 0; while (a.length > 0) { s += a[a.length - 1]; a.pop(); } return s; } \
         function trunc(a) { var s = 0; for (var i = 0; i < a.length; i++) { s += a[i]; if (i == 3) a.length = 5; } return s; } \
         function grow(a, n) { for (var i = 0; i < n; i++) a[a.length] = i; return a.length; } \
         function cb(a, g) { var s = 0; for (var i = 0; i < a.length; i++) { s += a[i]; g(a); } return s; } \
         function holes(a) { var s = 0; for (var i = 0; i < a.length; i++) s = (s + (a[i] | 0)) | 0; return s; } \
         function swap(a, n) { var s = 0; for (var i = 0; i < n; i++) { s += a[i]; if (i == 2) a = [9, 9, 9, 9, 9, 9, 9, 9]; } return s; } \
         var out = []; var shift = function (a) { a.shift(); }, nop = function () {}; \
         for (var k = 0; k < 40; k++) { \
           out[0] = pushes([1, 2, 3], 10); out[1] = pops([1, 2, 3, 4, 5]); out[2] = trunc([1, 2, 3, 4, 5, 6, 7, 8]); \
           out[3] = grow([], 10); out[4] = cb([1, 2, 3, 4], nop); out[5] = holes([1, 2, 3, 4]); out[6] = swap([1, 2, 3, 4, 5, 6, 7, 8], 8); } \
         var h = [1, 2, 3, 4]; h.length = 8; \
         out.push(cb([1, 2, 3, 4, 5, 6], shift), holes(h), holes([1, , 3, , 5]), trunc([1, 2, 3]), swap([1, 2, 3], 3)); \
         for (var k = 0; k < 40; k++) out[7] = holes(h); \
         out.join()",
    );
    assert!(r.starts_with("string "), "{r}");
    if dense_counted() {
        assert!(totals[4] > 0 && totals[5] > 0, "{totals:?}");
    }
}

#[test]
fn compound_keyed_assignment_on_nullish_throws() {
    // `a[i] op= x` checks its base (`RequireObjectCoercible`) without a
    // bridge: a deopt when `undefined` or `null` reaches the hot loop, and
    // the VM's TypeError with its message. `inc` is inlined into `run`.
    let (r, _) = check_jsir(
        "function f(a, n) { for (var i = 0; i < n; i++) { a[i & 7] += i; a[i & 7] |= 1; } return a[3]; } \
         function inc(o, k) { o[k] += 1; return o[k]; } \
         function run(o, n) { var s = 0; for (var i = 0; i < n; i++) s += inc(o, 'x'); return s; } \
         var out = []; \
         for (var k = 0; k < 40; k++) out.push(f([0, 0, 0, 0, 0, 0, 0, 0], 50), run({x: 1}, 20)); \
         for (var b of [null, undefined, null]) { \
           try { f(b, 50); } catch (e) { out.push(e.constructor.name + ': ' + e.message); } \
           try { run(b, 20); } catch (e) { out.push(e.constructor.name + ': ' + e.message); } } \
         for (var k = 0; k < 40; k++) out.push(f([1, 2, 3, 4, 5, 6, 7, 8], 20)); \
         out.join()",
    );
    assert!(
        r.contains("TypeError: Cannot destructure 'undefined' or 'null'"),
        "{r}"
    );
}

#[test]
fn instanceof_of_plain_functions_and_the_rest() {
    // `instanceof` of a plain function reads its `prototype` by shape
    // (`Vm::instance_of_cached`), in the interpreter and from compiled
    // code. After the site got hot: an own `@@hasInstance`, a new
    // `prototype`, a changed prototype chain, a function whose
    // [[Prototype]] changed, bound functions, proxies on either side,
    // primitives and the TypeErrors all take the general path. The
    // expected text is spelled out (the interpreter uses the cache too).
    let (r, _) = check_jsir(
        "function A() {} function B() {} B.prototype = Object.create(A.prototype); \
         function t(x, F) { var n = 0; for (var i = 0; i < 4; i++) if (x instanceof F) n++; return n; } \
         function e(x, F) { try { return t(x, F); } catch (err) { return err.constructor.name + ':' + err.message; } } \
         var a = new A(), b = new B(), out = []; \
         for (var k = 0; k < 40; k++) out[0] = '' + t(a, A) + t(b, A) + t(a, B) + t(b, B) + t(1, A) + t(null, A); \
         var c = new A(); Object.setPrototypeOf(c, B.prototype); out.push(t(c, B)); \
         var BA = A.bind(null); out.push(t(b, BA), t(a, BA)); \
         out.push(t(b, new Proxy(A, {})), t({}, new Proxy(A, {}))); \
         var pl = Object.create(new Proxy(Object.create(A.prototype), {})); out.push(t(pl, A)); \
         var tr = new Proxy({}, { getPrototypeOf: function () { return A.prototype; } }); out.push(t(tr, A), t(tr, B)); \
         function C() {} var c1 = new C(); for (var k = 0; k < 40; k++) t(c1, C); \
         Object.defineProperty(C, Symbol.hasInstance, { value: function (v) { return v === 7; } }); out.push(t(7, C), t(c1, C)); \
         function D() {} var d1 = new D(); for (var k = 0; k < 40; k++) t(d1, D); \
         D.prototype = {}; out.push(t(d1, D), t(new D(), D)); \
         function E() {} var e1 = new E(); for (var k = 0; k < 40; k++) t(e1, E); \
         var hp = {}; hp[Symbol.hasInstance] = function () { return true; }; Object.setPrototypeOf(E, hp); out.push(t(1, E)); \
         function G() {} for (var k = 0; k < 40; k++) t(new G(), G); \
         G.prototype = 5; out.push(e(new G(), G), e({}, G), e(1, G)); \
         out.push(e(a, {}), e(a, 3), e(a, Math.max)); \
         var fp = Object.getOwnPropertyDescriptor(Function.prototype, Symbol.hasInstance); \
         out.push(fp.writable + ',' + fp.configurable); \
         out.push(t([], Array), t([], Object), t(a, Function), t(A, Function)); \
         out.join()",
    );
    assert_eq!(
        r,
        "string 440400,4,4,4,4,0,4,4,0,4,0,0,4,4,TypeError:Function has non-object prototype in instanceof check,TypeError:Function has non-object prototype in instanceof check,0,TypeError:Right-hand side of 'instanceof' is not callable,TypeError:Right-hand side of 'instanceof' is not an object,TypeError:Function has non-object prototype in instanceof check,false,false,4,4,0,4"
    );
}

#[test]
fn math_built_ins_by_identity() {
    // `Math` built-ins called through other names (call-site feedback)
    // and `Math.pow` run inline, bit for bit as the built-ins; a replaced
    // `Math.sin` and an aliased function swapped for another (built-in or
    // not) fail the identity check.
    check_jsir(
        "function f(n) { var sin = Math.sin, pw = Math.pow, s = 0; \
             for (var i = 0; i < n; i++) s += sin(i * 0.37) + pw(1.0001 + i, 0.5 + i % 3) + Math.pow(2 / 3, i - 1) + Math.pow(i, -0.5); \
             return s; } \
         function g(h, n) { var s = 0; for (var i = 0; i < n; i++) s += h(i * 0.25); return s; } \
         function p(x, y) { return Math.pow(x, y); } \
         var out = []; \
         for (var k = 0; k < 30; k++) out.push(f(k), g(Math.sin, k), p(1.5, k - 9)); \
         out.push(g(Math.cos, 9), g(Math.sqrt, 9), g(function (x) { return x * 2; }, 9), g(Math.sin, 9)); \
         out.push(p(NaN, 0), p(1, Infinity), p(-0, -3), p(-8, 1 / 3), p(2, 1023), p(10, -5), p(-2, 0.5), p(0.1, 3)); \
         Math.sin = function (x) { return -x; }; out.push(f(10)); \
         Math.pow = Math.max; out.push(f(10), p(3, 4)); \
         out.join()",
    );
}

// -------------------------------- numeric clean-up: folding, numbering, charges

/// Runs `src` warm (synchronously) with the numeric clean-up on; returns
/// the result (checked against the interpreter and the other modes by
/// [`check_jsir`]) and the pass's totals of the warm run (folded, numbered,
/// element loads numbered, charges merged, frame stores removed).
fn warm_gvn(src: &str) -> (String, [usize; 5]) {
    let (r, _) = check_jsir(src);
    let (mut vm, _jit) = vm(10, 20);
    let t0 = crate::ir::passes::gvn::totals();
    assert_eq!(eval(&mut vm, src), r, "warm:\n{src}");
    let t1 = crate::ir::passes::gvn::totals();
    (r, std::array::from_fn(|i| t1[i] - t0[i]))
}

/// Whether the numeric clean-up runs (and its totals mean anything).
fn gvn_counted() -> bool {
    crate::ir::deopt_mode().is_none()
        && crate::ir::passes::gvn::enabled()
        && crate::ir::passes::enabled("gvn")
}

#[test]
fn unboxes_of_boxes_folded_and_deopts_after_folding() {
    // `am3`'s shape: temporaries the plan keeps tagged hold numbers boxed
    // and unboxed again, the same element and conversions twice. Then the
    // elements turn into a string, a fraction, a hole and an object whose
    // `valueOf` counts its calls: the remaining checks deopt with the folded
    // values in the frame, and the interpreter finishes with the same
    // results and the same number of `valueOf` calls.
    let (r, t) = warm_gvn(
        "function f(a, w, n) { var s = 0, c = 0; \
           for (var i = 0; i < n; i++) { var l = a[i] & 0x3fff; var h = a[i] >> 14; var m = h * l + (l >> 2); \
             l = l * 3 + ((m & 0x3fff) << 2) + w[i] + c; c = (l >> 8) + (m >> 4) + h * 2; w[i] = l & 0xfffffff; s += c; } \
           return s; } \
         var a = [], w = []; for (var k = 0; k < 16; k++) { a.push(k * 12345 % 100000); w.push(k * 7); } \
         var r = 0; for (var k = 0; k < 300; k++) r = (r + f(a, w, 16)) % 1e9; \
         var out = [r]; var calls = 0; \
         var b = a.slice(); b[3] = '77'; out.push(f(b, w.slice(), 16)); \
         b = a.slice(); b[5] = 0.5; out.push(f(b, w.slice(), 16)); \
         b = a.slice(); delete b[7]; out.push(f(b, w.slice(), 16)); \
         b = a.slice(); b[9] = { valueOf() { calls++; return 123456; } }; out.push(f(b, w.slice(), 16), calls); \
         var v = w.slice(); v[2] = { valueOf() { calls++; return -5; } }; out.push(f(a, v, 16), calls); \
         out.join()",
    );
    assert!(r.starts_with("string "), "{r}");
    if gvn_counted() {
        assert!(t[0] + t[1] >= 2 && t[2] >= 1 && t[3] >= 1, "{t:?}");
        if crate::ir::passes::gvn::frame_stores_enabled() {
            assert!(t[4] >= 1, "{t:?}");
        }
    }
}

#[test]
fn value_numbering_stops_at_stores_calls_and_accessors() {
    // The same element read before and after a store into it, a call that
    // changes it, a setter and a getter that change it, and a proxy whose
    // `get` counts: the second reads must see the new values (element
    // loads are numbered only between operations that write nothing).
    let (r, _) = warm_gvn(
        "function st(a, i) { var x = a[i] * 2; a[i] = x + 1; var y = a[i] * 2; return x + y; } \
         function cl(a, i, fn) { var x = a[i] + 1; fn(a, i); var y = a[i] + 1; return x * 10 + y; } \
         function ac(a, i, o) { var x = a[i] - 1; o.p = 5; var y = a[i] - 1; var z = o.q; var w = a[i] - 1; return x + ',' + y + ',' + w + ',' + z; } \
         function px(a, i, q) { var x = a[i] + q.v; var y = a[i] + q.v; return x + ':' + y; } \
         function nop() {} function bump(a, i) { a[i] += 100; } \
         var a = [1, 2, 3, 4, 5, 6, 7, 8]; var plain = { p: 0, q: 1 }; var out = []; \
         for (var k = 0; k < 400; k++) { st(a, k & 7); cl(a, k & 7, nop); ac(a, k & 7, plain); px(a, k & 7, { v: 1 }); a[k & 7] = k & 15; } \
         out.push(st(a, 2), cl(a, 3, bump), cl(a, 3, nop)); \
         var arr = a; var acc = { q: 0, set p(v) { arr[4] = v * 1000; }, get q() { arr[4] += 7; return arr[4]; } }; \
         out.push(ac(a, 4, acc), ac(a, 4, plain)); \
         var gets = 0; var pr = new Proxy({ v: 1 }, { get(t, k) { gets++; arr[6] += 10; return 1; } }); \
         out.push(px(a, 6, pr), gets, a.join('/')); \
         out.join()",
    );
    assert!(r.starts_with("string "), "{r}");
}

#[test]
fn int32_counter_overflow_with_numbered_steps() {
    // An int32 counter and the same `i + 1` twice (numbered once) up to and
    // past 2^31 - 1: the checked step and the checked add overflow there and
    // deopt, and the loop finishes with doubles as in the interpreter.
    let (r, t) = warm_gvn(
        "function f(a, start, n) { var s = 0; for (var i = start | 0; i < n; i++) { s += a[(i + 1) & 7] + a[(i + 1) & 3] + (i + 1) % 5; } return s + ':' + i; } \
         function g(start, n) { var s = 0; for (var i = start | 0; i < n; i++) { var j = i + 1, k = i + 1; s = (s + j * 3 - k * 2) % 1000003; } return s + ':' + i; } \
         var a = [1, 2, 3, 4, 5, 6, 7, 8]; var out = []; \
         for (var k = 0; k < 300; k++) { out[0] = f(a, k, k + 40); out[1] = g(k, k + 40); } \
         out.push(f(a, 2147483640, 2147483650), g(2147483630, 2147483660), f(a, -2147483648, -2147483640), g(2147483647, 2147483649)); \
         out.join()",
    );
    assert!(r.contains(":2147483650"), "{r}");
    if gvn_counted() {
        assert!(t[1] >= 1, "{t:?}");
    }
}

#[test]
fn negative_zero_and_nan_through_numbering() {
    // Products, quotients and comparisons computed twice on -0, 0, NaN and
    // the infinities: numbered results keep -0 (an int32 product that
    // would be -0 deopts in both copies' place) and NaN compares false.
    let (r, _) = warm_gvn(
        "function f(a, b) { var x = a * b, y = a * b; var p = 1 / x, q = 1 / (a * b); \
           var c1 = (a - b) < 0, c2 = (a - b) < 0, c3 = !((a - b) >= 0); \
           return [Object.is(x, -0), Object.is(y, -0), p, q, c1, c2, c3, x !== x, y !== y, Math.sqrt(x) === Math.sqrt(y)].join(); } \
         function g(a, b) { var x = a | 0, y = b | 0; var m = x * y; var n = x * y; return 1 / m + ':' + 1 / n + ':' + (x * y + 0); } \
         function h(a) { var u = +a, v = +a; return [Object.is(u, -0), Object.is(v, -0), u === v, 1 / u, 1 / v].join(); } \
         var out = []; for (var k = 0; k < 300; k++) { out[0] = f(k, 3); out[1] = g(k, 5); out[2] = h(k + 0.5); } \
         var vals = [0, -0, 1, -1, NaN, Infinity, -Infinity, 0.5]; \
         for (var x of vals) for (var y of vals) out.push(f(x, y)); \
         out.push(g(0, -1), g(-3, 0), g(0, 0), h(-0), h(NaN), h(0), h('-0'), h(-Infinity)); \
         out.join('|')",
    );
    assert!(r.contains("true,true,-Infinity,-Infinity"), "{r}");
    assert!(r.contains("-Infinity:-Infinity:0"), "{r}");
}

#[test]
fn loop_with_value_of_side_effects() {
    // Speculated numbers that become objects with a counting `valueOf`
    // mid-run: the checks of the same value that were numbered into one
    // deopt once, and the interpreter makes every call the source makes.
    let (r, _) = warm_gvn(
        "var calls = 0; var o = { valueOf() { calls++; return 3; } }; \
         function f(x, y, n) { var s = 0; for (var i = 0; i < n; i++) { s += x * 2; s += x * 2; s += (x | 0) + (x | 0) + y[i & 3] * y[i & 3]; } return s; } \
         var y = [1, 2, 3, 4]; var out = []; \
         for (var k = 0; k < 300; k++) out[0] = f(k + 0.5, y, 20); \
         out.push(f(o, y, 5), calls); \
         var z = [1, o, 3, o]; out.push(f(1.5, z, 6), calls, f(o, z, 3), calls); \
         out.join()",
    );
    assert!(r.starts_with("string "), "{r}");
}

#[test]
fn deopts_after_removed_frame_stores_see_the_right_accumulator() {
    // navier-stokes' `lin_solve` shape: the array goes through the
    // accumulator before each element read and is written over by the
    // element (those stores are removed); then elements turn into strings,
    // holes, objects with `valueOf` and getters at each read in turn, and
    // every deopt resumes with the accumulator and registers the
    // interpreter has there.
    let (r, t) = warm_gvn(
        "var W = 6; \
         function lin(x, x0, a, c) { var inv = 1 / c; for (var j = 1; j <= 4; j++) { var cur = j * W, last = (j - 1) * W, next = (j + 1) * W; \
             var lx = x[cur]; ++cur; for (var i = 1; i < W - 1; i++) lx = x[cur] = (x0[cur] + a * (lx + x[++cur] + x[++last] + x[++next])) * inv; } \
           return x.reduce(function (p, q) { return p + (typeof q === 'number' ? q : 0); }, 0); } \
         function mk() { var x = []; for (var k = 0; k < 36; k++) x.push(k * 0.5); return x; } \
         var out = []; for (var k = 0; k < 300; k++) out[0] = lin(mk(), mk(), 0.25, 2); \
         var calls = 0; \
         for (var at of [7, 8, 13, 14, 19, 20]) { \
           var x = mk(), x0 = mk(); x[at] = '3'; out.push(lin(x, x0, 0.25, 2)); \
           x = mk(); x0 = mk(); x0[at] = { valueOf() { calls++; return 2; } }; out.push(lin(x, x0, 0.25, 2), calls); \
           x = mk(); x0 = mk(); delete x[at + 1]; out.push(lin(x, x0, 0.25, 2)); \
           x = mk(); x0 = mk(); Object.defineProperty(x, at, { get() { calls++; return 1; }, set(v) { calls += 2; } }); out.push(lin(x, x0, 0.25, 2), calls); } \
         out.join()",
    );
    assert!(r.starts_with("string "), "{r}");
    if gvn_counted() && crate::ir::passes::gvn::frame_stores_enabled() {
        assert!(t[4] >= 2, "{t:?}");
    }
}

// ------------------------------------ the budget at back edges and the entry

#[test]
fn budget_at_back_edges_still_stops_loops_and_counts_straight_code() {
    // An endless loop whose work is all in conditional arms still uses up
    // the budget on every iteration (the back edge charges at least the
    // header) and stops at the step limit, cold and warm.
    let endless = "function f(n) { var s = 0, t = 0.5; for (var i = 0; i < n; i++) { if (i & 1) { s = (s + i * 3) | 0; } else { t = t * 1.5 - i; } } return s + ':' + t; } \
                   for (var k = 0; k < 50; k++) f(100); f(Infinity)";
    for (threshold, opt) in [(0, 0), (3, 20)] {
        let (mut vm, jit) = vm(threshold, opt);
        vm.steps_left = 3_000_000;
        assert_eq!(
            eval(&mut vm, endless),
            format!("halt {:?}", oxide_js_vm::Halt::StepLimit),
            "threshold {threshold}, opt {opt}"
        );
        assert!(jit.jsir_stats().0 > 0, "{:?}", jit.jsir_stats());
    }
    // A loop without branches in its body is charged exactly: about the
    // interpreter's count (the interpreter's last partial quantum aside;
    // the bodies of inlined calls are not charged, with or without the
    // pass, so there are none here).
    let src = "function sum(n) { var s = 0; for (var i = 0; i < n; i++) { s = (s * 3 + 1 + i) % 1000003; } return s; } \
               var r = 0; for (var k = 0; k < 40; k++) r = sum(500); r";
    let count = |vm: &mut oxide_js_vm::Vm| {
        vm.steps_left = 50_000_000;
        let r = eval(vm, src);
        (r, 50_000_000 - vm.steps_left)
    };
    let (want, interp) = count(&mut new_vm());
    let (mut vm, jit) = vm(3, 20);
    let (got, steps) = count(&mut vm);
    assert_eq!(got, want);
    assert!(jit.jsir_stats().0 > 0);
    if crate::ir::passes::budget::enabled() && crate::ir::passes::enabled("budget") {
        assert!(
            steps * 10 >= interp * 9 && steps * 10 <= interp * 11,
            "interpreter {interp} steps, JSIR {steps}"
        );
    }
}

/// Frame stores that only deopt states read are moved into those states
/// (`gvn::frame_stores_live`): leaving at such a check, in a loop, after
/// the accumulator or a register was last written only there, resumes the
/// interpreter with the right values.
#[test]
fn frame_stores_moved_into_deopt_states() {
    // `a[i]` goes through the accumulator into the unbox check; the last
    // element is not a Number, so the check fails late in a warm loop.
    let src = "function f(a, b) { var s = 0, t = 0; for (var i = 0; i < a.length; i++) { var x = a[i]; s = s + (x & 0xff) * 3; t = (t + b[i] + s) | 0; } return s + ':' + t; } \
               var a = [], b = []; for (var k = 0; k < 64; k++) { a.push(k * 7); b.push(k); } \
               var r = ''; for (var n = 0; n < 30; n++) r = f(a, b); \
               a[50] = 'x'; b[60] = {}; r + '/' + f(a, b) + '/' + f(a, b)";
    let (got, _) = check_jsir(src);
    assert!(got.contains('/'), "{got}");
}

/// Counters (registers stored back after `Inc` / `Dec`) that take a value
/// of no known type are speculated to be int32 (`analysis::counters`):
/// right for int arguments, a deopt and a Float64 recompilation for a
/// fractional or out-of-range one, and the overflow of the counter itself.
#[test]
fn counters_speculated_int32() {
    let src = "function f(a, i, n) { var s = 0; while (--n >= 0) { s += a[i++] | 0; } return s + ':' + i + ':' + n; } \
               function g(x, n) { var c = 0; for (var k = 0; k < n; k++) { x++; c++; } return x + ':' + c; } \
               function h(x, n) { for (var k = 0; k < n; k++) x--; return 1 / x; } \
               var a = []; for (var k = 0; k < 100; k++) a.push(k); \
               var r = ''; for (var m = 0; m < 30; m++) r = f(a, 3, 50) + '|' + g(m, 20) + '|' + h(m + 5, 3); \
               r + '/' + f(a, 2.5, 10) + '/' + f(a, 0, 3) + '/' + g(0.25, 5) + '/' + g(2147483640, 20) \
                 + '/' + g(1 / 0, 2) + '/' + f(a, '1', 3) + '/' + g(2147483647, 3) + '/' + f(a, 1, 2) \
                 + '/' + h(1, 1) + '/' + h(-0, 0)";
    let (got, _) = check_jsir(src);
    assert!(
        got.contains("2147483660:20") && got.ends_with("-Infinity"),
        "{got}"
    );
}

/// The step budget counts about the same for the same work in every tier
/// (the interpreter charges what a short activation ran when it returns,
/// compiled code what its runs ran): callbacks, getters and short calls
/// from native code, where the interpreter used to charge one step per
/// activation.
#[test]
fn steps_comparable_across_tiers() {
    let src = "var o = { get x() { return this._x + 1; }, _x: 1 }; \
               function cb(v, i) { return (v * 3 + i) & 255; } \
               function cmp(a, b) { return a - b; } \
               var r = 0; for (var k = 0; k < 200; k++) { \
                 var a = [5, 3, 9, 1, 7, 2, 8, 6, 4, 0]; \
                 r += a.map(cb).reduce(function (s, v) { return s + v; }, 0); \
                 a.sort(cmp); a.forEach(function (v) { r += v & o.x; }); \
               } r";
    let count = |vm: &mut oxide_js_vm::Vm| {
        vm.steps_left = 500_000_000;
        let r = eval(vm, src);
        (r, 500_000_000 - vm.steps_left)
    };
    let (want, interp) = count(&mut new_vm());
    let mut base = new_vm();
    let bj = Rc::new(Jit::new().expect("JIT supported on this host"));
    bj.set_opt(None);
    base.set_jit(Some(bj as Rc<dyn JitBackend>), 0);
    let (got, baseline) = count(&mut base);
    assert_eq!(got, want);
    let (mut vm, _jit) = vm(3, 20);
    let (got, opt) = count(&mut vm);
    assert_eq!(got, want);
    eprintln!("steps: interpreter {interp}, baseline {baseline}, optimized {opt}");
    for (name, n) in [("baseline", baseline), ("optimized", opt)] {
        assert!(
            n * 2 >= interp && n <= interp * 2,
            "interpreter {interp} steps, {name} {n}"
        );
    }
}

#[test]
fn arguments_that_are_not_numbers_keep_their_registers_boxed() {
    // `s` is compared with a Number, so its register looks numeric to the
    // analysis, but every call passes a string (or leaves it out): the
    // arguments of the call that asks for optimized code say so, and the
    // code is compiled without a Number guard on it instead of failing
    // that guard at its first run and being compiled again.
    if !crate::opt::arg_hints() {
        return;
    }
    for call in ["f(10, 'abc')", "f(10)"] {
        let src = format!(
            "function f(n, s) {{ var t = n * 2; if (s < 5) t += 1; return t; }} \
             var r = 0; for (var k = 0; k < 3000; k++) r += {call}; r"
        );
        let expected = eval(&mut new_vm(), &src);
        // Thresholds high enough for the interpreter to record what the
        // comparison saw: only the register's guard is left to fail.
        let (mut vm, jit) = vm(100, 400);
        let before = jit.opt_stats().1;
        assert_eq!(eval(&mut vm, &src), expected);
        assert!(jit.jsir_stats().0 > 0, "JSIR compiled nothing");
        if crate::ir::deopt_mode().is_none() {
            assert_eq!(jit.opt_stats().1 - before, 0, "deopts with {call}");
        }
    }
}

#[test]
fn larger_functions_need_more_heat_for_the_optimizing_tier() {
    use crate::DEFAULT_OPT_THRESHOLD as T;
    use crate::opt::size_threshold;
    assert_eq!(size_threshold(T, 9, 10), T);
    assert_eq!(size_threshold(T, 19, 10), T);
    assert_eq!(size_threshold(T, 20, 10), 2 * T);
    assert_eq!(size_threshold(T, 400, 10), 40 * T);
    // One threshold for every size, thresholds of tests, forced
    // compilation.
    assert_eq!(size_threshold(T, 400, 0), T);
    assert_eq!(size_threshold(T - 1, 400, 10), T - 1);
    assert_eq!(size_threshold(0, 400, 10), 0);

    // A function of some sixty instructions of which a call runs a few.
    let src = "function f(k, a) {
                 if (k === 1) { return a + 1; }
                 if (k === 2) { return a + 2; }
                 if (k === 3) { return a + 3; }
                 if (k === 4) { return a + 4; }
                 if (k === 5) { return a + 5; }
                 if (k === 6) { return a + 6; }
                 if (k === 7) { return a + 7; }
                 if (k === 8) { return a + 8; }
                 return a;
               }
               function run(n) { for (var i = 0; i < n; i++) { f(1, i); } return 0; }";
    let compiled = |step: usize, calls: u32| {
        let mut vm = new_vm();
        let jit = Rc::new(Jit::new().expect("JIT supported on this host"));
        jit.set_opt(Some(T));
        jit.set_opt_size_step(step);
        jit.set_background(false);
        vm.set_jit(Some(jit.clone() as Rc<dyn JitBackend>), 2);
        eval(&mut vm, src);
        eval(&mut vm, "run(5)");
        let before = jit.opt_stats().0;
        eval(&mut vm, &format!("run({calls})"));
        jit.opt_stats().0 - before
    };
    let all = compiled(0, 3000);
    assert!(all >= 2, "{all}");
    let fewer = compiled(10, 3000);
    assert!(fewer < all, "{fewer} < {all}");
    assert!(compiled(10, 30_000) >= all);
}
