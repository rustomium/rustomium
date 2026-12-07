//! The compiled tier of WebAssembly (`oxide-js-wasm`'s [`Backend`]).
//!
//! When a module is created, every defined function the tier supports (all
//! code on numbers and `v128` values: no reference values or multiple
//! memories, which stay interpreted; `OXJS_WASM_SIMD_JIT=0` leaves
//! functions using `v128` to the interpreter too) is translated from the validated internal code
//! (`codegen`) and compiled by Cranelift on scoped worker threads in
//! parallel, together with an entry trampoline per function. The machine
//! code of a module lives in its own executable memory, freed when the
//! module and all its instances are gone. See `rt` for the runtime side.
//!
//! Memories the tier creates ([`Backend::new_memory`]) are address-space
//! reservations with guard pages on x86-64 Windows and Linux (`guard`),
//! and modules are compiled for them: accesses with offsets below 2 GiB
//! are not bounds-checked, an out-of-bounds one faults and becomes a trap.
//! An instance whose memory is not guarded (`OXJS_WASM_GUARD_PAGES=0`,
//! past the reservation budget, other hosts) runs a variant of the module
//! compiled with bounds checks. `rt` and `guard` hold the tier's `unsafe`
//! code.

mod codegen;
mod guard;
mod rt;

use std::rc::Rc;

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::isa::{CallConv, OwnedTargetIsa};
use cranelift_frontend::FunctionBuilderContext;
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Module};
use oxide_js_vm::object::ExternalBytes;
use oxide_js_wasm::runtime::{InstanceRt, ModuleRt};
use oxide_js_wasm::{Backend, CompiledInstance, CompiledModule};

/// The Cranelift tier for WebAssembly, or `None` if the host is not
/// supported (or may not run generated code).
pub fn backend() -> Option<Rc<dyn Backend>> {
    if !crate::supported() {
        return None;
    }
    Some(Rc::new(WasmJit))
}

/// The backend (stateless: each module gets its own code memory).
#[derive(Debug)]
struct WasmJit;

/// The compiled code of one module.
pub(crate) struct CompiledWasm {
    module: Option<JITModule>,
    /// Entry of each defined function (null: interpreted).
    entries: Box<[*const u8]>,
    /// Entry trampoline of each defined function (null: interpreted).
    trampolines: Box<[*const u8]>,
    /// Compiled for a guarded memory 0 (see `guard`): accesses with small
    /// offsets are not bounds-checked.
    guarded: bool,
    /// Where the unchecked accesses are (`guarded`).
    code_map: guard::CodeMap,
}

impl std::fmt::Debug for CompiledWasm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledWasm")
            .field("functions", &self.entries.len())
            .finish()
    }
}

impl Drop for CompiledWasm {
    fn drop(&mut self) {
        if let Some(m) = self.module.take() {
            rt::free(m);
        }
    }
}

/// `Rc<CompiledWasm>` behind the `CompiledModule` trait, with the variant
/// that checks bounds, compiled when a guarded module is instantiated
/// with a memory that is not guarded (one created past the reservation
/// budget, say).
struct Shared {
    code: Rc<CompiledWasm>,
    checked: std::cell::RefCell<Option<Rc<CompiledWasm>>>,
}

impl CompiledModule for Shared {
    fn is_compiled(&self, index: u32) -> bool {
        self.code
            .entries
            .get(index as usize)
            .is_some_and(|p| !p.is_null())
    }

    fn instantiate(&self, inst: &InstanceRt) -> Box<dyn CompiledInstance> {
        let unguarded = inst.mems.first().is_some_and(|m| !m.guarded);
        if !self.code.guarded || !unguarded {
            return Box::new(rt::Instance::new(self.code.clone(), inst));
        }
        let mut checked = self.checked.borrow_mut();
        let code = checked
            .get_or_insert_with(|| {
                // The same functions, so that the module's compiled mask
                // stays true; any that fails now is interpreted by
                // `rt::Instance::call`.
                let mask: Vec<bool> = self.code.entries.iter().map(|p| !p.is_null()).collect();
                compile_module(&inst.module, mask, false, 3).map_or_else(
                    || {
                        Rc::new(CompiledWasm {
                            module: None,
                            entries: vec![std::ptr::null(); mask_len(&self.code)].into(),
                            trampolines: vec![std::ptr::null(); mask_len(&self.code)].into(),
                            guarded: false,
                            code_map: guard::CodeMap::default(),
                        })
                    },
                    Rc::new,
                )
            })
            .clone();
        Box::new(rt::Instance::new(code, inst))
    }
}

fn mask_len(c: &CompiledWasm) -> usize {
    c.entries.len()
}

/// Machine code of one function: bytes, alignment, and the offsets of
/// its heap accesses that may fault (guarded code).
type Code = Option<(Vec<u8>, u64, Vec<u32>)>;

fn compile_one(isa: &OwnedTargetIsa, ctx: &mut Context, func: Function) -> Code {
    ctx.clear();
    ctx.func = func;
    match ctx.compile(&**isa, &mut ControlPlane::default()) {
        Ok(cc) if cc.buffer.relocs().is_empty() => Some((
            cc.code_buffer().to_vec(),
            u64::from(cc.buffer.min_alignment),
            cc.buffer
                .traps()
                .iter()
                .filter(|t| t.code == cranelift_codegen::ir::TrapCode::HEAP_OUT_OF_BOUNDS)
                .map(|t| t.offset)
                .collect(),
        )),
        Ok(_) => {
            if log_failures() {
                eprintln!("wasm jit: function needs relocations (libcalls); interpreted");
            }
            None
        }
        Err(e) => {
            if log_failures() {
                eprintln!("wasm jit: compile error: {e:?}");
            }
            None
        }
    }
}

/// `OXJS_WASM_FUEL=1`: compiled code counts fuel in its context at loop
/// back-edges and function entries (the old safepoint scheme: a load, a
/// store and a compare each) instead of polling the VM's interrupt flag.
fn fuel_counter() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_WASM_FUEL").is_some_and(|v| v != "0"))
}

/// `OXJS_WASM_JIT_LOG=1` (diagnostic): report functions that fail to
/// compile on stderr.
fn log_failures() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_WASM_JIT_LOG").is_some_and(|v| v != "0"))
}

/// Translates and compiles the functions of `mask` (body and trampoline
/// each) on scoped worker threads.
fn compile_all(
    isa: &OwnedTargetIsa,
    info: &codegen::ModuleInfo<'_>,
    codes: &[oxide_js_wasm::ir::FuncCode],
    mask: &[bool],
) -> Vec<(usize, Code, Code)> {
    let n = codes.len();
    let module = info.module;
    let imported = module.imported_funcs;
    let threads = std::thread::available_parallelism()
        .map_or(1, |p| p.get())
        .min(8)
        .min(n.div_ceil(4).max(1));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: std::sync::Mutex<Vec<(usize, Code, Code)>> =
        std::sync::Mutex::new(Vec::with_capacity(n));
    let work = || {
        let mut ctx = Context::new();
        let mut fctx = FunctionBuilderContext::new();
        loop {
            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if i >= n {
                break;
            }
            if !mask[i] {
                continue;
            }
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let f = codegen::translate(info, i as u32, &codes[i], &mut fctx);
                let body = compile_one(isa, &mut ctx, f);
                let ft = module.func_type(imported + i as u32).expect("type");
                let t = codegen::trampoline(info, i as u32, ft, &mut fctx);
                let tramp = compile_one(isa, &mut ctx, t);
                (body, tramp)
            }));
            let (body, tramp) = r.unwrap_or_else(|p| {
                if log_failures() {
                    let msg = p
                        .downcast_ref::<&str>()
                        .map(|s| (*s).to_owned())
                        .or_else(|| p.downcast_ref::<String>().cloned())
                        .unwrap_or_default();
                    eprintln!("wasm jit: function {i} panicked in translation: {msg}");
                }
                // The contexts may be in any state after a panic.
                ctx = Context::new();
                fctx = FunctionBuilderContext::new();
                (None, None)
            });
            if let Ok(mut res) = results.lock() {
                res.push((i, body, tramp));
            }
        }
    };
    if threads <= 1 {
        work();
    } else {
        std::thread::scope(|s| {
            for _ in 0..threads {
                let _ = std::thread::Builder::new()
                    .stack_size(8 << 20)
                    .spawn_scoped(s, work);
            }
        });
    }
    results.into_inner().unwrap_or_default()
}

impl Backend for WasmJit {
    fn compile(&self, m: &ModuleRt) -> Option<Rc<dyn CompiledModule>> {
        let module = &m.module;
        let mask: Vec<bool> = m
            .code
            .iter()
            .map(|c| codegen::compilable(module, c))
            .collect();
        if log_failures() {
            for (i, c) in m.code.iter().enumerate() {
                if !mask[i] {
                    eprintln!(
                        "wasm jit: function {i} not compilable{}",
                        codegen::unsupported_simd(c)
                    );
                }
            }
        }
        let code = compile_module(m, mask, guard::enabled(), 3)?;
        Some(Rc::new(Shared {
            code: Rc::new(code),
            checked: std::cell::RefCell::new(None),
        }))
    }

    fn new_memory(&self, len: usize, max: usize) -> Option<Box<dyn ExternalBytes>> {
        guard::GuardMemory::new(len, max).map(|m| Box::new(m) as Box<dyn ExternalBytes>)
    }
}

/// Compiles the functions of `mask` of `m` (for a guarded memory 0 if
/// `guarded`). Compiled functions call each other directly, so a function
/// that fails to compile is left to the interpreter and the others are
/// compiled again knowing it, up to `attempts` times.
fn compile_module(
    m: &ModuleRt,
    mut mask: Vec<bool>,
    guarded: bool,
    attempts: usize,
) -> Option<CompiledWasm> {
    let module = &m.module;
    let isa = crate::host_isa()?;
    let cc: CallConv = isa.default_call_conv();
    let n = m.code.len();
    let imported = module.imported_funcs;
    for _attempt in 0..attempts {
        if !mask.iter().any(|&b| b) {
            return None;
        }
        let mut jit = JITModule::new(JITBuilder::with_isa(
            isa.clone(),
            cranelift_module::default_libcall_names(),
        ));
        let info = codegen::ModuleInfo {
            module,
            compiled: &mask,
            helpers: rt::Helpers::new(),
            cc,
            config: jit.target_config(),
            guarded,
            fuel: fuel_counter(),
            relaxed: codegen::simd::Relaxed::of(&*isa),
        };
        let results = compile_all(&isa, &info, &m.code, &mask);
        let mut failed = Vec::new();
        let mut bodies: Vec<Option<FuncId>> = vec![None; n];
        let mut tramps: Vec<Option<FuncId>> = vec![None; n];
        let mut accesses: Vec<(usize, usize, Vec<u32>)> = Vec::new();
        for (i, body, tramp) in results {
            let (Some((bb, ba, traps)), Some((tb, ta, _))) = (body, tramp) else {
                failed.push(i);
                continue;
            };
            let sig =
                codegen::func_signature(cc, module.func_type(imported + i as u32).expect("type"));
            let ids = jit.declare_anonymous_function(&sig).ok().zip(
                jit.declare_anonymous_function(&codegen::trampoline_signature(cc))
                    .ok(),
            );
            let Some((id, tid)) = ids else {
                failed.push(i);
                continue;
            };
            if jit.define_function_bytes(id, ba, &bb, &[]).is_err()
                || jit.define_function_bytes(tid, ta, &tb, &[]).is_err()
            {
                failed.push(i);
                continue;
            }
            bodies[i] = Some(id);
            tramps[i] = Some(tid);
            accesses.push((i, bb.len(), traps));
        }
        if !failed.is_empty() {
            rt::free(jit);
            for i in failed {
                mask[i] = false;
            }
            continue;
        }
        if jit.finalize_definitions().is_err() {
            rt::free(jit);
            return None;
        }
        let entries: Box<[*const u8]> = bodies
            .iter()
            .map(|id| id.map_or(std::ptr::null(), |id| jit.get_finalized_function(id)))
            .collect();
        let trampolines: Box<[*const u8]> = tramps
            .iter()
            .map(|id| id.map_or(std::ptr::null(), |id| jit.get_finalized_function(id)))
            .collect();
        let mut code_map = guard::CodeMap::default();
        if guarded {
            for (i, len, traps) in accesses {
                code_map.add(entries[i] as usize, len, traps);
            }
            code_map.finish();
        }
        return Some(CompiledWasm {
            module: Some(jit),
            entries,
            trampolines,
            guarded,
            code_map,
        });
    }
    None
}

#[cfg(test)]
mod tests;
