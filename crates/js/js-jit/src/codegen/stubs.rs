//! Shared stubs (design-template-baseline.md §7.2, stage S1): the inline
//! fast paths of the instructions that dominate the baseline's Cranelift
//! IR (`Call`, `GetNamed`, `SetNamed`, `GetKeyed`, `SetKeyed`, `LdaEnv`,
//! `StaEnv`), compiled once per process from the same `Tx` emitters as the
//! inline code, as functions with the signature of the helper they stand
//! in front of. The baseline calls a stub where it would otherwise inline
//! those paths (`OXJS_JIT_STUBS=1`), which cuts its IR per instruction; a
//! stub's misses end in the same VM helper as the inline code's.
//!
//! A stub is emitted by [`Tx::emit`]'s emitters under [`Driver::Stub`]:
//! the operands that the inline code has as constants (the object and key
//! registers, the name, the site, the pc) are the stub's parameters, a
//! continuation with the next instruction returns `pc + 1`, and the VM
//! helper's result is returned as it is (the caller resumes from it, as
//! after the helper itself). Where an emitter chooses by a compile-time
//! value the stub chooses at run time (the site's kind for named
//! accesses); where the value is small and bounded there is one stub per
//! value (the environment depth, 0..=8). Feedback is not used: a stub has
//! every path.
//!
//! The stubs embed no per-JIT address (helpers are process-wide, the object
//! layout's address is a process-wide copy), so their bytes are built once
//! (`stubs()`) and copied into each JIT's executable memory.

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{BlockArg, Function, InstBuilder, Signature, UserFuncName};
use cranelift_codegen::ir::{Value as V, types};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::FunctionBuilderContext;
use oxide_js_bytecode::code::{BinOp, Insn, UnOp};
use oxide_js_vm::ic::kind;

use super::{Data, Driver, PTR, Rhs, STUB_A, STUB_B, Source, StubCont, Tx, mem, sig};
use crate::rt::{self, Helpers, ObjLayout};

/// Environment depths with a stub of their own (`LdaEnv` / `StaEnv`;
/// deeper ones call the helper, as the inline code does).
pub(crate) const ENV_DEPTHS: usize = 9;

/// The binary operators with stubs (the template baseline's; T1 keeps
/// its inline arithmetic): `Exp` goes to the VM in both baselines,
/// `InstanceOf` and `In` through `h_binary_fast` first.
pub(crate) const BIN_OPS: [BinOp; 21] = [
    BinOp::Add,
    BinOp::Sub,
    BinOp::Mul,
    BinOp::Div,
    BinOp::Rem,
    BinOp::BitAnd,
    BinOp::BitOr,
    BinOp::BitXor,
    BinOp::Shl,
    BinOp::Shr,
    BinOp::UShr,
    BinOp::Eq,
    BinOp::NotEq,
    BinOp::StrictEq,
    BinOp::StrictNotEq,
    BinOp::Lt,
    BinOp::Gt,
    BinOp::LtEq,
    BinOp::GtEq,
    // `Vm::jit_binary_prim`'s `instanceof` (no inline path).
    BinOp::InstanceOf,
    // Its `in` on ordinary objects (no inline path either).
    BinOp::In,
];

/// The unary operators with stubs (those `Tx::unary` has inline paths
/// for; `typeof`'s site parameter is the function's `typeof` names).
pub(crate) const UN_OPS: [UnOp; 9] = [
    UnOp::TypeOf,
    UnOp::Inc,
    UnOp::Dec,
    UnOp::Neg,
    UnOp::Plus,
    UnOp::ToNumeric,
    UnOp::BitNot,
    UnOp::Not,
    UnOp::ToPropertyKey,
];

/// The right operand kinds of a binary stub: the accumulator
/// (`Binary`), a register (`BinaryReg`), an immediate (`BinaryInt`).
pub(crate) const RHS_KINDS: usize = 3;

/// What a stub implements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StubKind {
    GetNamed,
    SetNamed,
    GetKeyed,
    SetKeyed,
    LdaEnv(u32),
    StaEnv(u32),
    Call,
    /// `LdaGlobal` / `StaGlobal`: `(ctx, 0, name, site, pc)`.
    LdaGlobal,
    StaGlobal,
    /// A getter call at a `GetNamed` whose guards passed, as
    /// `rt::h_call_getter`: `(ctx, obj, name, getter word, pc)`.
    CallGetter,
    /// Binary operator `BIN_OPS[op]` with right operand kind `rhs` (see
    /// [`RHS_KINDS`]): `(ctx, lhs, rhs register or immediate, 0, pc)`.
    Binary(u8, u8),
    /// Unary operator `UN_OPS[op]`: `(ctx, 0, 0, 0, pc)` (`typeof`: the
    /// address of the function's `typeof` names as the site).
    Unary(u8),
}

impl StubKind {
    /// Every stub, in table order.
    pub(crate) fn all() -> Vec<StubKind> {
        let mut v = vec![
            StubKind::GetNamed,
            StubKind::SetNamed,
            StubKind::GetKeyed,
            StubKind::SetKeyed,
            StubKind::Call,
        ];
        v.extend((0..ENV_DEPTHS as u32).map(StubKind::LdaEnv));
        v.extend((0..ENV_DEPTHS as u32).map(StubKind::StaEnv));
        v.extend([
            StubKind::LdaGlobal,
            StubKind::StaGlobal,
            StubKind::CallGetter,
        ]);
        for op in 0..BIN_OPS.len() as u8 {
            v.extend((0..RHS_KINDS as u8).map(|k| StubKind::Binary(op, k)));
        }
        v.extend((0..UN_OPS.len() as u8).map(StubKind::Unary));
        v
    }

    /// The name in statistics and the code map.
    pub(crate) fn name(self) -> String {
        match self {
            StubKind::LdaEnv(d) => format!("lda_env{d}"),
            StubKind::StaEnv(d) => format!("sta_env{d}"),
            StubKind::Binary(op, k) => format!(
                "binary_{:?}_{}",
                BIN_OPS[op as usize],
                ["acc", "reg", "imm"][k as usize]
            )
            .to_ascii_lowercase(),
            StubKind::Unary(op) => format!("unary_{:?}", UN_OPS[op as usize]).to_ascii_lowercase(),
            k => format!("{k:?}").to_ascii_lowercase(),
        }
    }

    /// The stub's signature: the helper's it stands in front of, in the
    /// stubs' own calling convention ([`STUB_CC`]; `_cc` is the host's).
    pub(crate) fn signature(self, _cc: CallConv) -> Signature {
        let cc = STUB_CC;
        match self {
            StubKind::Call => sig(cc, &[PTR, PTR], Some(types::I64)),
            _ => sig(
                cc,
                &[PTR, types::I32, types::I32, PTR, types::I32],
                Some(types::I64),
            ),
        }
    }

    /// The instruction a stub is emitted from (placeholder operands).
    fn insn(self) -> Insn {
        match self {
            StubKind::GetNamed | StubKind::CallGetter => Insn::GetNamed {
                obj: STUB_A,
                name: 0,
                ic: 0,
            },
            StubKind::SetNamed => Insn::SetNamed {
                obj: STUB_A,
                name: 0,
                ic: 0,
            },
            StubKind::GetKeyed => Insn::GetKeyed { obj: STUB_A, ic: 0 },
            StubKind::SetKeyed => Insn::SetKeyed {
                obj: STUB_A,
                key: STUB_B,
            },
            StubKind::LdaEnv(depth) => Insn::LdaEnv { depth, slot: 0 },
            StubKind::StaEnv(depth) => Insn::StaEnv { depth, slot: 0 },
            StubKind::Call => Insn::Call {
                callee: 0,
                this: 0,
                args: 0,
                argc: 0,
            },
            StubKind::LdaGlobal => Insn::LdaGlobal { name: 0, ic: 0 },
            StubKind::StaGlobal => Insn::StaGlobal { name: 0, ic: 0 },
            StubKind::Binary(op, k) => {
                let op = BIN_OPS[op as usize];
                match k {
                    0 => Insn::Binary { op, lhs: STUB_A },
                    1 => Insn::BinaryReg {
                        op,
                        lhs: STUB_A,
                        rhs: STUB_B,
                    },
                    _ => Insn::BinaryInt {
                        op,
                        lhs: STUB_A,
                        imm: 0,
                    },
                }
            }
            StubKind::Unary(op) => Insn::Unary(UN_OPS[op as usize]),
        }
    }
}

/// The addresses of one JIT's copy of the stubs (0: none; see
/// [`Helpers`]), in the instructions' terms.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct StubTable {
    pub(crate) get_named: i64,
    pub(crate) set_named: i64,
    pub(crate) get_keyed: i64,
    pub(crate) set_keyed: i64,
    pub(crate) call: i64,
    pub(crate) lda_env: [i64; ENV_DEPTHS],
    pub(crate) sta_env: [i64; ENV_DEPTHS],
    pub(crate) lda_global: i64,
    pub(crate) sta_global: i64,
    pub(crate) call_getter: i64,
    pub(crate) binary: [[i64; RHS_KINDS]; BIN_OPS.len()],
    pub(crate) unary: [i64; UN_OPS.len()],
    /// [`StubSet::vector_saved`].
    pub(crate) vector_saved: u16,
}

impl StubTable {
    /// Records the address of stub `k`.
    pub(crate) fn set(&mut self, k: StubKind, addr: i64) {
        match k {
            StubKind::GetNamed => self.get_named = addr,
            StubKind::SetNamed => self.set_named = addr,
            StubKind::GetKeyed => self.get_keyed = addr,
            StubKind::SetKeyed => self.set_keyed = addr,
            StubKind::Call => self.call = addr,
            StubKind::LdaEnv(d) => self.lda_env[d as usize] = addr,
            StubKind::StaEnv(d) => self.sta_env[d as usize] = addr,
            StubKind::LdaGlobal => self.lda_global = addr,
            StubKind::StaGlobal => self.sta_global = addr,
            StubKind::CallGetter => self.call_getter = addr,
            StubKind::Binary(op, k) => self.binary[op as usize][k as usize] = addr,
            StubKind::Unary(op) => self.unary[op as usize] = addr,
        }
    }
}

/// The process's stubs: machine code per kind, built for one object
/// layout.
pub(crate) struct StubSet {
    /// The layout the stubs were built for (its `Debug` form, to compare).
    pub(crate) layout: String,
    pub(crate) code: Vec<(StubKind, Vec<u8>, u64)>,
    /// Build time, Cranelift IR instructions and machine code bytes.
    pub(crate) time: std::time::Duration,
    pub(crate) ir: usize,
    pub(crate) bytes: usize,
    /// Which of `xmm6`-`xmm15` (bit `n - 6`; callee-saved on Windows) some
    /// stub names.
    pub(crate) vector_saved: u16,
}

/// Which of `xmm6`-`xmm15` disassembly `text` names (bit `n - 6`).
fn win64_saved_vectors(text: &str) -> u16 {
    let mut mask = 0;
    for (i, m) in text.match_indices("%xmm") {
        let d: String = text[i + m.len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if let Ok(n @ 6..=15) = d.parse::<u32>() {
            mask |= 1 << (n - 6);
        }
    }
    mask
}

/// The stubs' calling convention: Cranelift's `winch` convention, whose
/// arguments go in the System V registers on every x86-64 host and which
/// has no callee-saved registers. A stub saves nothing; its callers (T1's
/// code, which Cranelift spills around the call, and the template
/// baseline, which reloads its fixed registers after it) keep nothing
/// live in registers across it.
pub(crate) const STUB_CC: CallConv = CallConv::Winch;

/// The process-wide copy of the layout the stubs embed the address of.
static LAYOUT: std::sync::OnceLock<Box<ObjLayout>> = std::sync::OnceLock::new();
static STUBS: std::sync::OnceLock<Option<StubSet>> = std::sync::OnceLock::new();

/// `OXJS_JIT_STUBS=1`: the baseline calls the shared stubs (default off
/// until stage S1's run-time gate; `0` is the helpers-only check mode).
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_JIT_STUBS").is_ok_and(|v| v.trim() == "1"))
}

/// The process's stubs for object layout `o`, built on first use (on the
/// calling thread); `None` if they cannot be built or were built for
/// another layout.
/// Starts building the stubs for layout `o` on a thread of their own (once
/// per process), so that the first compilation that needs them does not
/// build them on the JavaScript thread (it waits if the build is still
/// running).
pub(crate) fn prebuild(o: &ObjLayout) {
    if STUBS.get().is_some() || PREBUILD.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let o = *o;
    let _ = std::thread::Builder::new()
        .name("oxjs-jit-stubs".into())
        .spawn(move || {
            let _ = stubs(&o);
        });
}

/// Whether [`prebuild`] started the build.
static PREBUILD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether [`stubs`] would wait for the build [`prebuild`] started (it is
/// still running): a caller that can do without the stubs for now asks
/// again later instead of blocking the JavaScript thread on it
/// (`OXJS_STUBS_WAIT=1` waits, as before).
pub(crate) fn building() -> bool {
    static WAIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    PREBUILD.load(std::sync::atomic::Ordering::Relaxed)
        && STUBS.get().is_none()
        && !*WAIT.get_or_init(|| std::env::var("OXJS_STUBS_WAIT").is_ok_and(|v| v.trim() == "1"))
}

pub(crate) fn stubs(o: &ObjLayout) -> Option<&'static StubSet> {
    let logged = oxide_js_vm::evlog::enabled().then(std::time::Instant::now);
    let set = STUBS
        .get_or_init(|| {
            let layout = LAYOUT.get_or_init(|| Box::new(*o));
            std::panic::catch_unwind(|| build_all(layout))
                .ok()
                .flatten()
        })
        .as_ref();
    if let Some(start) = logged {
        let waited = start.elapsed();
        // Only the calls that built the stubs or waited for them.
        if waited > std::time::Duration::from_micros(200) {
            oxide_js_vm::evlog::event(
                "stubs_wait",
                format_args!(
                    "ms={:.3}\tbuilt={}",
                    oxide_js_vm::evlog::ms(waited),
                    set.is_some()
                ),
            );
        }
    }
    let set = set?;
    (set.layout == format!("{o:?}")).then_some(set)
}

fn build_all(o: &'static ObjLayout) -> Option<StubSet> {
    let start = std::time::Instant::now();
    let isa = crate::host_isa()?;
    let cc = isa.default_call_conv();
    let config = isa.frontend_config();
    let helpers = Helpers::new();
    let mut fctx = FunctionBuilderContext::new();
    let mut ctx = cranelift_codegen::Context::new();
    let mut code = Vec::new();
    let mut ir = 0;
    let mut bytes = 0;
    let mut vector_saved = 0;
    // The disassembly says which registers a stub writes: the template
    // baseline saves the Windows callee-saved ones in its prologue if a
    // stub may clobber them.
    for k in StubKind::all() {
        let mut func = Function::with_name_signature(UserFuncName::default(), k.signature(cc));
        build(k, &mut func, &mut fctx, &helpers, o, cc, config)?;
        ir += crate::worker::ir_size(&func);
        ctx.clear();
        ctx.set_disasm(true);
        ctx.func = func;
        let cc = ctx.compile(&*isa, &mut ControlPlane::default()).ok()?;
        if !cc.buffer.relocs().is_empty() {
            return None;
        }
        bytes += cc.code_buffer().len();
        if let Some(text) = &cc.vcode {
            vector_saved |= win64_saved_vectors(text);
            if std::env::var("OXJS_STUB_DUMP").is_ok_and(|v| v == k.name() || v == "*") {
                eprintln!(
                    "; stub {} ({} bytes)\n{text}",
                    k.name(),
                    cc.code_buffer().len()
                );
            }
        }
        code.push((
            k,
            cc.code_buffer().to_vec(),
            u64::from(cc.buffer.min_alignment),
        ));
    }
    if oxide_js_vm::evlog::enabled() {
        oxide_js_vm::evlog::event(
            "stubs_built",
            format_args!(
                "ms={:.3}\tbytes={bytes}",
                oxide_js_vm::evlog::ms(start.elapsed())
            ),
        );
    }
    let set = StubSet {
        layout: format!("{o:?}"),
        code,
        time: start.elapsed(),
        ir,
        bytes,
        vector_saved,
    };
    if crate::stats_enabled() {
        crate::stats_line(&format!(
            "oxjs-jit-stats: stubs built: {} stubs, {} IR instructions, {} bytes, {:.2} ms, xmm6-15 written {:#x}",
            set.code.len(),
            set.ir,
            set.bytes,
            set.time.as_secs_f64() * 1e3,
            set.vector_saved
        ));
    }
    Some(set)
}

/// Emits stub `k` into `func` (its signature set).
fn build(
    k: StubKind,
    func: &mut Function,
    fctx: &mut FunctionBuilderContext,
    helpers: &Helpers,
    o: &'static ObjLayout,
    cc: CallConv,
    config: cranelift_codegen::isa::TargetFrontendConfig,
) -> Option<()> {
    let src = Source::stub(k.insn());
    let data = Data {
        pool: 0,
        obj: Some((*o, std::ptr::from_ref(o) as usize)),
        calls: 0,
        slot: 0,
        deps: 0,
    };
    let (mut tx, _) = Tx::new(func, fctx, &src, data, helpers, cc);
    let entry = tx.b.current_block()?;
    let p = tx.b.block_params(entry).to_vec();
    let next = tx.b.create_block();
    let cont = if k == StubKind::Call {
        // `(ctx, site)`: the operands are the site's (`CallSite::op`).
        let op = rt::SITE_OP;
        let pc = tx.b.ins().load(types::I32, mem(), p[1], op + rt::OP_PC);
        StubCont {
            next,
            a: pc,
            b: pc,
            site: p[1],
            pc,
        }
    } else {
        StubCont {
            next,
            a: p[1],
            b: p[2],
            site: p[3],
            pc: p[4],
        }
    };
    let pc = cont.pc;
    let cont_b = cont.b;
    let cont_site = cont.site;
    tx.drv = Driver::Stub(cont);
    match k {
        StubKind::GetNamed => tx.named_stub(o, false),
        StubKind::SetNamed => tx.named_stub(o, true),
        StubKind::GetKeyed => {
            tx.get_keyed_paths(0, STUB_A);
            let light = tx.b.create_block();
            let ra = tx.reg_addr(STUB_A);
            let ka = tx.acc_addr();
            tx.keyed_probe_load(o, ra, ka, light);
            tx.b.switch_to_block(light);
            // String keys through the site and the keyed megamorphic cache
            // (the light helper) before the VM, as the Cranelift baseline
            // does.
            if super::keyed_fast() {
                let vm_path = tx.cold_block();
                let ra = tx.reg_addr(STUB_A);
                let ka = tx.acc_addr();
                tx.fast_helper_with(0, helpers.get_keyed_str, [ra, cont_site, ka], vm_path);
                tx.b.switch_to_block(vm_path);
            }
            tx.operand_call(0, helpers.get_keyed, STUB_A, 0, 0);
        }
        StubKind::SetKeyed => {
            tx.set_keyed_paths(0, STUB_A, STUB_B);
            if !tx.set_keyed_inline(0, STUB_A, STUB_B) {
                tx.operand_call(0, helpers.set_keyed, STUB_A, STUB_B, 0);
            }
        }
        StubKind::LdaEnv(d) | StubKind::StaEnv(d) => {
            let store = matches!(k, StubKind::StaEnv(_));
            if !tx.env_inline(0, d, 0, store) {
                return None;
            }
            let addr = if store {
                helpers.sta_env
            } else {
                helpers.lda_env
            };
            tx.operand_call(0, addr, d, 0, 0);
        }
        StubKind::Call => tx.call_insn(0, 0),
        StubKind::LdaGlobal => tx.global_stub(o, false),
        StubKind::StaGlobal => tx.global_stub(o, true),
        StubKind::CallGetter => tx.getter_stub(o, cont_site),
        StubKind::Binary(op, k) => {
            let rhs = match k {
                0 => Rhs::Acc,
                1 => Rhs::Reg(STUB_B),
                _ => Rhs::ImmV(cont_b),
            };
            tx.binary(0, BIN_OPS[op as usize], STUB_A, rhs);
        }
        StubKind::Unary(op) => tx.unary(0, UN_OPS[op as usize]),
    }
    tx.b.switch_to_block(next);
    let pc64 = tx.b.ins().uextend(types::I64, pc);
    let r = tx.b.ins().iadd_imm_s(pc64, 1);
    tx.b.ins().return_(&[r]);
    tx.b.seal_all_blocks();
    tx.b.finalize(config);
    Some(())
}

impl Tx<'_, '_> {
    /// `LdaGlobal` / `StaGlobal` as a stub: the inline paths of
    /// `global_inline` for each of the three global site kinds (each
    /// checks the live site's kind), the fast helper, the VM.
    fn global_stub(&mut self, o: &ObjLayout, store: bool) {
        let Driver::Stub(c) = &self.drv else {
            unreachable!("stub driver")
        };
        let site = c.site;
        if let Some(icl) = o.ic {
            for k in [kind::GLOBAL_LEX, kind::GLOBAL_SHAPED, kind::GLOBAL_DICT] {
                let miss = self.b.create_block();
                let va = self.global_slot(o, &icl, site, k, store, miss);
                let acc = self.acc_addr();
                if store {
                    self.copy_raw_out(va, acc);
                } else {
                    self.copy(acc, va);
                }
                self.next(0);
                self.b.switch_to_block(miss);
            }
        }
        let vm = self.cold_block();
        let none = self.b.ins().iconst(PTR, 0);
        let (fast, slow) = if store {
            (self.helpers.sta_global_fast, self.helpers.sta_global)
        } else {
            (self.helpers.lda_global_fast, self.helpers.lda_global)
        };
        self.fast_helper(0, fast, site, none, vm);
        self.b.switch_to_block(vm);
        self.operand_call(0, slow, 0, 0, 0);
    }

    /// Calls getter word `g` for a `GetNamed` whose guards passed: the
    /// frame pushed in machine code, else `rt::h_call_getter`.
    fn getter_stub(&mut self, o: &ObjLayout, g: V) {
        let Driver::Stub(c) = &self.drv else {
            unreachable!("stub driver")
        };
        let (a, nm, pc) = (c.a, c.b, c.pc);
        if crate::codegen::objects::getter_push() {
            let slow = self.cold_block();
            self.getter_direct_call(o, g, a, pc, slow);
            self.b.switch_to_block(slow);
        }
        let ctx = self.ctx();
        let r = self
            .call(
                self.sig_prop,
                self.helpers.call_getter,
                &[ctx, a, nm, g, pc],
            )
            .expect("property helpers return a value");
        self.resume(0, r);
    }

    /// `GetNamed` / `SetNamed` as a stub: the tiers of `named_tiers`,
    /// chosen by the live site's kind instead of the kind it had when the
    /// code was compiled.
    fn named_stub(&mut self, o: &ObjLayout, store: bool) {
        if !store {
            self.named_load_stub(o);
            return;
        }
        let Driver::Stub(c) = &self.drv else {
            unreachable!("stub driver")
        };
        let site = c.site;
        let ra = self.reg_addr(STUB_A);
        let head = self.b.ins().load(types::I64, mem(), site, 0);
        let kd = self.b.ins().ushr_imm_s(head, 32);
        let kd = self.b.ins().band_imm_s(kd, 0xfff);
        let k = self.b.ins().band_imm_s(kd, 0xff);
        let fast = self.cold_block();
        let vm = self.cold_block();
        // Accessors, the extended kinds and missing properties go to the
        // VM directly (`named_tiers`).
        let is = |tx: &mut Self, v: u8| tx.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(v));
        let mut to_vm = is(self, kind::OWN_ACCESSOR);
        for v in [kind::PROTO_ACCESSOR, kind::SETTER, kind::MISSING] {
            let c = is(self, v);
            to_vm = self.b.ins().bor(to_vm, c);
        }
        let ext = self.b.ins().band_imm_s(k, i64::from(kind::X));
        let ext = self.b.ins().icmp_imm_s(IntCC::NotEqual, ext, 0);
        to_vm = self.b.ins().bor(to_vm, ext);
        let sel = self.b.create_block();
        self.b.ins().brif(to_vm, vm, &[], sel, &[]);
        self.b.switch_to_block(sel);
        let own = is(self, kind::OWN_DATA);
        let empty = is(self, kind::EMPTY);
        let own = self.b.ins().bor(own, empty);
        let own_blk = self.b.create_block();
        self.b.ins().brif(own, own_blk, &[], fast, &[]);
        self.b.switch_to_block(own_blk);
        let stored = Some(self.acc_addr());
        let va = self.own_data_slot(o, ra, site, fast, stored);
        let acc = self.acc_addr();
        self.copy_raw_out(va, acc);
        self.next(0);
        self.b.switch_to_block(fast);
        self.fast_helper(0, self.helpers.set_named_fast, ra, site, vm);
        self.b.switch_to_block(vm);
        self.operand_call(0, self.helpers.set_named, STUB_A, 0, 0);
    }

    /// `GetNamed` as a stub, by the live site's kind:
    ///
    /// - an own data property (or an empty site): the head and the
    ///   polymorphic entries in machine code;
    /// - a prototype data property of depth 1..=4: the chain guards in
    ///   machine code;
    /// - a prototype getter of depth 1..=4: the guards in machine code,
    ///   the getter called through `rt::h_call_getter`;
    /// - other accessors (own ones, the extended kinds' and a plain
    ///   prototype getter whose guards failed, a DOM receiver's say):
    ///   `rt::h_get_named_accessor`;
    /// - data misses: the fast helper (`rt::h_get_named_fast`), then the
    ///   megamorphic cache in a helper that does not synchronize the
    ///   frame (`rt::h_get_named_mega_name`), then the VM.
    fn named_load_stub(&mut self, o: &ObjLayout) {
        let Driver::Stub(c) = &self.drv else {
            unreachable!("stub driver")
        };
        let site = c.site;
        let name = c.b;
        let ra = self.reg_addr(STUB_A);
        let head = self.b.ins().load(types::I64, mem(), site, 0);
        let kd = self.b.ins().ushr_imm_s(head, 32);
        let kd = self.b.ins().band_imm_s(kd, 0xfff);
        let k = self.b.ins().band_imm_s(kd, 0xff);
        let fast = self.cold_block();
        let mega = self.cold_block();
        let vm = self.cold_block();
        let accessor = self.cold_block();
        let is = |tx: &mut Self, v: u8| tx.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(v));
        // Own data (or an empty site) first: the most common kind.
        let own = is(self, kind::OWN_DATA);
        let empty = is(self, kind::EMPTY);
        let own = self.b.ins().bor(own, empty);
        let own_blk = self.b.create_block();
        let not_own = self.b.create_block();
        self.b.ins().brif(own, own_blk, &[], not_own, &[]);
        self.b.switch_to_block(own_blk);
        let va = if crate::codegen::objects::pic_inline() {
            self.own_data_slot_poly(o, ra, site, fast)
        } else {
            self.own_data_slot(o, ra, site, fast, None)
        };
        let acc = self.acc_addr();
        self.copy(acc, va);
        self.next(0);
        self.b.switch_to_block(not_own);
        // Accessors (plain and extended).
        let base = self.b.ins().band_imm_s(k, i64::from(!kind::X));
        let oa = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, base, i64::from(kind::OWN_ACCESSOR));
        let pa = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, base, i64::from(kind::PROTO_ACCESSOR));
        let acc_kind = self.b.ins().bor(oa, pa);
        let data = self.b.create_block();
        let acc_sel = self.b.create_block();
        self.b.ins().brif(acc_kind, acc_sel, &[], data, &[]);
        // Accessors: a plain prototype getter by depth, then the helper.
        self.b.switch_to_block(acc_sel);
        if crate::codegen::objects::getter_inline() {
            // The getter word's call, shared by the kinds.
            let call = self.b.create_block();
            let getter = self.b.append_block_param(call, types::I64);
            let blk = self.b.create_block();
            let protos = self.b.create_block();
            let own = is(self, kind::OWN_ACCESSOR);
            self.b.ins().brif(own, blk, &[], protos, &[]);
            self.b.switch_to_block(blk);
            let va = self.own_slot(o, ra, site, kind::OWN_ACCESSOR, accessor, None);
            let g = self.load_word(va);
            self.b.ins().jump(call, &[BlockArg::Value(g)]);
            self.b.switch_to_block(protos);
            for depth in 1..=4usize {
                let want = i64::from(kind::PROTO_ACCESSOR) | ((depth as i64) << 8);
                let hit = self.b.ins().icmp_imm_s(IntCC::Equal, kd, want);
                let blk = self.b.create_block();
                let rest = if depth == 4 {
                    accessor
                } else {
                    self.b.create_block()
                };
                self.b.ins().brif(hit, blk, &[], rest, &[]);
                self.b.switch_to_block(blk);
                let va = self.proto_slot_of(o, ra, site, depth, kind::PROTO_ACCESSOR, 0, accessor);
                let g = self.load_word(va);
                self.b.ins().jump(call, &[BlockArg::Value(g)]);
                if depth < 4 {
                    self.b.switch_to_block(rest);
                }
            }
            self.b.switch_to_block(call);
            self.getter_stub(o, getter);
        } else {
            self.b.ins().jump(accessor, &[]);
        }
        // Data: the extended kinds go to the helpers directly, except a
        // primitive receiver's (dictionary-mode prototypes), which the
        // fast helper answers.
        self.b.switch_to_block(data);
        let ext = self.b.ins().band_imm_s(k, i64::from(kind::X));
        let ext = self.b.ins().icmp_imm_s(IntCC::NotEqual, ext, 0);
        let pd = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, base, i64::from(kind::PRIM_DATA));
        let pm = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, base, i64::from(kind::PRIM_MISSING));
        let prim = self.b.ins().bor(pd, pm);
        let not_prim = self.b.ins().bxor_imm_s(prim, 1);
        let ext = self.b.ins().band(ext, not_prim);
        let other = self.b.create_block();
        self.b.ins().brif(ext, mega, &[], other, &[]);
        // A prototype data property of depth 1..=4.
        self.b.switch_to_block(other);
        for depth in 1..=4usize {
            let want = i64::from(kind::PROTO_DATA) | ((depth as i64) << 8);
            let hit = self.b.ins().icmp_imm_s(IntCC::Equal, kd, want);
            let blk = self.b.create_block();
            let rest = if depth == 4 {
                fast
            } else {
                self.b.create_block()
            };
            self.b.ins().brif(hit, blk, &[], rest, &[]);
            self.b.switch_to_block(blk);
            let va = self.proto_data_slot(o, ra, site, depth, fast);
            let acc = self.acc_addr();
            self.copy(acc, va);
            self.next(0);
            if depth < 4 {
                self.b.switch_to_block(rest);
            }
        }
        self.b.switch_to_block(fast);
        self.fast_helper(0, self.helpers.get_named_fast, ra, site, mega);
        self.b.switch_to_block(mega);
        if crate::codegen::objects::mega_fast() {
            let ra = self.reg_addr(STUB_A);
            let nm = self.b.ins().uextend(PTR, name);
            self.fast_helper_with(0, self.helpers.get_named_mega_name, [ra, site, nm], vm);
        } else {
            self.b.ins().jump(vm, &[]);
        }
        self.b.switch_to_block(vm);
        self.operand_call(0, self.helpers.get_named, STUB_A, 0, 0);
        self.b.switch_to_block(accessor);
        let addr = if crate::codegen::objects::getter_direct() {
            self.helpers.get_named_accessor
        } else {
            self.helpers.get_named
        };
        self.operand_call(0, addr, STUB_A, 0, 0);
    }
}
