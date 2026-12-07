//! Safepoint polls: compiled loops and call chains without loops stop when
//! the VM's interrupt flag is set from another thread, and the step budget
//! still halts them.

use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use oxide_js_wasm::runtime::{Exit, ModuleRt, call_func, instantiate};

use super::guard::wat;

const SPIN: &str = r#"(module
  (memory 1)
  ;; 0: an endless loop touching memory
  (func (param i32) (result i32)
    (loop $l
      (i32.store (i32.const 8) (i32.add (i32.load (i32.const 8)) (i32.const 1)))
      (br $l))
    (i32.const 0))
  ;; 1: fib, recursive (no loop): ~2^n calls
  (func $fib (param i32) (result i32)
    (if (result i32) (i32.lt_u (local.get 0) (i32.const 2))
      (then (local.get 0))
      (else (i32.add (call $fib (i32.sub (local.get 0) (i32.const 1)))
                     (call $fib (i32.sub (local.get 0) (i32.const 2)))))))
  ;; 2: add
  (func (param i32 i32) (result i32) (i32.add (local.get 0) (local.get 1))))"#;

/// Runs function `f` with `args`; Ok(result) or the exit.
fn call(
    vm: &mut oxide_js_vm::Vm,
    inst: &Rc<oxide_js_wasm::runtime::InstanceRt>,
    f: u32,
    args: &[u64],
) -> Result<u64, Exit> {
    let fi = inst.func(vm, f);
    let mut s = args.to_vec();
    s.resize(2, 0);
    call_func(vm, &fi, &mut s).map(|()| s[0])
}

#[test]
fn compiled_code_stops_on_interrupt_and_step_limit() {
    let Some(backend) = super::super::backend() else {
        return;
    };
    let mut vm = super::guard::vm_with_backend();
    let mut m = ModuleRt::new(&wat(SPIN)).expect("valid");
    m.compile_with(&*backend);
    assert!(m.compiled_mask.iter().all(|&b| b));
    let inst = instantiate(&mut vm, &Rc::new(m), Vec::new()).expect("instance");
    let flag = vm.interrupt_handle();
    for (f, arg) in [(0, 0), (1, 60)] {
        let setter = {
            let flag = flag.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                flag.store(true, Ordering::Relaxed);
            })
        };
        let start = Instant::now();
        let r = call(&mut vm, &inst, f, &[arg]);
        setter.join().expect("setter");
        assert!(matches!(r, Err(Exit::Throw(_))), "function {f}: {r:?}");
        assert!(start.elapsed() < Duration::from_secs(20), "function {f}");
        flag.store(false, Ordering::Relaxed);
        assert_eq!(call(&mut vm, &inst, 2, &[40, 2]).ok(), Some(42));
    }
    // The step budget: charged one step per poll while it is set.
    for f in [0, 1] {
        vm.steps_left = 1_000_000;
        let r = call(&mut vm, &inst, f, &[60]);
        assert!(matches!(r, Err(Exit::Throw(_))), "function {f}: {r:?}");
        vm.steps_left = u64::MAX;
    }
    assert_eq!(call(&mut vm, &inst, 1, &[20]).ok(), Some(6765));
}
