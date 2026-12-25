//! The template baseline (design-template-baseline.md, stage S2): one
//! forward pass over the bytecode that writes machine code directly, with
//! fixed registers, no IR and no register allocation, behind T1's
//! contract (§4). Every non-trivial operation is a call through the
//! helper table, whose entries are the `rt.rs` helpers or the shared stubs
//! of `codegen::stubs` (same signatures).
//!
//! * [`masm`]: the emitter interface; [`x64`] and [`a64`]: our own
//!   encoders (owner's Q2) behind it.
//! * [`templates`]: the translation, generic over [`masm::Masm`].
//! * This module: the knobs, the helper table, and `Inner::compile_tpl`,
//!   which compiles synchronously on the JavaScript thread (Q3) and
//!   installs through the JIT's module (our arena, Q7).
//!
//! Knobs: `OXJS_TPL=1` (off by default), `OXJS_TPL_SYNC_MAX=<insns>`
//! (larger functions stay with the Cranelift baseline),
//! `OXJS_TPL_DUMP=<name>` (bytecode and operation listing),
//! `OXJS_JIT_STUBS=0` (the table holds the plain helpers),
//! `OXJS_JIT_TRACE=<file>` (the leader trace, both baselines).

// Executed from stage S4 on; encoded and tested from S2 (Q9).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod a64;
pub(crate) mod masm;
pub(crate) mod templates;
pub(crate) mod x64;

#[cfg(test)]
mod tests;

use cranelift_module::Module;
use oxide_js_bytecode::code::CodeBlock;
use std::time::{Duration, Instant};

use crate::codegen::stubs::{BIN_OPS, ENV_DEPTHS, RHS_KINDS, StubTable, UN_OPS};
use crate::{Inner, codegen, jitmap, rt, stats_compiled, stats_enabled, stats_line};

/// The helper table's entries (indices; the table is an array of
/// addresses, `call [table + 8 * entry]`).
pub(crate) mod entry {
    use oxide_js_bytecode::code::{BinOp, UnOp};

    pub(crate) const EXEC: u32 = 0;
    pub(crate) const EXEC_LIGHT: u32 = 1;
    pub(crate) const FOR_IN_NEXT: u32 = 2;
    pub(crate) const CALL: u32 = 3;
    pub(crate) const SAFEPOINT: u32 = 4;
    pub(crate) const TRUTHY: u32 = 5;
    pub(crate) const TIER_UP: u32 = 6;
    pub(crate) const TRACE: u32 = 7;
    pub(crate) const GET_NAMED: u32 = 8;
    pub(crate) const SET_NAMED: u32 = 9;
    pub(crate) const GET_KEYED: u32 = 10;
    pub(crate) const SET_KEYED: u32 = 11;
    pub(crate) const LDA_GLOBAL: u32 = 12;
    pub(crate) const STA_GLOBAL: u32 = 13;
    /// Environment accesses deeper than the stubs go (the helpers).
    pub(crate) const LDA_ENV: u32 = 14;
    pub(crate) const STA_ENV: u32 = 15;
    /// `LdaEnv` of depth `d` < `ENV_DEPTHS`: `LDA_ENV0 + d`.
    pub(crate) const LDA_ENV0: u32 = 16;
    pub(crate) const STA_ENV0: u32 = LDA_ENV0 + super::ENV_DEPTHS as u32;
    /// Binary operator `BIN_OPS[i]` with right operand kind `k`:
    /// `BINARY0 + RHS_KINDS * i + k`.
    pub(crate) const BINARY0: u32 = STA_ENV0 + super::ENV_DEPTHS as u32;
    /// Unary operator `UN_OPS[i]`: `UNARY0 + i`.
    pub(crate) const UNARY0: u32 = BINARY0 + (super::RHS_KINDS * super::BIN_OPS.len()) as u32;
    /// `h_define_named_fast` (`(ctx, register address, site, layout)`,
    /// nonzero when done).
    pub(crate) const DEFINE_NAMED_FAST: u32 = UNARY0 + super::UN_OPS.len() as u32;
    /// `h_light` (`(ctx, operation, x, y, pc)`, the next pc or an exit
    /// code; `oxide_js_vm::jit::light_op`).
    pub(crate) const LIGHT: u32 = DEFINE_NAMED_FAST + 1;
    /// `h_get_arg_keyed` (as `EXEC`).
    pub(crate) const GET_ARG_KEYED: u32 = LIGHT + 1;
    /// `h_iter` (as `EXEC`).
    pub(crate) const ITER: u32 = GET_ARG_KEYED + 1;
    /// The table's length.
    pub(crate) const COUNT: u32 = ITER + 1;

    /// The right operand kinds of a binary entry (`codegen::stubs`).
    pub(crate) const RHS_ACC: u32 = 0;
    pub(crate) const RHS_REG: u32 = 1;
    pub(crate) const RHS_IMM: u32 = 2;

    /// The entry of `LdaEnv` (`store` false) or `StaEnv` of depth `d`.
    pub(crate) fn env(store: bool, d: u32) -> u32 {
        match (store, (d as usize) < super::ENV_DEPTHS) {
            (false, true) => LDA_ENV0 + d,
            (true, true) => STA_ENV0 + d,
            (false, false) => LDA_ENV,
            (true, false) => STA_ENV,
        }
    }

    /// The entry of binary operator `op` with right operand kind `k`, if
    /// it has a stub (others go through `h_exec`).
    pub(crate) fn binary(op: BinOp, k: u32) -> Option<u32> {
        let i = super::BIN_OPS.iter().position(|&o| o == op)?;
        Some(BINARY0 + (super::RHS_KINDS * i) as u32 + k)
    }

    /// The entry of unary operator `op`, if it has a stub.
    pub(crate) fn unary(op: UnOp) -> Option<u32> {
        let i = super::UN_OPS.iter().position(|&o| o == op)?;
        Some(UNARY0 + i as u32)
    }
}

fn env_flag(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string())
}

/// `OXJS_TPL`: compile baseline code with the template baseline. On by
/// default (x86-64 only; callers check the architecture) since S3's quiet
/// re-run (design-template-baseline.md §15.10); `OXJS_TPL=0` turns it off.
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_flag("OXJS_TPL").is_none_or(|v| v != "0"))
}

/// `OXJS_TPL_SYNC_MAX`: the largest function (bytecode instructions)
/// compiled synchronously by the template baseline; larger ones go to the
/// Cranelift baseline on a worker (design-template-baseline.md §9.1, Q3).
pub(crate) fn sync_max() -> usize {
    static MAX: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *MAX.get_or_init(|| {
        env_flag("OXJS_TPL_SYNC_MAX")
            .and_then(|v| v.parse().ok())
            .unwrap_or(4000)
    })
}

/// The tier-up threshold of a function of `insns` instructions when the
/// template baseline compiles baseline code (design-template-baseline.md
/// §9.2): the VM's `threshold`, lowered to `OXJS_TPL_THRESHOLD` if that is
/// set and smaller, and scaled with the size unless `OXJS_TPL_SCALE=0`.
/// The scaling's stated reason is the Cranelift baseline's compile cost,
/// but it also lengthens the interpreter's feedback window (from a quarter
/// of the threshold on) that the optimizing tier speculates from: without
/// it, `opt_differential_fuzz_dense_loops` sees no dense-loop speculation.
/// Both are measurements for the owner (§15.9).
pub(crate) fn tier_up_threshold(threshold: u32, insns: usize) -> u32 {
    static KNOBS: std::sync::OnceLock<(bool, Option<u32>)> = std::sync::OnceLock::new();
    let &(scale, low) = KNOBS.get_or_init(|| {
        (
            env_flag("OXJS_TPL_SCALE").is_none_or(|v| v != "0"),
            env_flag("OXJS_TPL_THRESHOLD").and_then(|v| v.parse().ok()),
        )
    });
    let t = low.map_or(threshold, |l| threshold.min(l));
    if scale {
        oxide_js_vm::jit::tier_up_threshold(t, insns)
    } else {
        t
    }
}

/// `OXJS_TPL_LARGE=0`: functions above [`sync_max`] are compiled by the
/// Cranelift baseline (S2's behaviour) instead of the template baseline on
/// a worker.
fn large_wanted() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_flag("OXJS_TPL_LARGE").is_none_or(|v| v != "0"))
}

/// `OXJS_JIT_STUBS=0`: the helper table holds the plain helpers (the
/// helpers-only check mode, Q5); otherwise it holds the stubs.
fn stubs_wanted() -> bool {
    env_flag("OXJS_JIT_STUBS").is_none_or(|v| v != "0")
}

/// `OXJS_TPL_DUMP=<name>`: the listing of functions of that name.
fn dump_requested(name: &str) -> bool {
    static NAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NAME.get_or_init(|| env_flag("OXJS_TPL_DUMP"))
        .as_deref()
        .is_some_and(|n| n == name || n == "*")
}

/// The template baseline's state in one JIT.
pub(crate) struct State {
    /// Per-JIT override of [`enabled`] and of the stubs (tests).
    pub(crate) forced: Option<bool>,
    pub(crate) forced_stubs: Option<bool>,
    /// Per-JIT override of [`sync_max`] (tests).
    pub(crate) forced_sync_max: Option<usize>,
    /// The helper table (compiled code embeds its address; it lives as
    /// long as the JIT). Built on first use.
    table: Option<Box<[i64]>>,
    /// The stubs installed for the table (if any).
    stubs: Option<StubTable>,
    /// Per table entry: whether it holds a stub.
    is_stub: Vec<bool>,
    /// Statistics (`OXJS_JIT_STATS`): synchronous compilations, and
    /// functions queued for a worker.
    funcs: usize,
    queued: usize,
    insns: usize,
    bytes: usize,
    emit: Duration,
    install: Duration,
    failed: usize,
    /// Compilations waiting for the shared stubs' build (see
    /// [`Inner::defer_tpl`]).
    deferred: Vec<Deferred>,
}

/// A template compilation put off until the stubs exist: its index has
/// been handed out (the function keeps running in the interpreter until
/// [`Inner::tpl_deferred`] installs the code).
pub(crate) struct Deferred {
    index: u32,
    src: codegen::Source,
    plan: Plan,
    name: String,
    insns: usize,
}

impl State {
    pub(crate) fn new() -> State {
        State {
            forced: None,
            forced_stubs: None,
            forced_sync_max: None,
            table: None,
            stubs: None,
            is_stub: Vec::new(),
            funcs: 0,
            queued: 0,
            insns: 0,
            bytes: 0,
            emit: Duration::ZERO,
            install: Duration::ZERO,
            failed: 0,
            deferred: Vec::new(),
        }
    }

    /// The stubs installed for the table (if any).
    pub(crate) fn stubs(&self) -> Option<StubTable> {
        self.stubs
    }

    /// Whether the template baseline is on with the stubs in its table.
    pub(crate) fn stubs_on(&self) -> bool {
        cfg!(target_arch = "x86_64")
            && self.forced.unwrap_or_else(enabled)
            && self.forced_stubs.unwrap_or_else(stubs_wanted)
    }

    /// Whether the template baseline is on (on this host).
    pub(crate) fn on(&self) -> bool {
        cfg!(target_arch = "x86_64") && self.forced.unwrap_or_else(enabled)
    }

    /// Whether functions of `insns` instructions are compiled by the
    /// template baseline: up to [`sync_max`] synchronously, above on a
    /// worker unless `OXJS_TPL_LARGE=0` leaves them to the Cranelift
    /// baseline.
    pub(crate) fn wanted(&self, insns: usize) -> bool {
        self.on() && (insns <= self.sync_max() || large_wanted())
    }

    /// [`sync_max`] or the JIT's override.
    pub(crate) fn sync_max(&self) -> usize {
        self.forced_sync_max.unwrap_or_else(sync_max)
    }
}

impl Drop for State {
    fn drop(&mut self) {
        rt::trace_flush();
        if self.funcs + self.queued == 0 || !stats_enabled() {
            return;
        }
        let per = |d: Duration| d.as_secs_f64() * 1e6 / self.insns.max(1) as f64;
        stats_line(&format!(
            "oxjs-jit-stats: tpl: {} functions, {} insns, {} bytes ({:.1} B/insn), emit {:.3} us/insn, install {:.3} us/insn, total {:.3} us/insn ({:.1} us per function), {} failed, {} queued for a worker",
            self.funcs,
            self.insns,
            self.bytes,
            self.bytes as f64 / self.insns.max(1) as f64,
            per(self.emit),
            per(self.install),
            per(self.emit + self.install),
            (self.emit + self.install).as_secs_f64() * 1e6 / self.funcs.max(1) as f64,
            self.failed,
            self.queued,
        ));
    }
}

impl Inner {
    /// Installs the shared stubs for the template baseline's table (if
    /// `OXJS_JIT_STUBS` is not `0` and objects are read in place), unless
    /// the Cranelift baseline installed them already.
    fn tpl_stubs(&mut self) -> Option<StubTable> {
        let want = self.tpl.forced_stubs.unwrap_or_else(stubs_wanted);
        if !want {
            return None;
        }
        if self.helpers.stubs.call != 0 {
            return Some(self.helpers.stubs);
        }
        let o = self.layout.as_deref().copied()?;
        let set = codegen::stubs::stubs(&o)?;
        let jit_id = self.jit_id;
        let m = self.module()?;
        let cc = m.call_conv;
        let mut ids = Vec::new();
        for (k, bytes, align) in &set.code {
            let id = m.module.declare_anonymous_function(&k.signature(cc)).ok()?;
            m.module
                .define_function_bytes(id, *align, bytes, &[])
                .ok()?;
            ids.push((*k, id, bytes.len()));
        }
        m.module.finalize_definitions().ok()?;
        let mut table = StubTable {
            vector_saved: set.vector_saved,
            ..Default::default()
        };
        for (k, id, len) in ids {
            let entry = m.module.get_finalized_function(id);
            table.set(k, entry as i64);
            if jitmap::enabled() {
                jitmap::line(format_args!(
                    "stub\t{jit_id}\t{}\t{:x}\t{len}",
                    k.name(),
                    entry as usize
                ));
            }
        }
        Some(table)
    }

    /// The helper table's address, built on first use.
    fn tpl_table(&mut self) -> u64 {
        if self.tpl.table.is_none() {
            let stubs = self.tpl_stubs();
            if stubs.is_none() {
                self.seal();
            }
            self.tpl.stubs = stubs;
            let h = self.helpers;
            let s = stubs.unwrap_or_default();
            let mut t = vec![0i64; entry::COUNT as usize];
            let mut is_stub = vec![false; entry::COUNT as usize];
            // Entry `e`: the stub if there is one, else the helper.
            let mut set = |e: u32, stub: i64, helper: i64| {
                t[e as usize] = if stub != 0 { stub } else { helper };
                is_stub[e as usize] = stub != 0;
            };
            set(entry::EXEC, 0, h.exec);
            set(entry::EXEC_LIGHT, 0, h.exec_light);
            set(entry::FOR_IN_NEXT, 0, h.for_in_next);
            set(entry::GET_ARG_KEYED, 0, h.get_arg_keyed);
            set(entry::ITER, 0, h.iter);
            set(entry::CALL, s.call, h.call);
            set(entry::SAFEPOINT, 0, h.safepoint);
            set(entry::TRUTHY, 0, h.truthy);
            set(entry::TIER_UP, 0, h.tier_up);
            set(entry::TRACE, 0, rt::trace_helper());
            set(entry::GET_NAMED, s.get_named, h.get_named);
            set(entry::SET_NAMED, s.set_named, h.set_named);
            set(entry::GET_KEYED, s.get_keyed, h.get_keyed);
            set(entry::SET_KEYED, s.set_keyed, h.set_keyed);
            set(entry::LDA_GLOBAL, s.lda_global, h.lda_global);
            set(entry::STA_GLOBAL, s.sta_global, h.sta_global);
            set(entry::DEFINE_NAMED_FAST, 0, h.define_named_fast);
            set(entry::LIGHT, 0, h.light);
            set(entry::LDA_ENV, 0, h.lda_env);
            set(entry::STA_ENV, 0, h.sta_env);
            for d in 0..ENV_DEPTHS {
                set(entry::LDA_ENV0 + d as u32, s.lda_env[d], h.lda_env);
                set(entry::STA_ENV0 + d as u32, s.sta_env[d], h.sta_env);
            }
            // Operators have stubs only (the helpers' signature is
            // `h_exec`'s): without them the entries stay 0 and the
            // templates call `h_exec` (`Input::ops`).
            for (i, row) in s.binary.iter().enumerate() {
                for (k, &a) in row.iter().enumerate() {
                    set(entry::BINARY0 + (RHS_KINDS * i + k) as u32, a, 0);
                }
            }
            for (i, &a) in s.unary.iter().enumerate() {
                set(entry::UNARY0 + i as u32, a, 0);
            }
            self.tpl.table = Some(t.into_boxed_slice());
            self.tpl.is_stub = is_stub;
        }
        self.tpl.table.as_ref().map_or(0, |t| t.as_ptr() as u64)
    }

    /// Compiles `code` (function `index`, declared as `id`, its `src`,
    /// constant pool, call sites and optimizing-tier slot address `slot`)
    /// with the template baseline: synchronously up to
    /// [`sync_max`] instructions (§9.1, Q3), on a worker above if the JIT
    /// compiles in the background (`Inner::poll` installs it). `None` if it
    /// cannot (the function stays interpreted).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn compile_tpl(
        &mut self,
        code: &CodeBlock,
        src: codegen::Source,
        index: u32,
        id: cranelift_module::FuncId,
        pool: Box<[oxide_js_vm::value::RawValue]>,
        calls: Box<[rt::CallSite]>,
        data: codegen::Data,
    ) -> Option<u32> {
        let name = code.name.to_rust_string();
        let dump = dump_requested(&name);
        // The first compilations of a JIT while the process's stubs are
        // still being built (a renderer's start) wait for them without
        // blocking: the table embeds them for good.
        if self.tpl.table.is_none()
            && self.background
            && !dump
            && self.layout.is_some()
            && self.tpl.forced_stubs.unwrap_or_else(stubs_wanted)
            && codegen::stubs::building()
        {
            let plan = self.tpl_plan(code, 0, &pool, &calls, &data);
            return self.defer_tpl(code, src, index, id, pool, calls, plan, name);
        }
        // The table (and the stubs it holds) is built once per JIT, not
        // counted per function (`stubs built` has its own stats line).
        let table = self.tpl_table();
        let start = Instant::now();
        let plan = self.tpl_plan(code, table, &pool, &calls, &data);
        if code.insns.len() > self.tpl.sync_max() && self.background && !dump {
            return self.submit_tpl(code, src, index, id, pool, calls, data, plan);
        }
        let out = plan.emit(&src, dump);
        let emitted = Instant::now();
        let Some((bytes, listing)) = out else {
            self.tpl.failed += 1;
            return None;
        };
        if let Some(l) = listing {
            eprintln!("; oxide-js-jit tpl: {name} ({} bytes)\n{l}", bytes.len());
        }
        let m = self.module()?;
        if m.module.define_function_bytes(id, 16, &bytes, &[]).is_err()
            || m.module.finalize_definitions().is_err()
        {
            self.seal();
            self.tpl.failed += 1;
            return None;
        }
        let entry = m.module.get_finalized_function(id);
        let done = Instant::now();
        let st = &mut self.tpl;
        st.funcs += 1;
        st.insns += code.insns.len();
        st.bytes += bytes.len();
        st.emit += emitted - start;
        st.install += done - emitted;
        if let Some(f) = self.stats.as_mut().and_then(|s| s.last_mut()) {
            f.time = done - start;
            f.bytes = bytes.len();
            f.clif = 0;
            stats_compiled("tpl", f.insns, f.time, f.bytes, 0, &f.name);
        }
        jitmap::code(self.jit_id, index, "tpl", entry, bytes.len());
        self.funcs.push(entry);
        self.ids.push(id);
        self.failed.push(false);
        self.pools.push(pool);
        self.calls.push(calls);
        self.insns += code.insns.len();
        Some(index)
    }

    /// The [`Plan`] of `code` with helper table `table` (`0`: filled in
    /// later, see [`Inner::tpl_deferred`]).
    fn tpl_plan(
        &self,
        code: &CodeBlock,
        table: u64,
        pool: &[oxide_js_vm::value::RawValue],
        calls: &[rt::CallSite],
        data: &codegen::Data,
    ) -> Plan {
        Plan {
            ics: (code.ics.as_ptr() as usize, code.ics.len()),
            keyed: (code.keyed.as_ptr() as usize, code.keyed.len()),
            pool: pool.as_ptr() as u64,
            calls: calls.as_ptr() as u64,
            slot: data.slot as u64,
            table,
            ops: self.tpl.stubs.is_some(),
            stubs: self.tpl.is_stub.clone(),
            vector_saved: self.tpl.stubs.map(|s| s.vector_saved),
            layout: self
                .layout
                .as_deref()
                .map_or(0, |o| std::ptr::from_ref(o) as u64),
            ic_kinds: code
                .ics
                .iter()
                .map(|s| oxide_js_vm::ic::head_kind(s.0[0].get()))
                .collect(),
            trace: rt::trace_enabled(),
            int32: oxide_js_vm::value::int32_words(),
        }
    }

    /// Hands out `index` for `code` now and compiles it once the stubs
    /// exist ([`Inner::tpl_deferred`], from [`Inner::poll`]).
    #[allow(clippy::too_many_arguments)]
    fn defer_tpl(
        &mut self,
        code: &CodeBlock,
        src: codegen::Source,
        index: u32,
        id: cranelift_module::FuncId,
        pool: Box<[oxide_js_vm::value::RawValue]>,
        calls: Box<[rt::CallSite]>,
        plan: Plan,
        name: String,
    ) -> Option<u32> {
        self.tpl.deferred.push(Deferred {
            index,
            src,
            plan,
            name,
            insns: code.insns.len(),
        });
        self.tpl.queued += 1;
        self.funcs.push(std::ptr::null());
        if self.stats.is_some() {
            let i = index as usize;
            self.submitted.resize(i + 1, None);
            self.submitted[i] = Some(Instant::now());
        }
        self.ids.push(id);
        self.failed.push(false);
        self.pools.push(pool);
        self.calls.push(calls);
        self.pending += 1;
        self.insns += code.insns.len();
        Some(index)
    }

    /// Compiles the template compilations put off for the stubs
    /// ([`Inner::defer_tpl`]) once the stubs' build ended.
    pub(crate) fn tpl_deferred(&mut self) {
        if self.tpl.deferred.is_empty() || codegen::stubs::building() {
            return;
        }
        let table = self.tpl_table();
        let ops = self.tpl.stubs.is_some();
        let stubs = self.tpl.is_stub.clone();
        let vector_saved = self.tpl.stubs.map(|s| s.vector_saved);
        let jobs = std::mem::take(&mut self.tpl.deferred);
        self.pending = self.pending.saturating_sub(jobs.len());
        let mut defined = Vec::new();
        for mut d in jobs {
            d.plan.table = table;
            d.plan.ops = ops;
            d.plan.stubs.clone_from(&stubs);
            d.plan.vector_saved = vector_saved;
            let start = Instant::now();
            let i = d.index as usize;
            let id = self.ids[i];
            let ok = match (d.plan.emit(&d.src, false), self.module()) {
                (Some((bytes, _)), Some(m)) => m
                    .module
                    .define_function_bytes(id, 16, &bytes, &[])
                    .is_ok()
                    .then_some(bytes.len()),
                _ => None,
            };
            match ok {
                Some(len) => defined.push((i, len, start.elapsed(), d.name, d.insns)),
                None => {
                    self.failed[i] = true;
                    self.tpl.failed += 1;
                }
            }
        }
        if defined.is_empty() {
            self.seal();
            return;
        }
        let ids: Vec<_> = defined.iter().map(|d| self.ids[d.0]).collect();
        let Some(m) = self.module() else {
            return;
        };
        if m.module.finalize_definitions().is_err() {
            self.seal();
            for (i, ..) in defined {
                self.failed[i] = true;
            }
            return;
        }
        let entries: Vec<_> = ids
            .into_iter()
            .map(|id| m.module.get_finalized_function(id))
            .collect();
        for ((i, len, time, name, insns), entry) in defined.into_iter().zip(entries) {
            self.funcs[i] = entry;
            let st = &mut self.tpl;
            st.funcs += 1;
            st.insns += insns;
            st.bytes += len;
            st.emit += time;
            if let Some(f) = self.stats.as_mut().and_then(|s| s.get_mut(i)) {
                f.time = time;
                f.bytes = len;
                stats_compiled("tpl", insns, time, len, 0, &name);
            }
            jitmap::code(self.jit_id, i as u32, "tpl", entry, len);
        }
    }

    /// Queues the template compilation of a large function (§9.1) like a
    /// background baseline job; compiles it here if no worker runs.
    #[allow(clippy::too_many_arguments)]
    fn submit_tpl(
        &mut self,
        code: &CodeBlock,
        src: codegen::Source,
        index: u32,
        id: cranelift_module::FuncId,
        pool: Box<[oxide_js_vm::value::RawValue]>,
        calls: Box<[rt::CallSite]>,
        data: codegen::Data,
        plan: Plan,
    ) -> Option<u32> {
        let m = self.module()?;
        let call_conv = m.call_conv;
        let config = m.module.target_config();
        let job = Box::new(crate::worker::Job {
            src,
            sig: codegen::entry_signature(call_conv),
            data,
            helpers: self.helpers,
            fast: false,
            call_conv,
            config,
            index,
            jit: self.jit_id,
            reply: self.done_tx.clone(),
            plan: None,
            ir_opt: false,
            submitted: Instant::now(),
            owner: self.alive.clone(),
            ticket: None,
            tpl: Some(Box::new(plan)),
        });
        match crate::worker::submit(job) {
            Ok(_) => {
                self.tpl.queued += 1;
                self.funcs.push(std::ptr::null());
                if self.stats.is_some() {
                    let i = index as usize;
                    self.submitted.resize(i + 1, None);
                    self.submitted[i] = Some(Instant::now());
                }
                self.ids.push(id);
                self.failed.push(false);
                self.pools.push(pool);
                self.calls.push(calls);
                self.pending += 1;
                self.insns += code.insns.len();
                Some(index)
            }
            Err(job) => {
                // No worker thread: compile here from now on.
                self.background = false;
                let job = *job;
                let data = job.data;
                self.compile_tpl(code, job.src, index, id, pool, calls, data)
            }
        }
    }
}

/// What a template compilation needs besides the code (`codegen::Source`):
/// the addresses the code embeds and what the JIT's thread read of the
/// VM's state. Owned, so that a worker can run it (§9.1).
pub(crate) struct Plan {
    ics: (usize, usize),
    keyed: (usize, usize),
    pool: u64,
    calls: u64,
    slot: u64,
    table: u64,
    ops: bool,
    stubs: Vec<bool>,
    /// The Windows callee-saved vector registers the stubs write (`None`:
    /// no stubs).
    vector_saved: Option<u16>,
    layout: u64,
    ic_kinds: Vec<u8>,
    trace: bool,
    int32: bool,
}

impl Plan {
    /// The machine code of `src` (and its listing with `dump`); `None` if
    /// the translation failed.
    pub(crate) fn emit(
        &self,
        src: &codegen::Source,
        dump: bool,
    ) -> Option<(Vec<u8>, Option<String>)> {
        let input = templates::Input {
            insns: &src.insns,
            handlers: &src.handlers,
            consts: &src.consts,
            ics: self.ics,
            keyed: self.keyed,
            pool: self.pool,
            calls: self.calls,
            slot: self.slot,
            table: self.table,
            ops: self.ops,
            stubs: &self.stubs,
            layout: self.layout,
            ic_kinds: &self.ic_kinds,
            trace: self.trace,
            int32: self.int32,
        };
        let m = x64::X64::new(x64::Abi::host(), dump, src.insns.len() * 48 + 256);
        let m = match self.vector_saved {
            Some(v) => m.with_stubs(v),
            None => m,
        };
        templates::translate(m, &input)
    }
}
