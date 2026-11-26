//! Detached realms (`Vm::detach_realm`) stay alive exactly while something
//! reachable belongs to them, including cells that reach none of the
//! realm's prototypes, scopes or global object.

use oxide_js_vm::object::RealmId;
use oxide_js_vm::vm::HostHooks;
use oxide_js_vm::{PropertyKey, Value, Vm};

/// Runs `src` in `realm` as an embedder task: the temporary roots are
/// dropped afterwards (the result is only kept by the caller's use).
fn eval(vm: &mut Vm, realm: RealmId, src: &str) -> Value {
    vm.realm = realm;
    let v = match vm.eval_script_in(src, realm) {
        Ok(v) => v,
        Err(e) => panic!("{src}: {e:?}"),
    };
    vm.truncate_roots(0);
    v
}

/// Two realms; `src` runs in the second and its value is stored as
/// `kept` on the first realm's global; then the second is detached.
fn setup(src: &str) -> (Vm, RealmId, RealmId) {
    let mut vm = Vm::new(HostHooks {
        init_realm: crate::init_realm,
        print: None,
    });
    let a = vm.create_realm();
    let b = vm.create_realm();
    vm.truncate_roots(0);
    let v = eval(&mut vm, b, src);
    vm.root(&v);
    vm.realm = a;
    let global = vm.realms[a as usize].global;
    vm.set(global, PropertyKey::from("kept"), v, &Value::Object(global))
        .unwrap();
    vm.detach_realm(b);
    vm.truncate_roots(0);
    eval(&mut vm, a, "0");
    (vm, a, b)
}

fn check(src: &str, call: &str, expected: &str) {
    let (mut vm, a, b) = setup(src);
    for _ in 0..3 {
        vm.collect_garbage();
    }
    assert!(vm.is_realm_alive(b), "{src}: realm freed while referenced");
    vm.realm = a;
    let v = vm.eval_script_in(call, a).unwrap();
    let s = vm.to_string(&v).unwrap().to_rust_string();
    vm.truncate_roots(0);
    assert_eq!(s, expected, "{src}");
    vm.collect_garbage();
    assert!(vm.is_realm_alive(b));
    eval(&mut vm, a, "kept = undefined; 0");
    vm.collect_garbage();
    assert!(!vm.is_realm_alive(b), "{src}: unreachable realm kept");
    assert_eq!(vm.live_realm_count(), 1);
    // The surviving realm still works.
    let v = vm
        .eval_script_in("[1, 2, 3].map((x) => x * 2).join()", a)
        .unwrap();
    assert_eq!(vm.to_string(&v).unwrap().to_rust_string(), "2,4,6");
}

#[test]
fn a_built_in_with_a_null_prototype_keeps_its_realm() {
    check(
        "const f = Math.max; Object.setPrototypeOf(f, null); f",
        "String(Reflect.apply(kept, null, [3, 9, 4]))",
        "9",
    );
}

#[test]
fn a_bound_built_in_with_a_null_prototype_keeps_its_realm() {
    check(
        "const f = Function.prototype.bind.call(Math.min, null, 5); Object.setPrototypeOf(f, null); f",
        "String(Reflect.apply(kept, null, [7]))",
        "5",
    );
}

#[test]
fn a_closure_and_a_null_prototype_object_keep_their_realm() {
    check(
        "const o = Object.create(null); o.get = () => [1, 2, 3].map((x) => x + 1).join('-'); \
         Object.setPrototypeOf(o.get, null); o",
        "Reflect.apply(kept.get, null, [])",
        "2-3-4",
    );
}

#[test]
fn a_promise_reaction_keeps_its_realm() {
    let (mut vm, a, b) = setup(
        "let resolve; const p = new Promise((r) => { resolve = r; }); \
         const o = Object.create(null); o.resolve = resolve; \
         o.p = p.then((v) => [v, v].join('+')); o",
    );
    vm.collect_garbage();
    assert!(vm.is_realm_alive(b));
    eval(
        &mut vm,
        a,
        "kept.resolve('x'); kept.p.then((v) => { globalThis.out = v; }); 0",
    );
    vm.run_jobs().unwrap();
    let v = vm.eval_script_in("out", a).unwrap();
    assert_eq!(vm.to_string(&v).unwrap().to_rust_string(), "x+x");
}

#[test]
fn an_unreferenced_detached_realm_is_freed() {
    let (mut vm, _a, b) = setup("1");
    vm.collect_garbage();
    assert!(!vm.is_realm_alive(b));
}
