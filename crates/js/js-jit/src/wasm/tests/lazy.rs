//! Lazy and background compilation (`wasm::lazy`): functions are compiled
//! when first called (directly, through a table, or from the runtime),
//! traps, guard-page faults and interrupts work in lazily installed code,
//! the background pool's results are installed, and several VMs share the
//! pool.

use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use oxide_js_vm::Vm;
use oxide_js_wasm::CompiledModule;
use oxide_js_wasm::runtime::{Exit, InstanceRt, ModuleRt, instantiate};

use super::super::{Mode, Shared, WasmJit};
use super::guard::{run, vm_with_backend, wat};

/// Compiles `m` lazily with `threads` background threads (0: functions are
/// only compiled when called).
fn compile(m: &mut ModuleRt, threads: usize) -> Rc<Shared> {
    let jit = WasmJit {
        mode: Mode::Lazy {
            threads,
            interpreted: 0,
        },
    };
    let s = jit.compile_shared(m).expect("compilable");
    m.compiled_mask = (0..m.code.len() as u32).map(|i| s.is_compiled(i)).collect();
    m.compiled = Some(s.clone());
    s
}

fn installed(s: &Shared) -> Vec<bool> {
    (0..s.code.entries.len())
        .map(|i| s.code.installed(i))
        .collect()
}

fn setup(src: &str, threads: usize) -> Option<(Vm, Rc<InstanceRt>, Rc<Shared>)> {
    super::super::backend()?;
    let mut vm = vm_with_backend();
    let mut m = ModuleRt::new(&wat(src)).expect("valid");
    let s = compile(&mut m, threads);
    let inst = instantiate(&mut vm, &Rc::new(m), Vec::new()).expect("instance");
    Some((vm, inst, s))
}

const CALLS: &str = r#"(module
  (memory 1)
  (type $ii (func (param i32) (result i32)))
  (table funcref (elem $double $square $trap $oob))
  ;; 0: calls 1 (which calls 2)
  (func (param i32) (result i32) (i32.add (call $mid (local.get 0)) (i32.const 1)))
  ;; 1
  (func $mid (param i32) (result i32) (i32.mul (call $double (local.get 0)) (i32.const 3)))
  ;; 2
  (func $double (param i32) (result i32) (i32.add (local.get 0) (local.get 0)))
  ;; 3
  (func $square (param i32) (result i32) (i32.mul (local.get 0) (local.get 0)))
  ;; 4: call_indirect through the table (index, argument)
  (func (param i32 i32) (result i32)
    (call_indirect (type $ii) (local.get 1) (local.get 0)))
  ;; 5
  (func $trap (param i32) (result i32) unreachable)
  ;; 6: out-of-bounds load (guarded memories: a fault)
  (func $oob (param i32) (result i32) (i32.load (local.get 0)))
  ;; 7: calls 6 directly
  (func (param i32) (result i32) (i32.add (call $oob (local.get 0)) (i32.const 1)))
  ;; 8: never called
  (func (result i32) (i32.const 8)))"#;

#[test]
fn first_call_compiles_the_call_chain() {
    let Some((mut vm, inst, s)) = setup(CALLS, 0) else {
        return;
    };
    assert!(
        installed(&s).iter().all(|&b| !b),
        "nothing compiled up front"
    );
    // (2 * 5) * 3 + 1
    assert_eq!(run(&mut vm, &inst, 0, &[5]), "1f");
    let i = installed(&s);
    assert!(i[0] && i[1] && i[2], "{i:?}");
    assert!(
        !i[3] && !i[8],
        "functions not called stay uncompiled: {i:?}"
    );
    // Now through direct calls between installed code.
    assert_eq!(run(&mut vm, &inst, 0, &[7]), "2b");
}

#[test]
fn call_indirect_to_uncompiled_functions() {
    let Some((mut vm, inst, s)) = setup(CALLS, 0) else {
        return;
    };
    assert_eq!(run(&mut vm, &inst, 4, &[1, 9]), "51");
    let i = installed(&s);
    assert!(i[4] && i[3] && !i[2], "{i:?}");
    assert_eq!(run(&mut vm, &inst, 4, &[0, 9]), "12");
    assert_eq!(run(&mut vm, &inst, 4, &[4, 9]), "trap UndefinedElement");
    assert_eq!(run(&mut vm, &inst, 4, &[2, 9]), "trap Unreachable");
    assert_eq!(run(&mut vm, &inst, 4, &[1, 3]), "9");
}

#[test]
fn traps_and_faults_in_lazily_compiled_code() {
    let _lock = super::guard::LOCK.lock();
    let Some((mut vm, inst, s)) = setup(CALLS, 0) else {
        return;
    };
    // Function 6 compiled when 7 first calls it (through the helper), then
    // called directly.
    for _ in 0..3 {
        assert_eq!(run(&mut vm, &inst, 7, &[65_533]), "trap MemoryOutOfBounds");
        assert_eq!(run(&mut vm, &inst, 7, &[0]), "1");
    }
    assert!(installed(&s)[6] && installed(&s)[7]);
    // Called from the runtime.
    assert_eq!(
        run(&mut vm, &inst, 6, &[u32::MAX as u64]),
        "trap MemoryOutOfBounds"
    );
    assert_eq!(run(&mut vm, &inst, 5, &[0]), "trap Unreachable");
    // And the module still works.
    assert_eq!(run(&mut vm, &inst, 0, &[1]), "7");
}

const SPIN: &str = r#"(module
  (memory 1)
  ;; 0: calls 1
  (func (param i32) (result i32) (call 1 (local.get 0)))
  ;; 1: an endless loop touching memory
  (func (param i32) (result i32)
    (loop $l
      (i32.store (i32.const 8) (i32.add (i32.load (i32.const 8)) (i32.const 1)))
      (br $l))
    (i32.const 0)))"#;

#[test]
fn interrupt_stops_a_loop_in_lazily_compiled_code() {
    let Some((mut vm, inst, s)) = setup(SPIN, 0) else {
        return;
    };
    let flag = vm.interrupt_handle();
    let setter = {
        let flag = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            flag.store(true, Ordering::Relaxed);
        })
    };
    let start = Instant::now();
    let fi = inst.func(&mut vm, 0);
    let mut slots = [0u64; 2];
    let r = oxide_js_wasm::runtime::call_func(&mut vm, &fi, &mut slots);
    setter.join().expect("setter");
    assert!(matches!(r, Err(Exit::Throw(_))), "{r:?}");
    assert!(start.elapsed() < Duration::from_secs(20));
    assert!(installed(&s)[1]);
}

/// A module of `n` small functions; function `i` returns `i * 3 + x`.
fn many(n: usize) -> String {
    let mut src = String::from("(module\n");
    for i in 0..n {
        src.push_str(&format!(
            "(func (export \"f{i}\") (param i32) (result i32) (i32.add (local.get 0) (i32.const {})))\n",
            i * 3
        ));
    }
    src.push_str(&format!(
        "(func (export \"all\") (param i32) (result i32) {} )\n",
        (0..n)
            .map(|i| format!("(call {i} (local.get 0))"))
            .chain((1..n).map(|_| "i32.add".to_string()))
            .collect::<Vec<_>>()
            .join(" ")
    ));
    src.push(')');
    src
}

#[test]
fn a_pool_that_rested_compiles_the_next_module() {
    use super::super::lazy::RESTS;
    use std::sync::atomic::Ordering;
    let n = 8;
    let start = Instant::now();
    for round in 0..2 {
        let Some((mut vm, inst, s)) = setup(&many(n), 2) else {
            return;
        };
        let job = &s.code.lazy.as_ref().expect("lazy").job;
        while job.finished() < n + 1 && start.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(job.finished(), n + 1);
        assert_eq!(run(&mut vm, &inst, 5, &[1]), "10");
        if round == 0 {
            // Without work, the threads give their buffers back.
            let rests = RESTS.load(Ordering::Relaxed);
            while RESTS.load(Ordering::Relaxed) == rests {
                assert!(start.elapsed() < Duration::from_secs(60));
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

#[test]
fn background_results_are_installed() {
    let n = 64;
    let Some((mut vm, inst, s)) = setup(&many(n), 2) else {
        return;
    };
    // Wait for the pool, then the first entry installs everything.
    let job = &s.code.lazy.as_ref().expect("lazy").job;
    let start = Instant::now();
    while job.finished() < n + 1 && start.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(run(&mut vm, &inst, 5, &[1]), "10");
    // Functions posted by the pool after the call are installed later.
    assert_eq!(run(&mut vm, &inst, 5, &[1]), "10");
    assert!(installed(&s).iter().all(|&b| b), "{:?}", installed(&s));
    let sum: u64 = (0..n as u64).map(|i| i * 3 + 2).sum();
    assert_eq!(run(&mut vm, &inst, n as u32, &[2]), format!("{sum:x}"));
}

#[test]
fn concurrent_modules_on_several_vms() {
    if super::super::backend().is_none() {
        return;
    }
    let src = many(200);
    let bytes = wat(&src);
    let threads: Vec<_> = (0..3)
        .map(|t| {
            let bytes = bytes.clone();
            std::thread::spawn(move || {
                let mut vm = vm_with_backend();
                let mut m = ModuleRt::new(&bytes).expect("valid");
                let _s = compile(&mut m, 3);
                let inst = instantiate(&mut vm, &Rc::new(m), Vec::new()).expect("instance");
                for i in (0..200u32).rev().step_by(7) {
                    let want = u64::from(i) * 3 + t;
                    assert_eq!(run(&mut vm, &inst, i, &[t]), format!("{want:x}"));
                }
                let sum: u64 = (0..200u64).map(|i| i * 3 + t).sum();
                assert_eq!(run(&mut vm, &inst, 200, &[t]), format!("{sum:x}"));
            })
        })
        .collect();
    for t in threads {
        t.join().expect("thread");
    }
}

#[test]
fn eager_mode_compiles_everything_up_front() {
    if super::super::backend().is_none() {
        return;
    }
    let mut m = ModuleRt::new(&wat(CALLS)).expect("valid");
    let s = WasmJit { mode: Mode::Eager }
        .compile_shared(&m)
        .expect("compiled");
    assert!(installed(&s).iter().all(|&b| b));
    m.compiled_mask = (0..m.code.len() as u32).map(|i| s.is_compiled(i)).collect();
    m.compiled = Some(s);
    let mut vm = vm_with_backend();
    let inst = instantiate(&mut vm, &Rc::new(m), Vec::new()).expect("instance");
    assert_eq!(run(&mut vm, &inst, 0, &[5]), "1f");
    assert_eq!(run(&mut vm, &inst, 4, &[1, 9]), "51");
}

/// Every value type through the lazy thunk (parameters and several
/// results), in a function compiled when its caller first calls it.
#[test]
fn values_of_every_type_through_the_lazy_thunk() {
    let src = r#"(module
      ;; 0: calls 1 and folds its results
      (func (param i32) (result i64)
        (local $a i32) (local $b i64) (local $c f64)
        (call 1 (f32.const 1.5) (f64.const 2.25) (i64.const 40)
                (i32x4.splat (local.get 0)) (local.get 0))
        (local.set $c) (local.set $b) (local.set $a)
        (i64.add (i64.add (i64.extend_i32_u (local.get $a)) (local.get $b))
                 (i64.trunc_f64_s (local.get $c))))
      ;; 1: (f32 f64 i64 v128 i32) -> (i32 i64 f64)
      (func (param f32 f64 i64 v128 i32) (result i32 i64 f64)
        (i32.add (i32x4.extract_lane 3 (local.get 3)) (local.get 4))
        (i64.add (local.get 2) (i64.const 2))
        (f64.add (f64.promote_f32 (local.get 0)) (local.get 1)))
      ;; 2: calls 3 (single f32 result)
      (func (param f32) (result f32) (call 3 (local.get 0)))
      ;; 3
      (func (param f32) (result f32) (f32.mul (local.get 0) (f32.const 2))))"#;
    let Some((mut vm, inst, s)) = setup(src, 0) else {
        return;
    };
    // (7 + 7) + (40 + 2) + trunc(1.5 + 2.25)
    assert_eq!(run(&mut vm, &inst, 0, &[7]), format!("{:x}", 14 + 42 + 3));
    assert_eq!(run(&mut vm, &inst, 0, &[1]), format!("{:x}", 2 + 42 + 3));
    assert_eq!(
        run(&mut vm, &inst, 2, &[u64::from(1.25f32.to_bits())]),
        format!("{:x}", 2.5f32.to_bits())
    );
    assert!(installed(&s).iter().all(|&b| b));
}

/// Functions without loops are interpreted for their first calls (and
/// requested from the pool); functions with loops compile on the first.
#[test]
fn loop_free_functions_are_interpreted_first() {
    if super::super::backend().is_none() {
        return;
    }
    let mut m = ModuleRt::new(&wat(SPIN_OR_NOT)).expect("valid");
    let s = WasmJit {
        mode: Mode::Lazy {
            threads: 0,
            interpreted: 2,
        },
    }
    .compile_shared(&m)
    .expect("compiled");
    m.compiled_mask = (0..m.code.len() as u32).map(|i| s.is_compiled(i)).collect();
    m.compiled = Some(s.clone());
    let mut vm = vm_with_backend();
    let inst = instantiate(&mut vm, &Rc::new(m), Vec::new()).expect("instance");
    assert_eq!(run(&mut vm, &inst, 1, &[10]), "37");
    assert!(installed(&s)[1], "a function with a loop compiles at once");
    for (k, want) in [(1, false), (2, false), (3, true)] {
        assert_eq!(run(&mut vm, &inst, 0, &[k]), format!("{:x}", k + 1));
        assert_eq!(installed(&s)[0], want, "call {k}");
    }
}

const SPIN_OR_NOT: &str = r#"(module
  ;; 0: no loop
  (func (param i32) (result i32) (i32.add (local.get 0) (i32.const 1)))
  ;; 1: sums 1..n
  (func (param i32) (result i32) (local $s i32)
    (block $done (loop $l
      (br_if $done (i32.eqz (local.get 0)))
      (local.set $s (i32.add (local.get $s) (local.get 0)))
      (local.set 0 (i32.sub (local.get 0) (i32.const 1)))
      (br $l)))
    (local.get $s)))"#;

/// With a pool, the VM thread compiles small functions as baseline code,
/// and the pool's optimized code replaces it.
#[test]
fn baseline_code_is_replaced_by_optimized_code() {
    // Large functions first keep the pool busy (it compiles the largest
    // first) while function 1 is called.
    let mut src = SPIN_OR_NOT[..SPIN_OR_NOT.len() - 1].to_string();
    for _ in 0..20 {
        src.push_str("(func (param i32) (result i32) (local.get 0)");
        src.push_str(&" local.get 0 i32.mul i32.const 3 i32.add".repeat(800));
        src.push_str(
            ")
",
        );
    }
    src.push(')');
    let Some((mut vm, inst, s)) = setup(&src, 1) else {
        return;
    };
    let job = s.code.lazy.as_ref().expect("lazy").job.clone();
    if !job.wants_baseline(1) {
        return; // OXJS_WASM_BASELINE=0
    }
    assert_eq!(run(&mut vm, &inst, 1, &[10]), "37");
    assert_eq!(
        s.code.lazy.as_ref().expect("lazy").stats.borrow().baseline,
        1,
        "compiled as baseline code"
    );
    let first = s.code.entries[1].get();
    assert!(!first.is_null());
    let start = Instant::now();
    while s.code.entries[1].get() == first && start.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(run(&mut vm, &inst, 1, &[10]), "37");
    }
    assert_ne!(s.code.entries[1].get(), first, "optimized code installed");
    assert_eq!(run(&mut vm, &inst, 1, &[100]), "13ba");
}
