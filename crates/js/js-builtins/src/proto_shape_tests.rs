//! Prototype shapes over many realms in one VM (the JetStream browser run:
//! one fresh realm per subtest, `docs/design-js-perf-plan.md` "W0
//! result"), and the memory guard on emptied prototype shapes. A realm's
//! prototype objects must not leave thousands of emptied prototype shapes
//! behind when it dies, the guard must never send a later realm's objects
//! to dictionary mode for that, and prototype churn must stay bounded.

use oxide_js_vm::vm::HostHooks;
use oxide_js_vm::{Value, Vm};

fn new_vm() -> Vm {
    Vm::new(HostHooks {
        init_realm: crate::init_realm,
        print: None,
    })
}

/// Runs `src` in the VM's first realm as an embedder task.
fn eval(vm: &mut Vm, src: &str) -> String {
    vm.realm = 0;
    let v = vm
        .eval_script_in(src, 0)
        .unwrap_or_else(|e| panic!("{src}: {e:?}"));
    let s = vm.to_string(&v).unwrap().to_rust_string();
    vm.truncate_roots(0);
    s
}

/// Whether the object global `name` of the first realm is in dictionary
/// mode.
fn is_dict(vm: &mut Vm, name: &str) -> bool {
    let g = vm.realms[0].global;
    let Ok(Value::Object(o)) = vm.get_prop(g, name) else {
        panic!("no object {name}");
    };
    vm.truncate_roots(0);
    vm.obj(o).props.is_dict()
}

const SCRIPT: &str = "class P { constructor(x) { this.x = x; this.y = 1; } m() { return this.x; } }
     class Q extends P { n() { return this.y; } }
     var s = 0;
     for (var i = 0; i < 50; i++) { var q = new Q(i); s += q.m() + q.n(); }
     var o = Object.create({ a: 1 }); o.b = 2;
     JSON.stringify([s, o.a, o.b, [1, 2].map((v) => v + 1)]);";

/// 40 realms created, used and dropped next to a kept one: each leaves a
/// few hundred emptied prototype shapes (873 before realm setup was built
/// in batches), and the memory guard, even with a low limit, does not
/// count them (they died with their realm).
#[test]
fn dead_realms_leave_few_prototype_shapes() {
    let mut vm = new_vm();
    vm.create_realm();
    vm.truncate_roots(0);
    vm.shapes.set_guard_limits(1000, 4000);
    let (live0, _) = vm.shapes.proto_shape_counts();
    let mut rows = Vec::new();
    for _ in 0..40 {
        let r = vm.create_realm();
        vm.truncate_roots(0);
        vm.realm = r;
        let v = vm.eval_script_in(SCRIPT, r).unwrap();
        let s = vm.to_string(&v).unwrap().to_rust_string();
        assert_eq!(s, "[1275,1,2,[2,3]]");
        vm.truncate_roots(0);
        vm.realm = 0;
        vm.detach_realm(r);
        vm.collect_garbage();
        assert!(!vm.is_realm_alive(r));
        let (_, dead) = vm.shapes.proto_shape_counts();
        rows.push((dead, vm.shapes.len()));
    }
    let (dead, n) = rows[39];
    let (dead10, n10) = rows[9];
    let dead_per = (dead - dead10) / 30;
    let shapes_per = (n - n10) / 30;
    eprintln!(
        "first realm: {live0} live prototype shapes; per dropped realm: {dead_per} emptied \
         prototype shapes, {shapes_per} new shapes; guard: {} counted, {} dictionaries",
        vm.shapes.guard_dead(),
        vm.shapes.guard_dicts()
    );
    assert!(
        dead_per < 400,
        "{dead_per} emptied prototype shapes per realm"
    );
    assert!(
        dead > 4000,
        "the test should pass the guard's limits ({dead})"
    );
    assert_eq!(
        vm.shapes.guard_dicts(),
        0,
        "objects sent to dictionary mode by the guard"
    );
    assert_eq!(
        vm.shapes.churn_dicts(),
        0,
        "objects sent to dictionary mode by the churn guard"
    );
    // The kept realm still works.
    assert_eq!(eval(&mut vm, "[1, 2, 3].map((x) => x * 2).join()"), "2,4,6");
}

/// `Object.create(fresh)` in a loop (the case the guard is for): once the
/// guard is up, the young prototypes get no shapes and the shape table
/// stays bounded; a prototype that survives a collection still gets one.
#[test]
fn prototype_churn_keeps_the_shape_table_bounded() {
    let mut vm = new_vm();
    vm.create_realm();
    vm.truncate_roots(0);
    vm.shapes.set_guard_limits(2000, 8000);
    eval(
        &mut vm,
        "var sum = 0;
         function churn(n) {
           for (var i = 0; i < n; i++) {
             var p = { m: i };
             var x = Object.create(p);
             x.a = 1;
             sum += x.m + x.a;
           }
           return sum;
         }",
    );
    let before = vm.shapes.len();
    let chunks = 40;
    for _ in 0..chunks {
        eval(&mut vm, "churn(1000)");
        vm.collect_garbage();
    }
    // 40 000 iterations, two prototype shapes each without the guard.
    let grown = vm.shapes.len() - before;
    let (_, dead) = vm.shapes.proto_shape_counts();
    eprintln!(
        "{grown} shapes for {} iterations; {dead} emptied, guard: {} counted, {} dictionaries",
        chunks * 1000,
        vm.shapes.guard_dead(),
        vm.shapes.guard_dicts()
    );
    assert!(grown < 10_000, "{grown} new shapes");
    assert!(
        vm.shapes.guard_dicts() > 30_000,
        "{} dictionaries",
        vm.shapes.guard_dicts()
    );
    let expected: u64 = (0..chunks as u64)
        .map(|_| (0..1000u64).sum::<u64>() + 1000)
        .sum();
    assert_eq!(eval(&mut vm, "sum"), expected.to_string());
    // The guard is up. A young prototype gets no shape; an old one (it
    // survived a collection) does, so long-lived classes keep shaped
    // instances.
    eval(&mut vm, "class K { m() { return 7; } }; var k1 = new K();");
    assert!(is_dict(&mut vm, "k1"));
    vm.collect_garbage();
    eval(
        &mut vm,
        "var k2 = new K(); var k3 = Object.create(K.prototype);",
    );
    assert!(!is_dict(&mut vm, "k2"));
    assert!(!is_dict(&mut vm, "k3"));
    assert_eq!(eval(&mut vm, "k1.m() + k2.m() + k3.m()"), "21");
}

/// `Object.setPrototypeOf` to fresh prototypes: the churn guard counts
/// the live shapes made that way per layout, so rounds of churn whose
/// prototypes die never reach it.
#[test]
fn the_churn_guard_counts_live_shapes() {
    let mut vm = new_vm();
    vm.create_realm();
    vm.truncate_roots(0);
    for round in 0..4 {
        let s = eval(
            &mut vm,
            "var keep = [];
             for (var i = 0; i < 50; i++) {
               var c = { a: 1, b: 2 };
               Object.setPrototypeOf(c, { m: i });
               keep.push(c);
             }
             keep.reduce((s, c) => s + c.m + c.a, 0)",
        );
        assert_eq!(s, "1275");
        eval(&mut vm, "keep = null; 0");
        vm.collect_garbage();
        assert_eq!(vm.shapes.churn_dicts(), 0, "round {round}");
    }
    // Past the limit with live prototypes: dictionary mode.
    eval(
        &mut vm,
        "var keep = [];
         for (var i = 0; i < 100; i++) {
           var c = { a: 1, b: 2 };
           Object.setPrototypeOf(c, { m: i });
           keep.push(c);
         }",
    );
    assert!(vm.shapes.churn_dicts() > 0);
}
