//! Tests of the compiled tier.

use std::rc::Rc;

use oxide_js_vm::Vm;
use oxide_js_vm::vm::HostHooks;
use oxide_js_wasm::runtime::{ModuleRt, call_func, instantiate};

pub(super) fn vm() -> Vm {
    let mut vm = Vm::new(HostHooks {
        init_realm: |vm, r| {
            oxide_js_builtins::init_realm(vm, r);
            oxide_js_wasm::install(vm);
        },
        print: None,
    });
    let r = vm.create_realm();
    vm.realm = r;
    vm
}

/// `(func (export "f") (param i32 i32) (result i32) local.get 0 local.get 1 i32.add)`
const ADD: &[u8] = &[
    0, 97, 115, 109, 1, 0, 0, 0, 1, 7, 1, 96, 2, 127, 127, 1, 127, 3, 2, 1, 0, 7, 5, 1, 1, 102, 0,
    0, 10, 9, 1, 7, 0, 32, 0, 32, 1, 106, 11,
];

#[test]
fn compiles_and_runs() {
    let Some(b) = super::backend() else {
        return;
    };
    let mut vm = vm();
    let mut m = ModuleRt::new(ADD).expect("valid");
    m.compile_with(&*b);
    assert_eq!(m.compiled_mask, vec![true]);
    let m = Rc::new(m);
    let inst = instantiate(&mut vm, &m, Vec::new()).expect("instance");
    let f = inst.func(&mut vm, 0);
    let mut slots = [40u64, 2];
    call_func(&mut vm, &f, &mut slots).expect("call");
    assert_eq!(slots[0] as u32, 42);
}

mod guard;
mod interrupt;
mod lazy;
mod simd;
