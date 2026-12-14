//! WeakRef and FinalizationRegistry against the collector: targets and
//! unregister tokens are weak in minor and full collections, held values
//! and callbacks strong, `[[KeptAlive]]` holds a target until the job
//! sequence ends, and cleanup callbacks run only from the cleanup task.

use oxide_js_vm::Vm;
use oxide_js_vm::vm::{CollectionKind, HostHooks};

fn vm() -> Vm {
    let mut vm = Vm::new(HostHooks {
        init_realm: crate::init_realm,
        print: None,
    });
    vm.create_realm();
    vm.truncate_roots(0);
    vm
}

/// Runs `src` as an embedder task: its result as a string; its temporary
/// roots are dropped, and so (with `end_job`) are the objects it kept
/// alive (`run_jobs` ends the job sequence).
fn run(vm: &mut Vm, src: &str, end_job: bool) -> String {
    let realm = vm.realm;
    let v = match vm.eval_script_in(src, realm) {
        Ok(v) => v,
        Err(e) => panic!("{src}: {e:?}"),
    };
    let s = vm.to_string(&v).unwrap().to_rust_string();
    vm.truncate_roots(0);
    if end_job {
        vm.run_jobs().unwrap();
    }
    s
}

fn task(vm: &mut Vm, src: &str) -> String {
    run(vm, src, true)
}

fn cleanups(vm: &mut Vm) -> usize {
    let mut n = 0;
    while vm.run_finalization_cleanup().unwrap() {
        vm.run_jobs().unwrap();
        vm.truncate_roots(0);
        n += 1;
    }
    n
}

#[test]
fn weakref_target_is_collected_after_the_job() {
    let mut vm = vm();
    task(
        &mut vm,
        "var wr; (function () { wr = new WeakRef({ x: 1 }); })(); 0",
    );
    // The job sequence that created it has ended: nothing keeps it.
    vm.collect_garbage();
    assert_eq!(task(&mut vm, "String(wr.deref())"), "undefined");
}

#[test]
fn kept_objects_live_until_the_job_sequence_ends() {
    let mut vm = vm();
    // Created and collected in the same job: kept.
    run(
        &mut vm,
        "var wr; (function () { wr = new WeakRef({ x: 1 }); })(); 0",
        false,
    );
    vm.collect_garbage();
    assert_eq!(run(&mut vm, "wr.deref().x", false), "1");
    // `deref` keeps it again for this job.
    vm.run_jobs().unwrap();
    run(&mut vm, "(function () { wr.deref(); })(); 0", false);
    vm.collect_garbage();
    assert_eq!(run(&mut vm, "typeof wr.deref()", false), "object");
    // Once the sequence ended, the next collection frees it.
    vm.run_jobs().unwrap();
    vm.collect_garbage();
    assert_eq!(task(&mut vm, "typeof wr.deref()"), "undefined");
}

#[test]
fn strongly_held_targets_stay() {
    let mut vm = vm();
    task(
        &mut vm,
        "var o = { x: 7 }, wr = new WeakRef(o), sym = new WeakRef(Symbol('s')); 0",
    );
    for _ in 0..3 {
        vm.collect_garbage();
        vm.collect_garbage_of(CollectionKind::Minor);
    }
    assert_eq!(
        task(&mut vm, "wr.deref().x + ':' + typeof sym.deref()"),
        "7:symbol"
    );
    task(&mut vm, "o = null; 0");
    vm.collect_garbage();
    assert_eq!(task(&mut vm, "String(wr.deref())"), "undefined");
}

#[test]
fn minor_collections_clear_young_targets() {
    let mut vm = vm();
    task(
        &mut vm,
        "var wr; (function () { wr = new WeakRef({ y: 2 }); })(); 0",
    );
    vm.collect_garbage_of(CollectionKind::Minor);
    assert_eq!(task(&mut vm, "String(wr.deref())"), "undefined");
    // An old WeakRef with an old target: a minor collection keeps both,
    // the next full one clears it.
    task(&mut vm, "var keep = { z: 3 }, old = new WeakRef(keep); 0");
    vm.collect_garbage_of(CollectionKind::Minor);
    task(&mut vm, "keep = null; 0");
    vm.collect_garbage_of(CollectionKind::Minor);
    assert_eq!(task(&mut vm, "typeof old.deref()"), "object");
    vm.run_jobs().unwrap();
    vm.collect_garbage();
    assert_eq!(task(&mut vm, "typeof old.deref()"), "undefined");
}

#[test]
fn cleanup_runs_from_its_task_with_the_held_values() {
    let mut vm = vm();
    task(
        &mut vm,
        "var log = [];
         var fr = new FinalizationRegistry(function (h) { log.push(h); });
         (function () {
           fr.register({}, 'a');
           fr.register({}, 'b');
           fr.register({}, 'c', globalThis);
           fr.register(globalThis, 'never');
         })();
         0",
    );
    vm.collect_garbage();
    // Queued, but not run by the collection or as a promise job.
    assert_eq!(vm.pending_finalization_cleanups(), 1);
    vm.run_jobs().unwrap();
    assert_eq!(task(&mut vm, "log.length"), "0");
    // A second collection does not queue the registry twice.
    vm.collect_garbage();
    assert_eq!(vm.pending_finalization_cleanups(), 1);
    assert_eq!(cleanups(&mut vm), 1);
    assert_eq!(task(&mut vm, "log.sort().join()"), "a,b,c");
    vm.collect_garbage();
    assert_eq!(cleanups(&mut vm), 0);
    // `unregister` of a collected target's token before the cleanup ran.
    task(
        &mut vm,
        "var token = {};
         (function () { fr.register({}, 'd', token); })();
         0",
    );
    vm.collect_garbage();
    assert_eq!(task(&mut vm, "fr.unregister(token)"), "true");
    assert_eq!(cleanups(&mut vm), 1);
    assert_eq!(task(&mut vm, "log.length"), "3");
}

#[test]
fn held_values_are_strong_and_tokens_weak() {
    let mut vm = vm();
    task(
        &mut vm,
        "var target = {}, heldRef, tokenRef;
         var fr = new FinalizationRegistry(function () {});
         (function () {
           var held = { h: 1 }, token = { t: 1 };
           heldRef = new WeakRef(held);
           tokenRef = new WeakRef(token);
           fr.register(target, held, token);
         })();
         0",
    );
    vm.collect_garbage();
    assert_eq!(
        task(
            &mut vm,
            "typeof heldRef.deref() + ':' + typeof tokenRef.deref()"
        ),
        "object:undefined"
    );
    assert_eq!(cleanups(&mut vm), 0);
}

#[test]
fn unreachable_registries_run_no_cleanup() {
    let mut vm = vm();
    task(
        &mut vm,
        "var called = false;
         (function () {
           var fr = new FinalizationRegistry(function () { called = true; });
           fr.register({}, 1);
         })();
         0",
    );
    vm.collect_garbage();
    assert_eq!(cleanups(&mut vm), 0);
    assert_eq!(task(&mut vm, "called"), "false");
}

#[test]
fn a_throwing_callback_leaves_the_rest_for_the_next_task() {
    let mut vm = vm();
    task(
        &mut vm,
        "var calls = 0;
         var fr = new FinalizationRegistry(function () { calls++; throw new Error('x'); });
         (function () { fr.register({}, 1); fr.register({}, 2); })();
         0",
    );
    vm.collect_garbage();
    assert!(vm.run_finalization_cleanup().is_err());
    vm.truncate_roots(0);
    assert_eq!(vm.pending_finalization_cleanups(), 1);
    assert!(vm.run_finalization_cleanup().is_err());
    vm.truncate_roots(0);
    assert_eq!(vm.pending_finalization_cleanups(), 0);
    assert_eq!(task(&mut vm, "calls"), "2");
}

/// Many weak references through small nurseries, with the collector's
/// verification on: no reachable cell is freed and no reference to a
/// freed cell remains.
#[test]
fn weak_references_under_gc_verification() {
    let mut vm = vm();
    vm.set_gc_verify(true);
    vm.set_gc_nursery(Some(500));
    let out = task(
        &mut vm,
        "var refs = [], keep = [], cleaned = 0;
         var fr = new FinalizationRegistry(function () { cleaned++; });
         for (var i = 0; i < 20000; i++) {
           var o = { i: i };
           refs.push(new WeakRef(o));
           fr.register(o, i, i % 3 ? o : undefined);
           if (i % 100 == 0) keep.push(o);
         }
         o = null;
         keep.length",
    );
    assert_eq!(out, "200");
    vm.collect_garbage();
    cleanups(&mut vm);
    vm.collect_garbage();
    cleanups(&mut vm);
    let out = task(
        &mut vm,
        "var live = 0;
         for (var r of refs) if (r.deref() !== undefined) live++;
         live + ':' + cleaned + ':' + keep.every(function (k) { return refs[k.i].deref() === k; })",
    );
    assert_eq!(out, "200:19800:true");
}
