//! Calls of WebAssembly functions from compiled JS code without the generic
//! call path (`perf-compute-20261218.md` §5 item 5).
//!
//! A JS call site whose callee is an Exported Function object of a
//! function with a numeric signature (parameters and at most one result of
//! types `i32`, `f32` and `f64`) caches the function instance by the
//! callee's register word ([`WasmSite`]). Equal words are the same object:
//! a handle's generation changes when its slot is freed and never wraps
//! (`oxide_js_gc::MAX_GENERATION`). A call with such a callee converts its
//! arguments straight from the registers when each one is a Number or
//! `undefined` (ToInt32 / ToNumber of those run no code), calls the
//! function as `call_exported` would, and returns the result as a Number.
//! Anything else (an `i64` or reference type, an argument that is an
//! object, string, BigInt, Boolean, ...) takes the generic path, which
//! converts in spec order with its side effects; the decision is made
//! before anything is converted or called. Traps become exceptions exactly
//! as in `call_exported` (`exit_to_throw`).

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use oxide_js_vm::Vm;
use oxide_js_vm::conv::f64_to_int32;
use oxide_js_vm::object::RealmId;
use oxide_js_vm::value::{Raw, RawValue};
use oxide_js_vm::vm::JsResult;
use oxide_js_wasm::runtime::{FuncInst, call_func, exit_to_throw};
use oxide_js_wasm::types::{FuncType, ValType};

/// Most arguments the direct path passes (more take the generic path).
pub(crate) const MAX_ARGS: usize = 8;

/// What a call site knows about the WebAssembly function it calls.
struct Callee {
    /// The callee register's word.
    word: u64,
    /// The function (`None`: the word is not a WebAssembly function with a
    /// numeric signature).
    func: Option<(Weak<FuncInst>, RealmId)>,
}

/// A call site's cache of its WebAssembly callee (see the module docs).
#[derive(Default)]
pub(crate) struct WasmSite(RefCell<Option<Callee>>);

impl std::fmt::Debug for WasmSite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WasmSite")
    }
}

/// Whether the direct path handles values of type `t`.
fn numeric(t: ValType) -> bool {
    matches!(t, ValType::I32 | ValType::F32 | ValType::F64)
}

/// Whether the direct path handles functions of type `ty`.
fn direct_signature(ty: &FuncType) -> bool {
    ty.params.len() <= MAX_ARGS
        && ty.results.len() <= 1
        && ty
            .params
            .iter()
            .chain(ty.results.iter())
            .all(|&t| numeric(t))
}

impl WasmSite {
    /// The WebAssembly function the callee in register `reg` (holding
    /// `word`) of the top frame is, with its realm, if the direct path
    /// handles it.
    pub(crate) fn lookup(&self, vm: &Vm, reg: u32, word: u64) -> Option<(Rc<FuncInst>, RealmId)> {
        if let Some(c) = &*self.0.borrow()
            && c.word == word
        {
            let (f, realm) = c.func.as_ref()?;
            // The object in the register holds the function instance.
            return f.upgrade().map(|f| (f, *realm));
        }
        let func = direct_func(vm, vm.jit_callee_native_info(reg));
        *self.0.borrow_mut() = Some(Callee {
            word,
            func: func.as_ref().map(|(f, r)| (Rc::downgrade(f), *r)),
        });
        func
    }
}

/// The WebAssembly function of built-in `native` (its object, behaviour
/// and realm, `Vm::jit_callee_native_info`), with its realm, if the direct
/// path handles it.
fn direct_func(
    vm: &Vm,
    native: Option<(oxide_js_vm::value::ObjRef, usize, RealmId)>,
) -> Option<(Rc<FuncInst>, RealmId)> {
    let (o, f, realm) = native?;
    if f != oxide_js_wasm::jsapi::exported_behaviour() {
        return None;
    }
    let fi = oxide_js_wasm::jsapi::exported_func(vm, o)?;
    direct_signature(&fi.ty).then_some((fi, realm))
}

/// The WebAssembly function the value with raw word `word` is (recorded
/// feedback that may be stale), with its realm, if the direct path handles
/// it.
pub(crate) fn direct_of_word(vm: &Vm, word: u64) -> Option<(Rc<FuncInst>, RealmId)> {
    direct_func(vm, vm.jit_native_of_word(word))
}

impl WasmSite {
    /// The WebAssembly function this site last called, if the direct path
    /// handles it: the callee's word, the function and its realm (what
    /// optimized code calls directly behind a guard on the word,
    /// [`WasmDirect`]).
    pub(crate) fn target(&self) -> Option<(u64, Rc<FuncInst>, RealmId)> {
        let c = self.0.borrow();
        let c = c.as_ref()?;
        let (f, realm) = c.func.as_ref()?;
        Some((c.word, f.upgrade()?, *realm))
    }
}

/// A WebAssembly function optimized code calls directly (`ir::Op::CallWasm`,
/// `rt::h_call_wasm`) once it has compared the callee's word with the
/// word of the Exported Function object the site saw. The backend keeps it
/// as long as any code (compiled code embeds its address). It does not
/// keep the function alive: while the word names that object, the object
/// holds the function.
#[derive(Debug)]
pub(crate) struct WasmDirect {
    pub(crate) func: Weak<FuncInst>,
    pub(crate) realm: RealmId,
    /// The signature ([`sig_code`]).
    pub(crate) sig: u32,
}

/// A numeric signature (see [`direct_signature`]) as a word: two bits per
/// parameter (`ir::graph::SIG_I32`, `SIG_F32`, `SIG_F64`) from bit 0, the
/// number of parameters at bit 16, the result's type at bit 20 (0: none)
/// (`ir::graph::sig_params` and the others read it).
pub(crate) fn sig_code(ty: &FuncType) -> u32 {
    use crate::ir::graph::{SIG_F32, SIG_F64, SIG_I32};
    let code = |t: ValType| match t {
        ValType::I32 => SIG_I32,
        ValType::F32 => SIG_F32,
        _ => SIG_F64,
    };
    let mut s = (ty.params.len() as u32) << 16;
    for (i, &t) in ty.params.iter().enumerate() {
        s |= code(t) << (2 * i);
    }
    if let Some(&t) = ty.results.first() {
        s |= code(t) << 20;
    }
    s
}

/// The argument slots of a call of `fi` with arguments `args` (missing
/// ones are `undefined`), if every argument is a Number or `undefined`
/// (`None`: the generic path converts them).
pub(crate) fn convert_args(fi: &FuncInst, args: &[RawValue]) -> Option<[u64; MAX_ARGS]> {
    let mut slots = [0u64; MAX_ARGS];
    for (i, &t) in fi.ty.params.iter().enumerate() {
        let n = match args.get(i).map_or(Raw::Undefined, |a| a.unpack()) {
            Raw::Number(n) => n,
            Raw::Undefined => f64::NAN,
            _ => return None,
        };
        slots[i] = match t {
            ValType::I32 => u64::from(f64_to_int32(n) as u32),
            ValType::F32 => u64::from((n as f32).to_bits()),
            _ => n.to_bits(),
        };
    }
    Some(slots)
}

/// Calls `fi` with the converted arguments in `slots` (see
/// [`convert_args`]); its result as a raw Number (or `undefined`).
pub(crate) fn call(
    vm: &mut Vm,
    fi: &Rc<FuncInst>,
    mut slots: [u64; MAX_ARGS],
) -> JsResult<RawValue> {
    if let Err(e) = call_func(vm, fi, &mut slots) {
        return Err(exit_to_throw(vm, e));
    }
    let x = slots[0];
    Ok(match fi.ty.results.first() {
        None => RawValue::Undefined,
        Some(ValType::I32) => RawValue::int(x as u32 as i32),
        Some(ValType::F32) => RawValue::Number(f64::from(f32::from_bits(x as u32))),
        Some(_) => RawValue::Number(f64::from_bits(x)),
    })
}
