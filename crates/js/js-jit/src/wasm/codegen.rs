//! WebAssembly internal code ([`oxide_js_wasm::ir`]) → Cranelift IR.
//!
//! Every frame slot of the internal code becomes a Cranelift variable per
//! type it holds, so stack shuffling disappears in SSA construction.
//! Control flow maps one to one (jump targets start blocks). Compiled
//! functions take the instance's context block (see [`super::rt`]) and
//! their parameters, and return their result (several results go through
//! the context's return area). Calls to compiled functions of the module go
//! through the context's function table; other calls, `call_indirect`,
//! `memory.grow` and the bulk operations call helpers. Memory accesses are
//! bounds-checked explicitly against the memory length cached in a
//! variable (reloaded after every call); traps store their code in the
//! context and return, and callers check the context after every call.
//! Loop back-edges and function entries poll the VM's interrupt flag (or
//! charge fuel, `OXJS_WASM_FUEL=1`); the entry also checks the native stack
//! against the context's limit.

use std::collections::HashMap;

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    AbiParam, Block, Function, InstBuilder, JumpTableData, MemFlagsData, SigRef, Signature,
    StackSlotData, StackSlotKind, Type, Value as V, types,
};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use oxide_js_wasm::decode::Module;
use oxide_js_wasm::ir::{BinOp, FuncCode, LoadKind, Op, StoreKind, UnOp};
use oxide_js_wasm::runtime::Trap;
use oxide_js_wasm::types::{FuncType, ValType};

use super::rt::{self, Helpers};

pub(super) mod simd;

const PTR: Type = types::I64;

fn ty_of(t: ValType) -> Type {
    match t {
        ValType::I32 => types::I32,
        ValType::I64 => types::I64,
        ValType::F32 => types::F32,
        ValType::F64 => types::F64,
        // Lane views are bitcasts of this (see `simd`).
        ValType::V128 => types::I8X16,
        // Never compiled (see `compilable`).
        _ => types::I64,
    }
}

/// Whether compiled code may use `v128` (`OXJS_WASM_SIMD_JIT=0` leaves
/// functions using it to the interpreter).
fn simd_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_WASM_SIMD_JIT").map_or(true, |v| v != "0"))
}

/// Whether `t` is a value type compiled code handles.
fn handled(t: ValType) -> bool {
    t.is_num() || t == ValType::V128 && simd_enabled()
}

/// The signature of a compiled function of type `ft`.
pub(crate) fn func_signature(cc: CallConv, ft: &FuncType) -> Signature {
    let mut s = Signature::new(cc);
    s.params.push(AbiParam::new(PTR));
    s.params
        .extend(ft.params.iter().map(|&t| AbiParam::new(ty_of(t))));
    if ft.results.len() == 1 {
        s.returns.push(AbiParam::new(ty_of(ft.results[0])));
    }
    s
}

/// The calling convention of the wasm functions of a module whose code is
/// `code`: `tail` if any function makes tail calls (a tail call needs a
/// callee of the same convention), else `default`.
pub(crate) fn wasm_cc(default: CallConv, code: &[FuncCode]) -> CallConv {
    if code.iter().any(|c| c.tail_calls) {
        CallConv::Tail
    } else {
        default
    }
}

/// The signature of trampolines: `(ctx, slots)`.
pub(crate) fn trampoline_signature(cc: CallConv) -> Signature {
    let mut s = Signature::new(cc);
    s.params.push(AbiParam::new(PTR));
    s.params.push(AbiParam::new(PTR));
    s
}

fn sig(cc: CallConv, params: &[Type], ret: Option<Type>) -> Signature {
    let mut s = Signature::new(cc);
    s.params.extend(params.iter().map(|&t| AbiParam::new(t)));
    s.returns.extend(ret.map(AbiParam::new));
    s
}

fn flags() -> MemFlagsData {
    MemFlagsData::trusted()
}

/// Flags of `v128` accesses: they never trap, but may be unaligned (an
/// aligned access could be folded into an SSE operand, which faults on
/// unaligned addresses).
fn vflags() -> MemFlagsData {
    MemFlagsData::new().with_notrap()
}

/// Flags for an access of type `t`.
fn flags_for(t: Type) -> MemFlagsData {
    if t.is_vector() { vflags() } else { flags() }
}

/// Whether defined function `code` can be compiled.
pub(crate) fn compilable(m: &Module, code: &FuncCode) -> bool {
    let ft = &m.types[code.ty as usize];
    if code.uses_refs
        || !code.handlers.is_empty()
        || code.uses_simd && !simd_enabled()
        || ft.results.len() > 1 && ft.result_slots() as usize > rt::MAX_RET
        || code.locals.iter().any(|t| !handled(*t))
        || code.ops.len() > 2_000_000
    {
        return false;
    }
    let num = |t: &ValType| handled(*t);
    let table64 = |t: u32| m.tables[t as usize].limits.is64;
    code.ops.iter().all(|op| match op {
        Op::Copy { t, .. }
        | Op::Const { t, .. }
        | Op::Select { t, .. }
        | Op::GlobalGet { t, .. }
        | Op::GlobalSet { t, .. } => num(t),
        Op::Load { m, .. } | Op::Store { m, .. } => *m == 0,
        Op::Load64 { m, .. } | Op::Store64 { m, .. } => *m == 0,
        Op::ConstV128 { .. } => simd_enabled(),
        Op::Simd { op, imm, .. } => simd_enabled() && simd::compilable(code, *op, *imm),
        Op::MemorySize { m, .. } | Op::MemoryGrow { m, .. } | Op::MemoryFill { m, .. } => *m == 0,
        Op::MemoryInit { m, .. } => *m == 0,
        Op::MemoryCopy { dm, sm, .. } => *dm == 0 && *sm == 0,
        Op::Call { f, .. } => m
            .func_type(*f)
            .is_some_and(|t| t.params.iter().chain(t.results.iter()).all(num)),
        Op::ReturnCall { f, .. } => m
            .func_type(*f)
            .is_some_and(|t| t.params.iter().chain(t.results.iter()).all(num)),
        Op::CallIndirect { site, .. } | Op::ReturnCallIndirect { site, .. } => {
            let s = code.indirect[*site as usize];
            let ty = &m.types[s.ty as usize];
            ty.params.iter().chain(ty.results.iter()).all(num)
                && !(matches!(op, Op::ReturnCallIndirect { .. }) && s.wide)
        }
        // The helpers take 32-bit table indices.
        Op::TableSize { tab, .. } => !table64(*tab),
        Op::TableCopy { dt, st, .. } => !table64(*dt) && !table64(*st),
        Op::TableInit { tab, .. } => !table64(*tab),
        Op::TableGet { .. }
        | Op::TableSet { .. }
        | Op::TableGrow { .. }
        | Op::TableFill { .. }
        | Op::RefNull { .. }
        | Op::RefIsNull { .. }
        | Op::RefFunc { .. }
        | Op::Throw { .. }
        | Op::ThrowRef { .. } => false,
        // Typed function references and GC: interpreted (these functions
        // use references, which `uses_refs` already declines).
        Op::CallRef { .. }
        | Op::ReturnCallRef { .. }
        | Op::RefAsNonNull { .. }
        | Op::BrOnNull { .. }
        | Op::BrOnNonNull { .. }
        | Op::BrOnCast { .. }
        | Op::RefTest { .. }
        | Op::RefCast { .. }
        | Op::RefEq { .. }
        | Op::RefI31 { .. }
        | Op::I31Get { .. }
        | Op::StructNew { .. }
        | Op::StructNewDefault { .. }
        | Op::StructGet { .. }
        | Op::StructSet { .. }
        | Op::ArrayNew { .. }
        | Op::ArrayNewDefault { .. }
        | Op::ArrayNewFixed { .. }
        | Op::ArrayNewData { .. }
        | Op::ArrayNewElem { .. }
        | Op::ArrayGet { .. }
        | Op::ArraySet { .. }
        | Op::ArrayLen { .. }
        | Op::ArrayFill { .. }
        | Op::ArrayCopy { .. }
        | Op::ArrayInitData { .. }
        | Op::ArrayInitElem { .. } => false,
        _ => true,
    })
}

/// Whether non-memory SIMD instruction `op` is compiled (tests).
#[cfg(test)]
pub(crate) fn simd_op_compiled(op: u16) -> bool {
    simd::supported(op)
}

/// The SIMD instructions of `code` that are not compiled (diagnostics).
pub(crate) fn unsupported_simd(code: &FuncCode) -> String {
    let mut ops: Vec<u16> = code
        .ops
        .iter()
        .filter_map(|op| match op {
            Op::Simd { op, imm, .. } if !simd::compilable(code, *op, *imm) => Some(*op),
            _ => None,
        })
        .collect();
    ops.sort_unstable();
    ops.dedup();
    if ops.is_empty() {
        String::new()
    } else {
        format!(" (SIMD ops {ops:?})")
    }
}

/// What translation needs about the module.
pub(crate) struct ModuleInfo<'a> {
    pub(crate) module: &'a Module,
    /// Whether each defined function is compiled (lazily: will be when
    /// first called, see `lazy`).
    pub(crate) compiled: &'a [bool],
    /// The module's code is installed lazily (see `super::lazy`): the
    /// function table entry of a compiled function may still be the
    /// thunk of its signature ([`lazy_thunk`]), so a direct call first
    /// stores the callee's index in the context, where the thunk finds it.
    pub(crate) lazy: bool,
    pub(crate) helpers: Helpers,
    pub(crate) cc: CallConv,
    /// The calling convention of compiled wasm functions (and lazy
    /// thunks): `tail` in modules with tail calls (see [`wasm_cc`]), the
    /// default (`cc`) otherwise.
    pub(crate) wasm_cc: CallConv,
    pub(crate) config: TargetFrontendConfig,
    /// Memory 0 is guarded (see `super::guard`): accesses whose offset
    /// the guard region covers are not bounds-checked, and its base never
    /// moves.
    pub(crate) guarded: bool,
    /// Charge fuel at safepoint polls (`OXJS_WASM_FUEL=1`) instead of
    /// polling the interrupt flag.
    pub(crate) fuel: bool,
    /// Native lowerings of the x86-64 instructions relaxed SIMD maps to
    /// (see `codegen::simd`).
    pub(crate) relaxed: simd::Relaxed,
}

impl ModuleInfo<'_> {
    fn imported(&self) -> u32 {
        self.module.imported_funcs
    }
}

/// Translates defined function `index` to Cranelift IR.
pub(crate) fn translate(
    info: &ModuleInfo<'_>,
    index: u32,
    code: &FuncCode,
    fctx: &mut FunctionBuilderContext,
) -> Function {
    let ft = &info.module.types[code.ty as usize];
    let mut func = Function::new();
    func.signature = func_signature(info.wasm_cc, ft);
    let mut b = FunctionBuilder::new(&mut func, fctx);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let ctx = b.block_params(entry)[0];
    let params: Vec<V> = b.block_params(entry)[1..].to_vec();
    let mut tx = Tx {
        b,
        info,
        code,
        ft: ft.clone(),
        ctx,
        vars: HashMap::new(),
        blocks: HashMap::new(),
        mem_base: Variable::from_u32(0),
        mem_len: Variable::from_u32(0),
        funcs: Variable::from_u32(0),
        globals: Variable::from_u32(0),
        poll: Variable::from_u32(0),
        sigs: HashMap::new(),
        helper_sigs: HashMap::new(),
        terminated: false,
        index,
        loaded_mem: false,
    };
    tx.mem_base = tx.b.declare_var(PTR);
    tx.mem_len = tx.b.declare_var(types::I64);
    tx.funcs = tx.b.declare_var(PTR);
    tx.globals = tx.b.declare_var(PTR);
    let f = tx.b.ins().load(PTR, flags(), ctx, rt::OFF_FUNCS);
    tx.b.def_var(tx.funcs, f);
    let g = tx.b.ins().load(PTR, flags(), ctx, rt::OFF_GLOBALS);
    tx.b.def_var(tx.globals, g);
    tx.poll = tx.b.declare_var(PTR);
    let p = tx.b.ins().load(PTR, flags(), ctx, rt::OFF_POLL);
    tx.b.def_var(tx.poll, p);
    tx.reload_mem();
    // Parameters and locals.
    let offs = code.local_offsets();
    for (i, &t) in code.locals.iter().enumerate() {
        let v = if i < params.len() {
            params[i]
        } else {
            tx.zero(ty_of(t))
        };
        let var = tx.var(offs[i], t);
        tx.b.def_var(var, v);
    }
    // Native stack check and fuel.
    let sp = tx.b.ins().get_stack_pointer(PTR);
    let limit =
        tx.b.ins()
            .load(types::I64, flags(), ctx, rt::OFF_STACK_LIMIT);
    let low = tx.b.ins().icmp(IntCC::UnsignedLessThan, sp, limit);
    tx.trap_if(low, Trap::StackExhausted);
    tx.fuel();
    tx.body();
    tx.b.seal_all_blocks();
    tx.b.finalize(info.config);
    func
}

/// Generates the entry trampoline of defined function `index`: loads the
/// arguments from the slots, calls the function through the context's
/// table and stores the results back.
pub(crate) fn trampoline(
    info: &ModuleInfo<'_>,
    index: u32,
    ft: &FuncType,
    fctx: &mut FunctionBuilderContext,
) -> Function {
    let mut func = Function::new();
    func.signature = trampoline_signature(info.cc);
    let mut b = FunctionBuilder::new(&mut func, fctx);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let ctx = b.block_params(entry)[0];
    let buf = b.block_params(entry)[1];
    let mut args = vec![ctx];
    let mut off = 0i32;
    for &t in ft.params.iter() {
        args.push(b.ins().load(ty_of(t), flags_for(ty_of(t)), buf, off));
        off += 8 * t.slots() as i32;
    }
    let funcs = b.ins().load(PTR, flags(), ctx, rt::OFF_FUNCS);
    let callee = b.ins().load(PTR, flags(), funcs, (index * 8) as i32);
    let s = b.import_signature(func_signature(info.wasm_cc, ft));
    let call = b.ins().call_indirect(s, callee, &args);
    let results = b.inst_results(call).to_vec();
    if ft.results.len() == 1 {
        store_slot(&mut b, results[0], ft.results[0], buf, 0);
    } else {
        for i in 0..ft.result_slots() as i32 {
            let v = b.ins().load(types::I64, flags(), ctx, rt::OFF_RET + 8 * i);
            b.ins().store(flags(), v, buf, 8 * i);
        }
    }
    b.ins().return_(&[]);
    b.seal_all_blocks();
    b.finalize(info.config);
    func
}

/// Stores `v` of type `t` as a full 64-bit slot.
/// Generates the lazy thunk of function type `ft`: the function table
/// entry of every function of that type not installed yet (lazy code, see
/// `super::lazy`). Called like the function itself, it calls the call
/// helper on the function whose index the caller stored in the context
/// (`rt::OFF_CALLEE`), which compiles and installs it, and returns its
/// results like the function would (the caller checks the context's trap
/// field after every call).
pub(crate) fn lazy_thunk(
    info: &ModuleInfo<'_>,
    ft: &FuncType,
    fctx: &mut FunctionBuilderContext,
) -> Function {
    let mut func = Function::new();
    func.signature = func_signature(info.wasm_cc, ft);
    let mut b = FunctionBuilder::new(&mut func, fctx);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let ctx = b.block_params(entry)[0];
    let params: Vec<V> = b.block_params(entry)[1..].to_vec();
    let n = ft.param_slots().max(ft.result_slots()).max(1);
    let ss = b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, n * 8, 4));
    let buf = b.ins().stack_addr(PTR, ss, 0);
    let mut off = 0i32;
    for (&t, &v) in ft.params.iter().zip(&params) {
        store_slot(&mut b, v, t, buf, off);
        off += 8 * t.slots() as i32;
    }
    let f = b.ins().load(types::I32, flags(), ctx, rt::OFF_CALLEE);
    let hs = b.import_signature(sig(info.cc, &[PTR, types::I32, PTR], Some(types::I32)));
    let callee = b.ins().iconst(PTR, info.helpers.call);
    b.ins().call_indirect(hs, callee, &[ctx, f, buf]);
    if ft.results.len() == 1 {
        let ty = ty_of(ft.results[0]);
        let v = b.ins().load(ty, flags_for(ty), buf, 0);
        b.ins().return_(&[v]);
    } else {
        for i in 0..ft.result_slots() as i32 {
            let v = b.ins().load(types::I64, flags(), buf, 8 * i);
            b.ins().store(flags(), v, ctx, rt::OFF_RET + 8 * i);
        }
        b.ins().return_(&[]);
    }
    b.seal_all_blocks();
    b.finalize(info.config);
    func
}

fn store_slot(b: &mut FunctionBuilder<'_>, v: V, t: ValType, p: V, off: i32) {
    let w = match t {
        ValType::I32 => b.ins().uextend(types::I64, v),
        ValType::F32 => {
            let i = b.ins().bitcast(types::I32, MemFlagsData::new(), v);
            b.ins().uextend(types::I64, i)
        }
        ValType::F64 => b.ins().bitcast(types::I64, MemFlagsData::new(), v),
        ValType::V128 => {
            b.ins().store(vflags(), v, p, off);
            return;
        }
        _ => v,
    };
    b.ins().store(flags(), w, p, off);
}

struct Tx<'a, 'f> {
    b: FunctionBuilder<'f>,
    info: &'a ModuleInfo<'a>,
    code: &'a FuncCode,
    ft: FuncType,
    ctx: V,
    vars: HashMap<(u32, ValType), Variable>,
    blocks: HashMap<usize, Block>,
    mem_base: Variable,
    mem_len: Variable,
    funcs: Variable,
    globals: Variable,
    /// The context's `poll` pointer (loaded at the entry).
    poll: Variable,
    sigs: HashMap<u32, SigRef>,
    helper_sigs: HashMap<&'static str, SigRef>,
    /// The current block ended (the following ops are dead until the next
    /// jump target).
    terminated: bool,
    #[allow(dead_code)]
    index: u32,
    /// The memory variables were defined (at the entry).
    loaded_mem: bool,
}

impl Tx<'_, '_> {
    fn var(&mut self, slot: u32, t: ValType) -> Variable {
        if let Some(v) = self.vars.get(&(slot, t)) {
            return *v;
        }
        let v = self.b.declare_var(ty_of(t));
        self.vars.insert((slot, t), v);
        v
    }

    fn get(&mut self, slot: u32, t: ValType) -> V {
        let v = self.var(slot, t);
        self.b.use_var(v)
    }

    fn set(&mut self, slot: u32, t: ValType, val: V) {
        let v = self.var(slot, t);
        self.b.def_var(v, val);
    }

    fn zero(&mut self, t: Type) -> V {
        match t {
            types::F32 => self.b.ins().f32const(0.0),
            types::F64 => self.b.ins().f64const(0.0),
            t if t.is_vector() => self.vconst(t, 0),
            _ => self.b.ins().iconst(t, 0),
        }
    }

    fn block_at(&mut self, pc: usize) -> Block {
        if let Some(b) = self.blocks.get(&pc) {
            return *b;
        }
        let b = self.b.create_block();
        self.blocks.insert(pc, b);
        b
    }

    fn reload_mem(&mut self) {
        if self.info.guarded && self.loaded_mem {
            // The base of a guarded memory never moves, and its length
            // is only read by `memory.size` (from the context).
            return;
        }
        self.loaded_mem = true;
        let base = self.b.ins().load(PTR, flags(), self.ctx, rt::OFF_MEM_BASE);
        let len = self
            .b
            .ins()
            .load(types::I64, flags(), self.ctx, rt::OFF_MEM_LEN);
        self.b.def_var(self.mem_base, base);
        self.b.def_var(self.mem_len, len);
    }

    /// Returns from the function with zero results (after a trap).
    fn return_zero(&mut self) {
        if self.ft.results.len() == 1 {
            let z = self.zero(ty_of(self.ft.results[0]));
            self.b.ins().return_(&[z]);
        } else {
            self.b.ins().return_(&[]);
        }
    }

    /// If `cond`, records trap `t` and returns.
    fn trap_if(&mut self, cond: V, t: Trap) {
        let trap = self.b.create_block();
        let cont = self.b.create_block();
        self.b.set_cold_block(trap);
        self.b.ins().brif(cond, trap, &[], cont, &[]);
        self.b.switch_to_block(trap);
        let code = self.b.ins().iconst(types::I64, i64::from(t.code()));
        self.b.ins().store(flags(), code, self.ctx, rt::OFF_TRAP);
        self.return_zero();
        self.b.switch_to_block(cont);
    }

    /// Returns if a status (or the context's trap field) is not zero.
    fn check(&mut self, status: V) {
        let out = self.b.create_block();
        let cont = self.b.create_block();
        self.b.set_cold_block(out);
        self.b.ins().brif(status, out, &[], cont, &[]);
        self.b.switch_to_block(out);
        self.return_zero();
        self.b.switch_to_block(cont);
    }

    fn check_ctx_trap(&mut self) {
        let t = self
            .b
            .ins()
            .load(types::I64, flags(), self.ctx, rt::OFF_TRAP);
        self.check(t);
    }

    fn helper_sig(&mut self, name: &'static str, params: &[Type], ret: Option<Type>) -> SigRef {
        if let Some(s) = self.helper_sigs.get(name) {
            return *s;
        }
        let s = self.b.import_signature(sig(self.info.cc, params, ret));
        self.helper_sigs.insert(name, s);
        s
    }

    fn call_helper(&mut self, s: SigRef, addr: i64, args: &[V]) -> Option<V> {
        let callee = self.b.ins().iconst(PTR, addr);
        let inst = self.b.ins().call_indirect(s, callee, args);
        self.b.inst_results(inst).first().copied()
    }

    /// A safepoint poll (loop back-edges and function entries): calls
    /// [`rt`]'s poll helper when the byte the context's `poll` points at
    /// is set (an interrupt is pending, or the VM counts steps). With
    /// `OXJS_WASM_FUEL=1` (`ModuleInfo::fuel`), charges one unit of fuel
    /// in the context instead and calls the fuel helper when it runs out.
    fn fuel(&mut self) {
        let (slow, cont) = (self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(slow);
        let helper = if self.info.fuel {
            let f = self
                .b
                .ins()
                .load(types::I64, flags(), self.ctx, rt::OFF_FUEL);
            let f = self.b.ins().iadd_imm_s(f, -1);
            self.b.ins().store(flags(), f, self.ctx, rt::OFF_FUEL);
            let out = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, f, 0);
            self.b.ins().brif(out, slow, &[], cont, &[]);
            self.info.helpers.fuel
        } else {
            // Written by other threads: a volatile load is never merged
            // with an earlier one or moved out of the loop.
            let p = self.b.use_var(self.poll);
            let byte = self
                .b
                .ins()
                .load(types::I8, flags().with_volatile(true), p, 0);
            self.b.ins().brif(byte, slow, &[], cont, &[]);
            self.info.helpers.poll
        };
        self.b.switch_to_block(slow);
        let s = self.helper_sig("fuel", &[PTR], Some(types::I32));
        let ctx = self.ctx;
        let st = self.call_helper(s, helper, &[ctx]).expect("status");
        self.check(st);
        self.reload_mem();
        self.b.ins().jump(cont, &[]);
        self.b.switch_to_block(cont);
    }

    /// Jumps to op `to` (charging fuel on back-edges).
    fn jump(&mut self, from: usize, to: usize) {
        if to <= from {
            self.fuel();
        }
        let blk = self.block_at(to);
        self.b.ins().jump(blk, &[]);
    }

    fn body(&mut self) {
        let ops = &self.code.ops;
        // Jump targets and fallthroughs start blocks.
        let mut leaders = vec![false; ops.len() + 1];
        for (i, op) in ops.iter().enumerate() {
            match op {
                Op::Br { to } => {
                    leaders[*to as usize] = true;
                    leaders[i + 1] = true;
                }
                Op::BrIf { to, .. } | Op::BrIfNot { to, .. } => {
                    leaders[*to as usize] = true;
                    leaders[i + 1] = true;
                }
                Op::BrTable { tab, .. } => {
                    for &t in self.code.tables[*tab as usize].iter() {
                        leaders[t as usize] = true;
                    }
                    leaders[i + 1] = true;
                }
                Op::Return | Op::Unreachable => leaders[i + 1] = true,
                _ => {}
            }
        }
        // Op 0 gets its own block (loops may start there).
        let first = self.block_at(0);
        self.b.ins().jump(first, &[]);
        self.b.switch_to_block(first);
        for (i, op) in ops.iter().enumerate() {
            if leaders[i] && i > 0 {
                let blk = self.block_at(i);
                if !self.terminated {
                    self.b.ins().jump(blk, &[]);
                }
                self.b.switch_to_block(blk);
                self.terminated = false;
            }
            if self.terminated {
                continue;
            }
            self.op(i, *op);
        }
        if !self.terminated {
            self.return_zero();
        }
    }

    /// The address of an access of `size` bytes at index slot `a` plus
    /// static offset `off`, as a pointer and an offset to put in the
    /// access; traps if it is out of bounds, unless memory 0 is guarded
    /// and the guard region covers the offset (the access then faults).
    fn mem_addr(&mut self, a: u32, off: u32, size: u32) -> (V, i32) {
        let addr = self.get(a, ValType::I32);
        let ea = self.b.ins().uextend(types::I64, addr);
        let guarded = self.info.guarded;
        if !(guarded && super::guard::folds_offset(off, size)) {
            let end = self
                .b
                .ins()
                .iadd_imm_s(ea, i64::from(off) + i64::from(size));
            let len = if guarded {
                // Not kept in a variable for guarded memories (see
                // `reload_mem`).
                let ctx = self.ctx;
                self.b.ins().load(types::I64, flags(), ctx, rt::OFF_MEM_LEN)
            } else {
                self.b.use_var(self.mem_len)
            };
            let oob = self.b.ins().icmp(IntCC::UnsignedGreaterThan, end, len);
            self.trap_if(oob, Trap::MemoryOutOfBounds);
        }
        let base = self.b.use_var(self.mem_base);
        let p = self.b.ins().iadd(base, ea);
        match i32::try_from(off) {
            Ok(o) => (p, o),
            Err(_) => (self.b.ins().iadd_imm_s(p, i64::from(off)), 0),
        }
    }

    /// Like [`Tx::mem_addr`] for a 64-bit memory 0: the index in slot `a`
    /// is an `i64`, and the access is always bounds-checked (the guard
    /// region only covers 32-bit indices).
    fn mem_addr64(&mut self, a: u32, off: u32, size: u32) -> (V, i32) {
        let ea = self.get(a, ValType::I64);
        let end = self
            .b
            .ins()
            .iadd_imm_s(ea, i64::from(off) + i64::from(size));
        let wrapped = self.b.ins().icmp(IntCC::UnsignedLessThan, end, ea);
        let len = if self.info.guarded {
            let ctx = self.ctx;
            self.b.ins().load(types::I64, flags(), ctx, rt::OFF_MEM_LEN)
        } else {
            self.b.use_var(self.mem_len)
        };
        let beyond = self.b.ins().icmp(IntCC::UnsignedGreaterThan, end, len);
        let oob = self.b.ins().bor(wrapped, beyond);
        self.trap_if(oob, Trap::MemoryOutOfBounds);
        let base = self.b.use_var(self.mem_base);
        let p = self.b.ins().iadd(base, ea);
        match i32::try_from(off) {
            Ok(o) => (p, o),
            Err(_) => (self.b.ins().iadd_imm_s(p, i64::from(off)), 0),
        }
    }

    /// Whether memory 0 is 64-bit.
    fn mem0_64(&self) -> bool {
        self.info.module.mems.first().is_some_and(|m| m.limits.is64)
    }

    /// Loads a value of kind `k` at `p + o` with flags `mf` (`vf` for
    /// `v128`).
    fn load_kind(&mut self, k: LoadKind, p: V, o: i32, mf: MemFlagsData, vf: MemFlagsData) -> V {
        let i = self.b.ins();
        match k {
            LoadKind::I32 => i.load(types::I32, mf, p, o),
            LoadKind::I64 => i.load(types::I64, mf, p, o),
            LoadKind::F32 => i.load(types::F32, mf, p, o),
            LoadKind::F64 => i.load(types::F64, mf, p, o),
            LoadKind::I32S8 => i.sload8(types::I32, mf, p, o),
            LoadKind::I32U8 => i.uload8(types::I32, mf, p, o),
            LoadKind::I32S16 => i.sload16(types::I32, mf, p, o),
            LoadKind::I32U16 => i.uload16(types::I32, mf, p, o),
            LoadKind::I64S8 => i.sload8(types::I64, mf, p, o),
            LoadKind::I64U8 => i.uload8(types::I64, mf, p, o),
            LoadKind::I64S16 => i.sload16(types::I64, mf, p, o),
            LoadKind::I64U16 => i.uload16(types::I64, mf, p, o),
            LoadKind::I64S32 => i.sload32(mf, p, o),
            LoadKind::I64U32 => i.uload32(mf, p, o),
            LoadKind::V128 => i.load(types::I8X16, vf, p, o),
        }
    }

    /// Stores `val` as kind `k` at `p + o` (flags as for
    /// [`Tx::load_kind`]).
    #[allow(clippy::too_many_arguments)]
    fn store_kind(
        &mut self,
        k: StoreKind,
        val: V,
        p: V,
        o: i32,
        mf: MemFlagsData,
        vf: MemFlagsData,
    ) {
        let i = self.b.ins();
        match k {
            StoreKind::I32 | StoreKind::I64 | StoreKind::F32 | StoreKind::F64 => {
                i.store(mf, val, p, o)
            }
            StoreKind::I32As8 | StoreKind::I64As8 => i.istore8(mf, val, p, o),
            StoreKind::I32As16 | StoreKind::I64As16 => i.istore16(mf, val, p, o),
            StoreKind::I64As32 => i.istore32(mf, val, p, o),
            StoreKind::V128 => i.store(vf, val, p, o),
        };
    }

    /// Flags of a heap access of type `t`: one that may fault (recorded
    /// as a trap site) for a guarded memory, otherwise `flags_for(t)`.
    fn hflags(&self, t: Type) -> MemFlagsData {
        if self.info.guarded {
            MemFlagsData::new()
        } else {
            flags_for(t)
        }
    }
    fn global_ptr(&mut self, g: u32) -> V {
        let gs = self.b.use_var(self.globals);
        self.b.ins().load(PTR, flags(), gs, (g * 8) as i32)
    }

    fn op(&mut self, pc: usize, op: Op) {
        let mf = flags();
        match op {
            Op::Unreachable => {
                let t = self.b.ins().iconst(types::I8, 1);
                self.trap_if(t, Trap::Unreachable);
                self.return_zero();
                self.terminated = true;
            }
            Op::Br { to } => {
                self.jump(pc, to as usize);
                self.terminated = true;
            }
            Op::BrIf { c, to } | Op::BrIfNot { c, to } => {
                let cv = self.get(c, ValType::I32);
                let taken = self.b.create_block();
                let next = self.block_at(pc + 1);
                if matches!(op, Op::BrIf { .. }) {
                    self.b.ins().brif(cv, taken, &[], next, &[]);
                } else {
                    self.b.ins().brif(cv, next, &[], taken, &[]);
                }
                self.b.switch_to_block(taken);
                self.jump(pc, to as usize);
                self.terminated = true;
            }
            Op::BrTable { i, tab } => {
                let t = self.code.tables[tab as usize].clone();
                if t.iter().any(|&x| x as usize <= pc) {
                    self.fuel();
                }
                let iv = self.get(i, ValType::I32);
                let blocks: Vec<Block> = t.iter().map(|&x| self.block_at(x as usize)).collect();
                let (default, rest) = blocks.split_last().expect("default target");
                let dcall = self.b.func.dfg.block_call(*default, &[]);
                let calls: Vec<_> = rest
                    .iter()
                    .map(|b| self.b.func.dfg.block_call(*b, &[]))
                    .collect();
                let jt = self.b.create_jump_table(JumpTableData::new(dcall, &calls));
                self.b.ins().br_table(iv, jt);
                self.terminated = true;
            }
            Op::Return => {
                self.do_return();
                self.terminated = true;
            }
            Op::Call { f, base, .. } => self.call(f, base),
            Op::ReturnCall { f, base } => {
                self.return_call(f, base);
                self.terminated = true;
            }
            Op::ReturnCallIndirect { site, i, base } => {
                self.return_call_indirect(site, i, base);
                self.terminated = true;
            }
            Op::CallIndirect { site, i, base } => self.call_indirect(site, i, base),
            Op::ConstV128 { d, idx } => {
                let v = self.code.v128[idx as usize];
                let c = self.vconst(types::I8X16, v);
                self.set(d, ValType::V128, c);
            }
            Op::Simd { op, d, a, imm } => self.simd(op, d, a, imm),
            Op::Copy { d, s, t } => {
                let v = self.get(s, t);
                self.set(d, t, v);
            }
            Op::Const { d, lo, hi, t } => {
                let bits = u64::from(lo) | (u64::from(hi) << 32);
                let v = match t {
                    ValType::I32 => self.b.ins().iconst(types::I32, i64::from(lo as i32)),
                    ValType::I64 => self.b.ins().iconst(types::I64, bits as i64),
                    ValType::F32 => self.b.ins().f32const(f32::from_bits(lo)),
                    _ => self.b.ins().f64const(f64::from_bits(bits)),
                };
                self.set(d, t, v);
            }
            Op::Select { d, a, b, c, t } => {
                let cv = self.get(c, ValType::I32);
                let av = self.get(a, t);
                let bv = self.get(b, t);
                let r = self.b.ins().select(cv, av, bv);
                self.set(d, t, r);
            }
            Op::GlobalGet {
                d,
                g,
                t: ValType::V128,
            } => {
                let v = self.global_get_v128(g);
                self.set(d, ValType::V128, v);
            }
            Op::GlobalSet {
                s,
                g,
                t: ValType::V128,
            } => {
                let v = self.get(s, ValType::V128);
                self.global_set_v128(g, v);
            }
            Op::GlobalGet { d, g, t } => {
                let p = self.global_ptr(g);
                let v = self.b.ins().load(ty_of(t), mf, p, 0);
                self.set(d, t, v);
            }
            Op::GlobalSet { s, g, t } => {
                let p = self.global_ptr(g);
                let v = self.get(s, t);
                store_slot(&mut self.b, v, t, p, 0);
            }
            Op::Load { k, d, a, off, .. } => {
                let (p, o) = self.mem_addr(a, off, k.size());
                let (mf, vf) = (self.hflags(types::I64), self.hflags(types::I8X16));
                let v = self.load_kind(k, p, o, mf, vf);
                self.set(d, k.ty(), v);
            }
            Op::Store { k, a, v, off, .. } => {
                let (p, o) = self.mem_addr(a, off, k.size());
                let val = self.get(v, k.ty());
                let (mf, vf) = (self.hflags(types::I64), self.hflags(types::I8X16));
                self.store_kind(k, val, p, o, mf, vf);
            }
            Op::Load64 { k, d, a, off, .. } => {
                let (p, o) = self.mem_addr64(a, off, k.size());
                let v = self.load_kind(k, p, o, flags(), vflags());
                self.set(d, k.ty(), v);
            }
            Op::Store64 { k, a, v, off, .. } => {
                let (p, o) = self.mem_addr64(a, off, k.size());
                let val = self.get(v, k.ty());
                self.store_kind(k, val, p, o, flags(), vflags());
            }
            Op::MemorySize { d, .. } => {
                let len = if self.info.guarded {
                    let ctx = self.ctx;
                    self.b.ins().load(types::I64, flags(), ctx, rt::OFF_MEM_LEN)
                } else {
                    self.b.use_var(self.mem_len)
                };
                let pages = self.b.ins().ushr_imm_u(len, 16);
                if self.mem0_64() {
                    self.set(d, ValType::I64, pages);
                } else {
                    let r = self.b.ins().ireduce(types::I32, pages);
                    self.set(d, ValType::I32, r);
                }
            }
            Op::MemoryGrow { d, n, .. } => {
                let wide = self.mem0_64();
                let nv = self.addr_arg(n, wide);
                let hs = self.helper_sig("grow", &[PTR, types::I64], Some(types::I64));
                let addr = self.info.helpers.memory_grow;
                let ctx = self.ctx;
                let r = self.call_helper(hs, addr, &[ctx, nv]).expect("result");
                self.reload_mem();
                if wide {
                    self.set(d, ValType::I64, r);
                } else {
                    let r = self.b.ins().ireduce(types::I32, r);
                    self.set(d, ValType::I32, r);
                }
            }
            Op::MemoryFill { base, .. } => {
                let wide = self.mem0_64();
                let d = self.addr_arg(base, wide);
                let v = self.get(base + 1, ValType::I32);
                let n = self.addr_arg(base + 2, wide);
                let hs = self.helper_sig(
                    "memory_fill",
                    &[PTR, types::I64, types::I32, types::I64],
                    Some(types::I32),
                );
                let (addr, ctx) = (self.info.helpers.memory_fill, self.ctx);
                let st = self.call_helper(hs, addr, &[ctx, d, v, n]).expect("status");
                self.check(st);
            }
            Op::MemoryCopy { base, .. } => {
                let wide = self.mem0_64();
                let d = self.addr_arg(base, wide);
                let s = self.addr_arg(base + 1, wide);
                let n = self.addr_arg(base + 2, wide);
                let hs = self.helper_sig(
                    "memory_copy",
                    &[PTR, types::I64, types::I64, types::I64],
                    Some(types::I32),
                );
                let (addr, ctx) = (self.info.helpers.memory_copy, self.ctx);
                let st = self.call_helper(hs, addr, &[ctx, d, s, n]).expect("status");
                self.check(st);
            }
            Op::MemoryInit { seg, base, .. } => {
                let wide = self.mem0_64();
                let seg = self.b.ins().iconst(types::I32, i64::from(seg));
                let d = self.addr_arg(base, wide);
                let s = self.get(base + 1, ValType::I32);
                let n = self.get(base + 2, ValType::I32);
                let hs = self.helper_sig(
                    "memory_init",
                    &[PTR, types::I32, types::I64, types::I32, types::I32],
                    Some(types::I32),
                );
                let (addr, ctx) = (self.info.helpers.memory_init, self.ctx);
                let st = self
                    .call_helper(hs, addr, &[ctx, seg, d, s, n])
                    .expect("status");
                self.check(st);
            }
            Op::DataDrop { seg } | Op::ElemDrop { seg } => {
                let hs = self.helper_sig("drop", &[PTR, types::I32], None);
                let addr = if matches!(op, Op::DataDrop { .. }) {
                    self.info.helpers.data_drop
                } else {
                    self.info.helpers.elem_drop
                };
                let s = self.b.ins().iconst(types::I32, i64::from(seg));
                let ctx = self.ctx;
                self.call_helper(hs, addr, &[ctx, s]);
            }
            Op::TableSize { d, tab } => {
                let hs = self.helper_sig("table_size", &[PTR, types::I32], Some(types::I32));
                let t = self.b.ins().iconst(types::I32, i64::from(tab));
                let addr = self.info.helpers.table_size;
                let ctx = self.ctx;
                let r = self.call_helper(hs, addr, &[ctx, t]).expect("size");
                self.set(d, ValType::I32, r);
            }
            Op::TableCopy { dt, st, base } => {
                self.bulk3("table_copy", self.info.helpers.table_copy, &[dt, st], base)
            }
            Op::TableInit { tab, seg, base } => self.bulk3(
                "table_init",
                self.info.helpers.table_init,
                &[tab, seg],
                base,
            ),
            Op::Un { op, d, a } => {
                let (t, rt_) = op.types();
                let x = self.get(a, t);
                let r = self.unop(op, x);
                self.set(d, rt_, r);
            }
            Op::Bin { op, d, a, b } => {
                let (t, rt_) = op.types();
                let x = self.get(a, t);
                let y = self.get(b, t);
                let r = self.binop(op, x, y);
                self.set(d, rt_, r);
            }
            _ => unreachable!("op not compiled: {op:?}"),
        }
    }

    /// A table index operand as an `i32` for the helpers: an `i64` index of
    /// a 64-bit table past `u32::MAX` becomes `u32::MAX` (out of bounds of
    /// any table this implementation allocates).
    fn table_index(&mut self, slot: u32, wide: bool) -> V {
        if !wide {
            return self.get(slot, ValType::I32);
        }
        let v = self.get(slot, ValType::I64);
        let max = self.b.ins().iconst(types::I64, i64::from(u32::MAX));
        let big = self.b.ins().icmp(IntCC::UnsignedGreaterThan, v, max);
        let c = self.b.ins().select(big, max, v);
        self.b.ins().ireduce(types::I32, c)
    }

    /// An address operand as an `i64` (zero-extended for 32-bit memories).
    fn addr_arg(&mut self, slot: u32, wide: bool) -> V {
        if wide {
            self.get(slot, ValType::I64)
        } else {
            let v = self.get(slot, ValType::I32);
            self.b.ins().uextend(types::I64, v)
        }
    }

    /// A helper taking immediates and three i32 operands at `base..`.
    fn bulk3(&mut self, name: &'static str, addr: i64, imms: &[u32], base: u32) {
        let mut params = vec![PTR];
        params.extend(std::iter::repeat_n(types::I32, imms.len() + 3));
        let hs = self.helper_sig(name, &params, Some(types::I32));
        let mut args = vec![self.ctx];
        for &i in imms {
            args.push(self.b.ins().iconst(types::I32, i64::from(i)));
        }
        for k in 0..3 {
            args.push(self.get(base + k, ValType::I32));
        }
        let st = self.call_helper(hs, addr, &args).expect("status");
        self.check(st);
    }

    fn do_return(&mut self) {
        let ft = self.ft.clone();
        if ft.results.len() == 1 {
            let v = self.get(0, ft.results[0]);
            self.b.ins().return_(&[v]);
            return;
        }
        let mut slot = 0;
        for &t in ft.results.iter() {
            let v = self.get(slot, t);
            let ctx = self.ctx;
            store_slot(&mut self.b, v, t, ctx, rt::OFF_RET + 8 * slot as i32);
            slot += t.slots();
        }
        self.b.ins().return_(&[]);
    }

    /// Stores the arguments at `base..` into a stack buffer for a helper;
    /// returns the slot and its address.
    fn spill_args(&mut self, ft: &FuncType, base: u32) -> (cranelift_codegen::ir::StackSlot, V) {
        let n = ft.param_slots().max(ft.result_slots()).max(1);
        let ss = self.b.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            n * 8,
            3,
        ));
        let addr = self.b.ins().stack_addr(PTR, ss, 0);
        let mut slot = base;
        for &t in ft.params.iter() {
            let v = self.get(slot, t);
            store_slot(&mut self.b, v, t, addr, 8 * (slot - base) as i32);
            slot += t.slots();
        }
        (ss, addr)
    }

    fn unspill_results(&mut self, ft: &FuncType, base: u32, ss: cranelift_codegen::ir::StackSlot) {
        let addr = self.b.ins().stack_addr(PTR, ss, 0);
        let mut slot = base;
        for &t in ft.results.iter() {
            let ty = ty_of(t);
            let v = self
                .b
                .ins()
                .load(ty, flags_for(ty), addr, 8 * (slot - base) as i32);
            self.set(slot, t, v);
            slot += t.slots();
        }
    }

    fn call(&mut self, f: u32, base: u32) {
        let ft = self.info.module.func_type(f).expect("function").clone();
        let imported = self.info.imported();
        let direct = f >= imported && self.info.compiled[(f - imported) as usize];
        if !direct {
            self.call_out(f, base, &ft);
            return;
        }
        let d = f - imported;
        let s = match self.sigs.get(&f) {
            Some(s) => *s,
            None => {
                let s = self
                    .b
                    .import_signature(func_signature(self.info.wasm_cc, &ft));
                self.sigs.insert(f, s);
                s
            }
        };
        let funcs = self.b.use_var(self.funcs);
        let callee = self.b.ins().load(PTR, flags(), funcs, (d * 8) as i32);
        if self.info.lazy {
            // For the thunk the entry may still be (see `lazy_thunk`).
            let fi = self.b.ins().iconst(types::I32, i64::from(f));
            self.b.ins().store(flags(), fi, self.ctx, rt::OFF_CALLEE);
        }
        let mut args = vec![self.ctx];
        let mut slot = base;
        for &t in ft.params.iter() {
            args.push(self.get(slot, t));
            slot += t.slots();
        }
        let call = self.b.ins().call_indirect(s, callee, &args);
        let results = self.b.inst_results(call).to_vec();
        self.check_ctx_trap();
        self.reload_mem();
        if ft.results.len() == 1 {
            self.set(base, ft.results[0], results[0]);
        } else {
            let mut slot = base;
            for &t in ft.results.iter() {
                let ty = ty_of(t);
                let off = rt::OFF_RET + 8 * (slot - base) as i32;
                let v = self.b.ins().load(ty, flags_for(ty), self.ctx, off);
                self.set(slot, t, v);
                slot += t.slots();
            }
        }
    }

    /// `call_indirect`: a call through the instance's dispatch cache when
    /// the table entry is a compiled function of this instance the cache
    /// holds for the site's type (see `rt::IndirectCache`), through the
    /// helper (which traps exactly as the spec says, and fills the cache)
    /// otherwise.
    fn call_indirect(&mut self, site: u32, i: u32, base: u32) {
        let s = self.code.indirect[site as usize];
        if s.table == 0 && !s.wide {
            let slow = self.b.create_block();
            let done = self.b.create_block();
            self.b.set_cold_block(slow);
            self.indirect_fast(s.ty, i, base, slow, done);
            self.b.switch_to_block(slow);
            self.indirect_slow(site, i, base);
            self.b.ins().jump(done, &[]);
            self.b.switch_to_block(done);
        } else {
            self.indirect_slow(site, i, base);
        }
    }

    /// The cached path of `call_indirect` through table 0 with type `ty`
    /// (index in slot `i`, arguments at `base`): jumps to `slow` unless the
    /// entry is in bounds and the dispatch cache holds its reference for
    /// `ty`; calls the function and jumps to `done` otherwise.
    fn indirect_fast(&mut self, ty: u32, i: u32, base: u32, slow: Block, done: Block) {
        let ft = self.info.module.types[ty as usize].clone();
        let ctx = self.ctx;
        let idx = self.get(i, ValType::I32);
        let idx = self.b.ins().uextend(types::I64, idx);
        let len = self
            .b
            .ins()
            .load(types::I64, flags(), ctx, rt::OFF_TAB0_LEN);
        let inb = self.b.ins().icmp(IntCC::UnsignedLessThan, idx, len);
        let in_bounds = self.b.create_block();
        self.b.ins().brif(inb, in_bounds, &[], slow, &[]);
        self.b.switch_to_block(in_bounds);
        let tb = self.b.ins().load(PTR, flags(), ctx, rt::OFF_TAB0_BASE);
        let off = self.b.ins().ishl_imm_u(idx, 3);
        let at = self.b.ins().iadd(tb, off);
        let bits = self.b.ins().load(types::I64, flags(), at, 0);
        let cache = self.b.ins().load(PTR, flags(), ctx, rt::OFF_ICACHE);
        let h = self
            .b
            .ins()
            .band_imm_u(bits, (rt::ICACHE_ENTRIES - 1) as i64);
        let h = self.b.ins().ishl_imm_u(h, 4);
        let e = self.b.ins().iadd(cache, h);
        let key = self.b.ins().load(types::I64, flags(), e, 0);
        let same = self.b.ins().icmp(IntCC::Equal, key, bits);
        let hit_ref = self.b.create_block();
        self.b.ins().brif(same, hit_ref, &[], slow, &[]);
        self.b.switch_to_block(hit_ref);
        let tf = self.b.ins().load(types::I64, flags(), e, 8);
        let ety = self.b.ins().ushr_imm_u(tf, 32);
        let ok = self.b.ins().icmp_imm_u(IntCC::Equal, ety, i64::from(ty));
        let hit = self.b.create_block();
        self.b.ins().brif(ok, hit, &[], slow, &[]);
        self.b.switch_to_block(hit);
        // The function index (low half) and its entry in the table of
        // defined functions.
        let f = self.b.ins().ireduce(types::I32, tf);
        let d = self
            .b
            .ins()
            .iadd_imm_s(tf, -i64::from(self.info.imported()));
        let d = self.b.ins().band_imm_u(d, 0xffff_ffff);
        let d = self.b.ins().ishl_imm_u(d, 3);
        let funcs = self.b.use_var(self.funcs);
        let at = self.b.ins().iadd(funcs, d);
        let callee = self.b.ins().load(PTR, flags(), at, 0);
        if self.info.lazy {
            // For the thunk the entry may still be (see `lazy_thunk`).
            self.b.ins().store(flags(), f, ctx, rt::OFF_CALLEE);
        }
        let sig = self.func_sig(u32::MAX - ty, &ft);
        let args = self.call_args(base, &ft);
        let call = self.b.ins().call_indirect(sig, callee, &args);
        let results = self.b.inst_results(call).to_vec();
        self.check_ctx_trap();
        self.reload_mem();
        if ft.results.len() == 1 {
            self.set(base, ft.results[0], results[0]);
        } else {
            let mut slot = base;
            for &t in ft.results.iter() {
                let rty = ty_of(t);
                let off = rt::OFF_RET + 8 * (slot - base) as i32;
                let v = self.b.ins().load(rty, flags_for(rty), self.ctx, off);
                self.set(slot, t, v);
                slot += t.slots();
            }
        }
        self.b.ins().jump(done, &[]);
    }

    /// `call_indirect` through the helper.
    fn indirect_slow(&mut self, site: u32, i: u32, base: u32) {
        let s = self.code.indirect[site as usize];
        let ft = self.info.module.types[s.ty as usize].clone();
        let idx = self.table_index(i, s.wide);
        let buf = self.spill_args(&ft, base);
        let hs = self.helper_sig(
            "call_indirect",
            &[PTR, types::I32, types::I32, types::I32, PTR],
            Some(types::I32),
        );
        let table = self.b.ins().iconst(types::I32, i64::from(s.table));
        let ty = self.b.ins().iconst(types::I32, i64::from(s.ty));
        let addr = self.info.helpers.call_indirect;
        let ctx = self.ctx;
        let st = self
            .call_helper(hs, addr, &[ctx, table, ty, idx, buf.1])
            .expect("status");
        self.check(st);
        self.reload_mem();
        self.unspill_results(&ft, base, buf.0);
    }

    /// The callee and arguments of a direct call of compiled function `f`
    /// with its arguments at `base`.
    fn direct_callee(&mut self, f: u32, base: u32, ft: &FuncType) -> (SigRef, V, Vec<V>) {
        let d = f - self.info.imported();
        let s = self.func_sig(f, ft);
        let funcs = self.b.use_var(self.funcs);
        let callee = self.b.ins().load(PTR, flags(), funcs, (d * 8) as i32);
        if self.info.lazy {
            // For the thunk the entry may still be (see `lazy_thunk`).
            let fi = self.b.ins().iconst(types::I32, i64::from(f));
            self.b.ins().store(flags(), fi, self.ctx, rt::OFF_CALLEE);
        }
        let args = self.call_args(base, ft);
        (s, callee, args)
    }

    /// The signature of compiled functions of the type of function `f`.
    fn func_sig(&mut self, key: u32, ft: &FuncType) -> SigRef {
        match self.sigs.get(&key) {
            Some(s) => *s,
            None => {
                let s = self
                    .b
                    .import_signature(func_signature(self.info.wasm_cc, ft));
                self.sigs.insert(key, s);
                s
            }
        }
    }

    /// The context and the arguments at `base..` of a call of type `ft`.
    fn call_args(&mut self, base: u32, ft: &FuncType) -> Vec<V> {
        let mut args = vec![self.ctx];
        let mut slot = base;
        for &t in ft.params.iter() {
            args.push(self.get(slot, t));
            slot += t.slots();
        }
        args
    }

    /// `return_call` of function `f` with its arguments at `base`: a
    /// compiled callee replaces the frame; others are called through the
    /// call helper and their results returned.
    fn return_call(&mut self, f: u32, base: u32) {
        let ft = self.info.module.func_type(f).expect("function").clone();
        let imported = self.info.imported();
        if f >= imported && self.info.compiled[(f - imported) as usize] {
            let (s, callee, args) = self.direct_callee(f, base, &ft);
            self.b.ins().return_call_indirect(s, callee, &args);
        } else {
            self.call_out(f, base, &ft);
            self.return_from(base);
        }
    }

    /// `return_call_indirect`: tail-calls a compiled function of this
    /// instance, calls any other through the helper and returns its
    /// results.
    fn return_call_indirect(&mut self, site: u32, i: u32, base: u32) {
        let s = self.code.indirect[site as usize];
        let ft = self.info.module.types[s.ty as usize].clone();
        let idx = self.get(i, ValType::I32);
        let hs = self.helper_sig(
            "tail_target",
            &[PTR, types::I32, types::I32, types::I32],
            Some(PTR),
        );
        let table = self.b.ins().iconst(types::I32, i64::from(s.table));
        let ty = self.b.ins().iconst(types::I32, i64::from(s.ty));
        let (addr, ctx) = (self.info.helpers.tail_target, self.ctx);
        let entry = self
            .call_helper(hs, addr, &[ctx, table, ty, idx])
            .expect("entry");
        let tail = self.b.create_block();
        let other = self.b.create_block();
        let generic = self.b.create_block();
        let trapped = self.b.create_block();
        self.b.set_cold_block(trapped);
        let big = self
            .b
            .ins()
            .icmp_imm_u(IntCC::UnsignedGreaterThan, entry, 1);
        self.b.ins().brif(big, tail, &[], other, &[]);
        self.b.switch_to_block(tail);
        let sig = self.func_sig(u32::MAX - s.ty, &ft);
        let args = self.call_args(base, &ft);
        self.b.ins().return_call_indirect(sig, entry, &args);
        self.b.switch_to_block(other);
        self.b.ins().brif(entry, trapped, &[], generic, &[]);
        self.b.switch_to_block(trapped);
        self.return_zero();
        self.b.switch_to_block(generic);
        let buf = self.spill_args(&ft, base);
        let hs = self.helper_sig(
            "call_indirect",
            &[PTR, types::I32, types::I32, types::I32, PTR],
            Some(types::I32),
        );
        let addr = self.info.helpers.call_indirect;
        let st = self
            .call_helper(hs, addr, &[ctx, table, ty, idx, buf.1])
            .expect("status");
        self.check(st);
        self.reload_mem();
        self.unspill_results(&ft, base, buf.0);
        self.return_from(base);
    }

    /// Returns the function's results from slots `base..`.
    fn return_from(&mut self, base: u32) {
        let ft = self.ft.clone();
        if ft.results.len() == 1 {
            let v = self.get(base, ft.results[0]);
            self.b.ins().return_(&[v]);
            return;
        }
        let mut slot = 0;
        for &t in ft.results.iter() {
            let v = self.get(base + slot, t);
            let ctx = self.ctx;
            store_slot(&mut self.b, v, t, ctx, rt::OFF_RET + 8 * slot as i32);
            slot += t.slots();
        }
        self.b.ins().return_(&[]);
    }

    /// Calls function `f` through the call helper (an import, a function
    /// that is not compiled, or one not installed yet).
    fn call_out(&mut self, f: u32, base: u32, ft: &FuncType) {
        let (ss, buf) = self.spill_args(ft, base);
        let hs = self.helper_sig("call", &[PTR, types::I32, PTR], Some(types::I32));
        let fi = self.b.ins().iconst(types::I32, i64::from(f));
        let addr = self.info.helpers.call;
        let ctx = self.ctx;
        let st = self.call_helper(hs, addr, &[ctx, fi, buf]).expect("status");
        self.check(st);
        self.reload_mem();
        self.unspill_results(ft, base, ss);
    }

    fn bool32(&mut self, c: V) -> V {
        self.b.ins().uextend(types::I32, c)
    }

    fn unop(&mut self, op: UnOp, x: V) -> V {
        use UnOp::*;
        let (i32t, i64t, f32t, f64t) = (types::I32, types::I64, types::F32, types::F64);
        match op {
            I32Eqz | I64Eqz => {
                let c = self.b.ins().icmp_imm_s(IntCC::Equal, x, 0);
                self.bool32(c)
            }
            I32Clz | I64Clz => self.b.ins().clz(x),
            I32Ctz | I64Ctz => self.b.ins().ctz(x),
            I32Popcnt | I64Popcnt => self.b.ins().popcnt(x),
            F32Abs | F64Abs => self.b.ins().fabs(x),
            F32Neg | F64Neg => self.b.ins().fneg(x),
            F32Ceil | F64Ceil => self.b.ins().ceil(x),
            F32Floor | F64Floor => self.b.ins().floor(x),
            F32Trunc | F64Trunc => self.b.ins().trunc(x),
            F32Nearest | F64Nearest => self.b.ins().nearest(x),
            F32Sqrt | F64Sqrt => self.b.ins().sqrt(x),
            I32WrapI64 => self.b.ins().ireduce(i32t, x),
            I64ExtendI32S => self.b.ins().sextend(i64t, x),
            I64ExtendI32U => self.b.ins().uextend(i64t, x),
            I32TruncF32S => self.trunc(x, f32t, i32t, true, -2147483648.0, true, 2147483648.0),
            I32TruncF64S => self.trunc(x, f64t, i32t, true, -2147483649.0, false, 2147483648.0),
            I32TruncF32U | I32TruncF64U => {
                let src = if op == I32TruncF32U { f32t } else { f64t };
                self.trunc(x, src, i32t, false, -1.0, false, 4294967296.0)
            }
            I64TruncF32S | I64TruncF64S => {
                let src = if op == I64TruncF32S { f32t } else { f64t };
                self.trunc(
                    x,
                    src,
                    i64t,
                    true,
                    -9223372036854775808.0,
                    true,
                    9223372036854775808.0,
                )
            }
            I64TruncF32U | I64TruncF64U => {
                let src = if op == I64TruncF32U { f32t } else { f64t };
                self.trunc(x, src, i64t, false, -1.0, false, 18446744073709551616.0)
            }
            I32TruncSatF32S | I32TruncSatF64S => self.b.ins().fcvt_to_sint_sat(i32t, x),
            I32TruncSatF32U | I32TruncSatF64U => self.b.ins().fcvt_to_uint_sat(i32t, x),
            I64TruncSatF32S | I64TruncSatF64S => self.b.ins().fcvt_to_sint_sat(i64t, x),
            I64TruncSatF32U | I64TruncSatF64U => self.b.ins().fcvt_to_uint_sat(i64t, x),
            F32ConvertI32S | F32ConvertI64S => self.b.ins().fcvt_from_sint(f32t, x),
            F32ConvertI32U | F32ConvertI64U => self.b.ins().fcvt_from_uint(f32t, x),
            F64ConvertI32S | F64ConvertI64S => self.b.ins().fcvt_from_sint(f64t, x),
            F64ConvertI32U | F64ConvertI64U => self.b.ins().fcvt_from_uint(f64t, x),
            F32DemoteF64 => self.b.ins().fdemote(f32t, x),
            F64PromoteF32 => self.b.ins().fpromote(f64t, x),
            I32ReinterpretF32 => self.b.ins().bitcast(i32t, MemFlagsData::new(), x),
            I64ReinterpretF64 => self.b.ins().bitcast(i64t, MemFlagsData::new(), x),
            F32ReinterpretI32 => self.b.ins().bitcast(f32t, MemFlagsData::new(), x),
            F64ReinterpretI64 => self.b.ins().bitcast(f64t, MemFlagsData::new(), x),
            I32Extend8S | I64Extend8S => {
                let t = if op == I32Extend8S { i32t } else { i64t };
                let n = self.b.ins().ireduce(types::I8, x);
                self.b.ins().sextend(t, n)
            }
            I32Extend16S | I64Extend16S => {
                let t = if op == I32Extend16S { i32t } else { i64t };
                let n = self.b.ins().ireduce(types::I16, x);
                self.b.ins().sextend(t, n)
            }
            I64Extend32S => {
                let n = self.b.ins().ireduce(i32t, x);
                self.b.ins().sextend(i64t, n)
            }
        }
    }

    /// A trapping float-to-int truncation: traps on NaN and outside
    /// `lo .. hi` (`lo` inclusive if `lo_incl`), then converts.
    #[allow(clippy::too_many_arguments)]
    fn trunc(
        &mut self,
        x: V,
        src: Type,
        dst: Type,
        signed: bool,
        lo: f64,
        lo_incl: bool,
        hi: f64,
    ) -> V {
        let nan = self.b.ins().fcmp(FloatCC::Unordered, x, x);
        self.trap_if(nan, Trap::InvalidConversion);
        let (lo_v, hi_v) = if src == types::F32 {
            (
                self.b.ins().f32const(lo as f32),
                self.b.ins().f32const(hi as f32),
            )
        } else {
            (self.b.ins().f64const(lo), self.b.ins().f64const(hi))
        };
        let lo_cc = if lo_incl {
            FloatCC::LessThan
        } else {
            FloatCC::LessThanOrEqual
        };
        let below = self.b.ins().fcmp(lo_cc, x, lo_v);
        let above = self.b.ins().fcmp(FloatCC::GreaterThanOrEqual, x, hi_v);
        let out = self.b.ins().bor(below, above);
        self.trap_if(out, Trap::IntegerOverflow);
        if signed {
            self.b.ins().fcvt_to_sint_sat(dst, x)
        } else {
            self.b.ins().fcvt_to_uint_sat(dst, x)
        }
    }

    fn binop(&mut self, op: BinOp, x: V, y: V) -> V {
        use BinOp::*;
        let icmp = |s: &mut Self, cc: IntCC| {
            let c = s.b.ins().icmp(cc, x, y);
            s.bool32(c)
        };
        let fcmp = |s: &mut Self, cc: FloatCC| {
            let c = s.b.ins().fcmp(cc, x, y);
            s.bool32(c)
        };
        match op {
            I32Eq | I64Eq => icmp(self, IntCC::Equal),
            I32Ne | I64Ne => icmp(self, IntCC::NotEqual),
            I32LtS | I64LtS => icmp(self, IntCC::SignedLessThan),
            I32LtU | I64LtU => icmp(self, IntCC::UnsignedLessThan),
            I32GtS | I64GtS => icmp(self, IntCC::SignedGreaterThan),
            I32GtU | I64GtU => icmp(self, IntCC::UnsignedGreaterThan),
            I32LeS | I64LeS => icmp(self, IntCC::SignedLessThanOrEqual),
            I32LeU | I64LeU => icmp(self, IntCC::UnsignedLessThanOrEqual),
            I32GeS | I64GeS => icmp(self, IntCC::SignedGreaterThanOrEqual),
            I32GeU | I64GeU => icmp(self, IntCC::UnsignedGreaterThanOrEqual),
            F32Eq | F64Eq => fcmp(self, FloatCC::Equal),
            F32Ne | F64Ne => fcmp(self, FloatCC::NotEqual),
            F32Lt | F64Lt => fcmp(self, FloatCC::LessThan),
            F32Gt | F64Gt => fcmp(self, FloatCC::GreaterThan),
            F32Le | F64Le => fcmp(self, FloatCC::LessThanOrEqual),
            F32Ge | F64Ge => fcmp(self, FloatCC::GreaterThanOrEqual),
            I32Add | I64Add => self.b.ins().iadd(x, y),
            I32Sub | I64Sub => self.b.ins().isub(x, y),
            I32Mul | I64Mul => self.b.ins().imul(x, y),
            I32DivS | I64DivS => {
                let z = self.b.ins().icmp_imm_s(IntCC::Equal, y, 0);
                self.trap_if(z, Trap::DivideByZero);
                let min = if op == I32DivS {
                    i64::from(i32::MIN)
                } else {
                    i64::MIN
                };
                let a = self.b.ins().icmp_imm_s(IntCC::Equal, x, min);
                let b = self.b.ins().icmp_imm_s(IntCC::Equal, y, -1);
                let ov = self.b.ins().band(a, b);
                self.trap_if(ov, Trap::IntegerOverflow);
                self.b.ins().sdiv(x, y)
            }
            I32DivU | I64DivU => {
                let z = self.b.ins().icmp_imm_s(IntCC::Equal, y, 0);
                self.trap_if(z, Trap::DivideByZero);
                self.b.ins().udiv(x, y)
            }
            I32RemS | I64RemS => {
                let z = self.b.ins().icmp_imm_s(IntCC::Equal, y, 0);
                self.trap_if(z, Trap::DivideByZero);
                // x % -1 == 0 (also for the minimum, where `srem` would
                // overflow).
                let m1 = self.b.ins().icmp_imm_s(IntCC::Equal, y, -1);
                let yt = self.b.func.dfg.value_type(y);
                let one = self.b.ins().iconst(yt, 1);
                let ys = self.b.ins().select(m1, one, y);
                self.b.ins().srem(x, ys)
            }
            I32RemU | I64RemU => {
                let z = self.b.ins().icmp_imm_s(IntCC::Equal, y, 0);
                self.trap_if(z, Trap::DivideByZero);
                self.b.ins().urem(x, y)
            }
            I32And | I64And => self.b.ins().band(x, y),
            I32Or | I64Or => self.b.ins().bor(x, y),
            I32Xor | I64Xor => self.b.ins().bxor(x, y),
            I32Shl | I64Shl => self.b.ins().ishl(x, y),
            I32ShrS | I64ShrS => self.b.ins().sshr(x, y),
            I32ShrU | I64ShrU => self.b.ins().ushr(x, y),
            I32Rotl | I64Rotl => self.b.ins().rotl(x, y),
            I32Rotr | I64Rotr => self.b.ins().rotr(x, y),
            F32Add | F64Add => self.b.ins().fadd(x, y),
            F32Sub | F64Sub => self.b.ins().fsub(x, y),
            F32Mul | F64Mul => self.b.ins().fmul(x, y),
            F32Div | F64Div => self.b.ins().fdiv(x, y),
            F32Min | F64Min => self.b.ins().fmin(x, y),
            F32Max | F64Max => self.b.ins().fmax(x, y),
            F32Copysign | F64Copysign => self.b.ins().fcopysign(x, y),
        }
    }
}
