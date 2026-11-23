//! Decodes and validates arbitrary bytes as a WebAssembly module (which
//! also compiles the function bodies to the interpreter's code). Must never
//! panic; invalid modules are fine. Valid modules are instantiated and
//! their exported functions without parameters run with a step budget.
#![no_main]

use std::rc::Rc;

use libfuzzer_sys::fuzz_target;
use oxide_js::Runtime;
use oxide_js_wasm::runtime::{ModuleRt, call_func, instantiate};

fuzz_target!(|data: &[u8]| {
    let Ok(m) = ModuleRt::new(data) else {
        return;
    };
    if !m.module.imports.is_empty() {
        return;
    }
    let m = Rc::new(m);
    let mut rt = Runtime::builder().jit(false).print(false).build();
    rt.set_step_limit(Some(200_000));
    rt.set_heap_limit(Some(1_000_000));
    let vm = rt.vm_mut();
    let Ok(inst) = instantiate(vm, &m, Vec::new()) else {
        return;
    };
    for e in m.module.exports.clone() {
        if e.kind != oxide_js_wasm::decode::ExternKind::Func {
            continue;
        }
        let f = inst.func(vm, e.index);
        if !f.ty.params.is_empty() {
            continue;
        }
        let mut slots = vec![0u64; f.ty.result_slots().max(1) as usize];
        let _ = call_func(vm, &f, &mut slots);
    }
});
