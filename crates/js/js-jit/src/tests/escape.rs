//! JSIR stage (d), escape analysis (design-jsir.md §5.4, §14.31): the
//! receivers of inlined constructors that do not escape are replaced by
//! their fields, and built when compiled code leaves. Each script runs in
//! the interpreter, cold and warm; the warm run (baseline threshold 10, so
//! the code is watched and the constructors inlined) counts what was sunk
//! and materialized.

use std::rc::Rc;

use super::{eval, new_vm};
use crate::{Jit, JitBackend};

fn vm(threshold: u32, opt: u32) -> (oxide_js_vm::Vm, Rc<Jit>) {
    let mut vm = new_vm();
    let jit = Rc::new(Jit::new().expect("JIT supported on this host"));
    assert!(jit.enable_inline_objects(&vm));
    jit.set_opt(Some(opt));
    jit.set_background(opt % 2 == 1 && threshold > 0);
    vm.set_jit(Some(jit.clone() as Rc<dyn JitBackend>), threshold);
    if crate::ir::root_check() {
        vm.set_gc_stress(true);
    }
    (vm, jit)
}

/// What the warm run did.
#[derive(Debug)]
struct Warm {
    result: String,
    sunk: usize,
    arms: usize,
    materialized: u64,
    deopts: u64,
}

/// Runs `src` in the interpreter, cold, warm in the background and warm
/// synchronously (counted).
fn warm(src: &str) -> Warm {
    let expected = eval(&mut new_vm(), src);
    for (threshold, opt) in [(0, 0), (3, 21), (10, 21)] {
        let (mut vm, jit) = vm(threshold, opt);
        assert_eq!(
            eval(&mut vm, src),
            expected,
            "threshold {threshold}, opt {opt}:\n{src}"
        );
        assert_eq!(jit.jsir_stats().1, 0, "JSIR refused a function:\n{src}");
    }
    let (mut vm, jit) = vm(10, 20);
    let t0 = crate::ir::passes::escape::totals();
    let m0 = crate::rt::MATERIALIZED_HERE.with(std::cell::Cell::get);
    let d0 = jit.opt_stats().1;
    let result = eval(&mut vm, src);
    assert_eq!(result, expected, "warm:\n{src}");
    let t1 = crate::ir::passes::escape::totals();
    Warm {
        result,
        sunk: t1[0] - t0[0],
        arms: t1[1] - t0[1],
        materialized: crate::rt::MATERIALIZED_HERE.with(std::cell::Cell::get) - m0,
        deopts: jit.opt_stats().1 - d0,
    }
}

/// Whether the counts mean anything: the pass on, inlining of
/// constructors (stage (c)) on, no forced exits.
fn counted() -> bool {
    crate::ir::passes::escape::enabled()
        && crate::ir::deopt_mode().is_none()
        && crate::inline::stage_c()
}

const V: &str = "function V(x, y) { this.x = x; this.y = y; } ";

#[test]
fn temporaries_of_inlined_constructors_are_sunk() {
    // A receiver used for its fields only, in a function and inside a loop
    // of it, through an inlined method and compared by identity: no
    // allocation is left and no replaced slow path deopts.
    let w = warm(&format!(
        "{V} V.prototype.dot = function (o) {{ return this.x * o.x + this.y * o.y; }}; \
         function same(a, b) {{ return a === b; }} \
         function len(a, b) {{ var v = new V(a, b); return v.x * v.x + v.y * v.y; }} \
         function dot(a, b) {{ var v = new V(a, b), u = new V(b, a); return v.dot(u) + (same(v, v) ? 1 : 0) + (same(v, u) ? 10 : 0); }} \
         function loop(n) {{ var s = 0; for (var i = 0; i < n; i++) {{ var v = new V(i, 1); s += v.x - v.y; }} return s; }} \
         var s = 0; for (var i = 0; i < 300; i++) s += len(i, i + 1) + dot(i, 2) + loop(5); s"
    ));
    assert!(w.result.parse::<f64>().is_ok(), "{w:?}");
    if counted() {
        assert!(w.sunk >= 4, "{w:?}");
        assert_eq!(w.materialized, 0, "{w:?}");
        // `same` compiled on its own deopts once (`===` speculated on
        // Numbers); no slow path that was replaced deopts.
        assert!(w.deopts <= 1, "{w:?}");
    }
}

#[test]
fn sunk_receivers_are_built_when_code_deopts() {
    // A number check fails while sunk objects are live (in a register,
    // nested in another one): the exit builds them with their fields and
    // prototypes, and the interpreter goes on with them (a method of the
    // prototype, the fields).
    let w = warm(&format!(
        "{V} V.prototype.sum = function () {{ return this.x + this.y; }}; \
         function P(a, b) {{ this.p = new V(a, b); this.q = new V(b, a); }} \
         function f(a, b, k) {{ var v = new V(a, b); var p = new P(a, b); var t = k * 2; \
           return v.sum() * 1000 + t + p.p.x + p.q.sum() * 7; }} \
         var out = []; for (var i = 0; i < 300; i++) out.push(f(i, i + 1, i < 250 ? i : 'z' + i)); \
         out.slice(240, 260).join()"
    ));
    assert!(w.result.contains("NaN"), "{w:?}");
    if counted() {
        assert!(w.sunk >= 1, "{w:?}");
        assert!(w.materialized >= 1, "{w:?}");
    }
}

#[test]
fn deopt_inside_an_inlined_constructor_builds_its_receiver() {
    // The constructor's own check fails after one store: the construct
    // frame gets a receiver with that one property, and the interpreter
    // finishes the constructor.
    let w = warm(
        "function W(a) { this.a = a; this.b = a * 2; this.c = a + 1; } \
         function f(a) { var w = new W(a); return w.a + w.b * 1000 + w.c * 1000000; } \
         var out = []; for (var i = 0; i < 300; i++) out.push(f(i < 280 ? i : 'k' + i)); out.slice(275, 290).join()",
    );
    assert!(w.result.contains("k285NaN"), "{w:?}");
    if counted() {
        assert!(w.sunk >= 1, "{w:?}");
        assert!(w.materialized >= 1, "{w:?}");
    }
}

#[test]
fn objects_that_escape_are_allocated() {
    // Stored into an array, returned, passed to a call that is not
    // inlined, made reachable from itself, carried around a loop, compared
    // loosely with a number, stored in a global: all allocated, and the
    // results are the interpreter's.
    let w = warm(&format!(
        "{V} var keep = [], g; function C(a) {{ this.a = a; this.self = this; }} \
         function opaque(o) {{ try {{ return o.x; }} catch (e) {{ return 0; }} }} \
         function a1(i) {{ var v = new V(i, i); keep[i % 4] = v; return v.x; }} \
         function a2(i) {{ return new V(i, 2 * i); }} \
         function a3(i) {{ var v = new V(i, 1); return opaque(v) + v.y; }} \
         function a4(i) {{ var c = new C(i); return c.self.self.a; }} \
         function a5(n) {{ var v = new V(0, 0); for (var i = 0; i < n; i++) v = new V(v.x + 1, v.y + i); return v.x + v.y; }} \
         function eq(a, b) {{ return a == b; }} \
         function a6(i) {{ var v = new V(i, i); return eq(v, i) ? 1 : 2; }} \
         function a7(i) {{ var v = new V(i, 3); g = v; return v.y; }} \
         var s = 0; for (var i = 0; i < 300; i++) s += a1(i) + a2(i).y + a3(i) + a4(i) + a5(4) + a6(i) + a7(i); \
         s + ':' + keep[1].x + ':' + g.x"
    ));
    assert!(w.result.starts_with("string"), "{w:?}");
}

#[test]
fn identity_and_shape_checks_of_sunk_objects() {
    // Equality against itself, another sunk object, null and undefined,
    // `typeof`, truthiness, and a shape check (a property load) through
    // an inlined function: decided at compile time.
    let w = warm(&format!(
        "{V} function eq(a, b) {{ return a === b; }} function ne(a, b) {{ return a != b; }} \
         function truthy(o) {{ return o ? 1 : 0; }} function gx(o) {{ return o.x; }} \
         function f(i) {{ var v = new V(i, 1), u = new V(i, 1); \
           return (eq(v, v) ? 1 : 0) + (eq(v, u) ? 2 : 0) + (ne(v, null) ? 4 : 0) + (ne(v, void 0) ? 8 : 0) + truthy(v) * 16 + gx(u); }} \
         var s = 0; for (var i = 0; i < 300; i++) s += f(i); s"
    ));
    assert!(w.result.parse::<f64>().is_ok(), "{w:?}");
    if counted() {
        assert!(w.sunk >= 2, "{w:?}");
        assert_eq!(w.materialized, 0, "{w:?}");
    }
}

#[test]
fn constructors_with_prototypes_that_change() {
    // The constructor's `prototype` is replaced, a setter appears on the
    // prototype for a property the constructor adds, and two closures
    // share the constructor's code with different prototypes: the
    // compiled code checks the prototype and the chain, and deopts.
    let w = warm(
        "function mk() { return function Q(a) { this.a = a; this.b = a + 1; }; } \
         var Q1 = mk(), Q2 = mk(); Q2.prototype.tag = 2; \
         function f(Q, i) { var q = new Q(i); return q.a + q.b + (q.tag || 0); } \
         var s = 0, log = []; \
         for (var i = 0; i < 200; i++) s += f(Q1, i); \
         for (var i = 0; i < 50; i++) s += f(Q2, i); \
         Q1.prototype = { tag: 5 }; for (var i = 0; i < 50; i++) s += f(Q1, i); \
         Object.defineProperty(Q1.prototype, 'b', { set: function (v) { log.push(v); }, get: function () { return 100; } }); \
         for (var i = 0; i < 50; i++) s += f(Q1, i); \
         s + ':' + log.length",
    );
    assert!(w.result.contains(":50"), "{w:?}");
    let _ = w.arms;
}
