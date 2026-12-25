//! The optimizing tier's analysis of a code block (opt1's, see
//! `docs/design-optjit.md`; moved here from `opt.rs` because JSIR stage (a)
//! builds from it and keeps it when opt1's lowering goes, design-jsir.md
//! §14): which registers hold Numbers unboxed, the type
//! of the accumulator at each instruction, entry points, must-defined and
//! live registers. JSIR's builder (`ir::build`) follows its decisions with
//! the same transfer functions ([`binary_kind`], [`unary_kind`]), so they
//! agree on every instruction. It stays until the builder speculates per
//! value.

use oxide_js_bytecode::code::{BinOp, Constant, Handler, Insn, JitInfo, UnOp};

use crate::codegen::{ConstKind, Source};

/// Largest code block (in instructions) the optimizing tier compiles by
/// default (`OXJS_OPT_MAX_INSNS` overrides it; see [`max_insns`]).
pub(crate) const OPT_MAX_INSNS: usize = 2200;

/// Largest code block (in instructions) the optimizing tier compiles.
pub(crate) fn max_insns() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("OXJS_OPT_MAX_INSNS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(OPT_MAX_INSNS)
    })
}

/// The profitability rule (`OXJS_IR_USEFUL`): `opt1` (opt1's
/// [`Plan::useful_opt1`]), `all` (every eligible function), else JSIR's
/// ([`Plan::useful_jsir`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum UsefulRule {
    Opt1,
    All,
    Jsir,
}

/// Functions above this size pay JSIR's compile-time budget (see
/// [`Plan::useful_jsir`]).
const LARGE_INSNS: usize = 500;

/// See [`Plan::template_ops_pay`].
const TEMPLATE_OPS_MAX_INSNS: usize = 64;

/// `OXJS_TPL_JSIR_OPS=0` turns [`Plan::template_ops_pay`] off.
fn template_ops_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_TPL_JSIR_OPS").map_or(true, |v| v.trim() != "0"))
}
/// Instructions per gain unit allowed above [`LARGE_INSNS`].
const LARGE_DENSITY: usize = 25;

/// JSIR's rule: code is worth compiling if at least one weight unit in
/// `1 + ratio` is a gain (`OXJS_IR_USEFUL_RATIO`, default 4: with 8 JSIR
/// compiled 2-3 times as much generic code on Speedometer, which ran no
/// faster than the baseline's, design-jsir.md §14.22; 4 keeps the object
/// subset's gains, 2 lost delta-blue's, §14.20).
fn useful_ratio() -> usize {
    static R: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *R.get_or_init(|| {
        std::env::var("OXJS_IR_USEFUL_RATIO")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(4)
    })
}

fn useful_rule() -> UsefulRule {
    static R: std::sync::OnceLock<UsefulRule> = std::sync::OnceLock::new();
    *R.get_or_init(
        || match std::env::var("OXJS_IR_USEFUL").as_deref().map(str::trim) {
            Ok("opt1") => UsefulRule::Opt1,
            Ok("all") => UsefulRule::All,
            _ => UsefulRule::Jsir,
        },
    )
}
/// Which named loads of a function compile without a deopt on a miss
/// (design-jsir.md §14.22): none, those outside loops, or all.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Soft {
    None,
    OutsideLoops,
    All,
    /// No soft loads, but generic code's Number speculation is off as
    /// with `All` (`OXJS_IR_GENERIC_NUMBERS=0`).
    NumbersOnly,
}

/// `OXJS_IR_GENERIC_NUMBERS=0`: generic code ([`Plan::generic`]) does not
/// speculate `Star` / `Mov` values or equality operands to be Numbers
/// even without soft loads.
fn generic_numbers() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_GENERIC_NUMBERS").map_or(true, |v| v.trim() != "0"))
}

/// `OXJS_IR_SOFT`: `func` (the named loads of functions admitted without
/// the loop rule), `site` (those and the loads outside loops of the
/// others), `after` (those of functions admitted without the loop rule
/// once one of their named accesses failed), else off (named loads deopt
/// on a miss; the default: soft loads were measured slower on Speedometer,
/// design-jsir.md §14.22).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SoftMode {
    Off,
    Func,
    Site,
    After,
}

/// Soft-code knobs (`OXJS_IR_SOFT_STAR=1`: generic code keeps its `Star`
/// Number speculation; `OXJS_IR_SOFT_EQ=1`: its equality operands').
fn soft_keeps() -> (bool, bool) {
    static K: std::sync::OnceLock<(bool, bool)> = std::sync::OnceLock::new();
    *K.get_or_init(|| {
        let on = |k: &str| std::env::var(k).is_ok_and(|v| v.trim() == "1");
        (on("OXJS_IR_SOFT_STAR"), on("OXJS_IR_SOFT_EQ"))
    })
}

thread_local! {
    /// A test's choice of [`SoftMode`] for its thread (analyses run on the
    /// VM's thread), over `OXJS_IR_SOFT`.
    pub(crate) static SOFT_OVERRIDE: std::cell::Cell<Option<SoftMode>> =
        const { std::cell::Cell::new(None) };
}

pub(crate) fn soft_mode() -> SoftMode {
    if let Some(m) = SOFT_OVERRIDE.with(std::cell::Cell::get) {
        return m;
    }
    static M: std::sync::OnceLock<SoftMode> = std::sync::OnceLock::new();
    *M.get_or_init(
        || match std::env::var("OXJS_IR_SOFT").as_deref().map(str::trim) {
            Ok("func") => SoftMode::Func,
            Ok("site") => SoftMode::Site,
            Ok("after") => SoftMode::After,
            _ => SoftMode::Off,
        },
    )
}

/// `OXJS_IR_GENERIC_HEAT`: generic code ([`Plan::generic`]) is compiled after
/// this many tier-up thresholds (1: at the first, like other code).
pub(crate) fn generic_heat() -> u32 {
    static H: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *H.get_or_init(|| {
        std::env::var("OXJS_IR_GENERIC_HEAT")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(1)
    })
}

/// Largest register count the optimizing tier compiles.
pub(crate) const OPT_MAX_REGS: u32 = 2048;
/// Invalidations after which a function stays in the baseline tier.
pub(crate) const MAX_RECOMPILES: u32 = 8;

/// [`MAX_RECOMPILES`] for a function of `insns` instructions
/// (design-jsir.md §14.22): a compilation costs about 65-115 us per
/// instruction on a worker, so large functions get fewer: 2 000 / `insns`,
/// between 2 and [`MAX_RECOMPILES`] (`OXJS_IR_RECOMPILE_BUDGET=0`: always
/// [`MAX_RECOMPILES`]).
pub(crate) fn max_recompiles(insns: usize) -> u32 {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON
        .get_or_init(|| std::env::var("OXJS_IR_RECOMPILE_BUDGET").map_or(true, |v| v.trim() != "0"))
    {
        return MAX_RECOMPILES;
    }
    (2_000 / insns.max(1)).clamp(2, MAX_RECOMPILES as usize) as u32
}

/// Instructions per unit of the optimizing tier's threshold (see
/// [`size_threshold`]; `OXJS_OPT_SIZE_STEP`, 0: one threshold for every
/// size).
pub(crate) const OPT_SIZE_STEP: usize = 10;

/// [`OPT_SIZE_STEP`] or its override.
pub(crate) fn size_step() -> usize {
    static STEP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *STEP.get_or_init(|| {
        std::env::var("OXJS_OPT_SIZE_STEP")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(OPT_SIZE_STEP)
    })
}

/// The optimizing tier's threshold for code of `insns` instructions, given
/// the configured `threshold` (calls plus loop iterations of the baseline
/// code): `threshold` for each `step` instructions of the code, so in
/// proportion to what compiling it costs.
///
/// A compilation costs a worker 65-115 us per instruction of the code
/// (design-jsir.md §14.20; more for the largest) and some hundred bytes of
/// machine code, whatever the code gains from it afterwards. With one
/// threshold for every size, the functions of 100 instructions and more
/// took 83 % of the workers' time on pages (a third of the browser's CPU
/// time while they load) and were seldom seen running afterwards: a large
/// function of a page is a dispatcher or a renderer of which one call runs
/// a small part. Only the first compilation waits this long: after a deopt
/// the code has shown that it runs, and it is compiled again after
/// [`crate::rt::OptSlot::retry`], which follows `threshold` alone (a
/// hashing loop of 278 instructions that deopts five times while its types
/// settle ran 2.2 times as long with retries in proportion to its size).
/// Thresholds below the default (tests, forced compilation) and a `step`
/// of 0 are left as they are.
pub(crate) fn size_threshold(threshold: u32, insns: usize, step: usize) -> u32 {
    if step == 0 || threshold < crate::DEFAULT_OPT_THRESHOLD {
        return threshold;
    }
    threshold.saturating_mul(u32::try_from(insns / step).unwrap_or(u32::MAX).max(1))
}

/// Whether the wait after a deopt grows with the size of the code as well
/// (`OXJS_OPT_SIZE_RETRY=1`; measurements).
pub(crate) fn size_retry() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_OPT_SIZE_RETRY").is_ok_and(|v| v.trim() == "1"))
}

/// The weight of an inlined call in [`Plan::useful`] (a generic call
/// weighs 3).
const INLINE_WEIGHT: usize = 6;
/// Functions larger than this are not optimized for their inlined calls
/// alone (see [`Plan::useful`]).
const INLINE_CALLER_MAX_INSNS: usize = 120;

/// Abstract type of a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ty {
    /// No value reaches here (yet).
    Bot,
    /// A Number that is an int32 (not -0).
    I32,
    /// A Number.
    F64,
    /// A Boolean.
    Bool,
    /// Definitely not a Number.
    NonNum,
    /// Anything.
    Any,
}

impl Ty {
    pub(crate) fn join(self, o: Ty) -> Ty {
        match (self, o) {
            (Ty::Bot, x) | (x, Ty::Bot) => x,
            (a, b) if a == b => a,
            (Ty::I32 | Ty::F64, Ty::I32 | Ty::F64) => Ty::F64,
            _ => Ty::Any,
        }
    }

    pub(crate) fn is_num(self) -> bool {
        matches!(self, Ty::I32 | Ty::F64)
    }
}

/// How the optimized code computes a binary operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpKind {
    /// On unboxed numbers (operands of type `Any` are guarded), with this
    /// result type (`I32` results have overflow / -0 guards).
    Native(Ty),
    /// Through the baseline's generic code, with this result type.
    Generic(Ty),
}

impl OpKind {
    pub(crate) fn ty(self) -> Ty {
        match self {
            OpKind::Native(t) | OpKind::Generic(t) => t,
        }
    }
}

fn relational(op: BinOp) -> bool {
    matches!(
        op,
        BinOp::Lt
            | BinOp::Gt
            | BinOp::LtEq
            | BinOp::GtEq
            | BinOp::Eq
            | BinOp::NotEq
            | BinOp::StrictEq
            | BinOp::StrictNotEq
    )
}

/// The binary operator `op` on operands of types `l` and `r`; `spec`:
/// operands of type `Any` may be speculated to be Numbers; `failed`: a
/// guard of this instruction failed before (no int32 results).
pub(crate) fn binary_kind(op: BinOp, l: Ty, r: Ty, spec: bool, failed: bool) -> OpKind {
    let ok = |t: Ty| t.is_num() || (spec && t == Ty::Any);
    let both_i32 = l == Ty::I32 && r == Ty::I32 && !failed;
    let generic = match op {
        BinOp::InstanceOf | BinOp::In => return OpKind::Generic(Ty::Bool),
        BinOp::Exp => {
            return OpKind::Generic(if l.is_num() && r.is_num() {
                Ty::F64
            } else {
                Ty::Any
            });
        }
        _ if relational(op) => Ty::Bool,
        _ => Ty::Any,
    };
    if l == Ty::Bot || r == Ty::Bot {
        return OpKind::Generic(Ty::Bot);
    }
    if !(ok(l) && ok(r)) {
        return OpKind::Generic(generic);
    }
    OpKind::Native(match op {
        _ if relational(op) => Ty::Bool,
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Rem => {
            if both_i32 {
                Ty::I32
            } else {
                Ty::F64
            }
        }
        BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr => Ty::I32,
        _ => Ty::F64,
    })
}

/// The unary operator `op` on an operand of type `a` (see [`binary_kind`]).
pub(crate) fn unary_kind(op: UnOp, a: Ty, spec: bool, failed: bool) -> OpKind {
    let ok = a.is_num() || (spec && a == Ty::Any);
    if a == Ty::Bot {
        return OpKind::Generic(Ty::Bot);
    }
    match op {
        UnOp::Inc | UnOp::Dec | UnOp::Neg if ok => OpKind::Native(if a == Ty::I32 && !failed {
            Ty::I32
        } else {
            Ty::F64
        }),
        UnOp::Plus | UnOp::ToNumeric if ok => {
            OpKind::Native(if a == Ty::I32 { Ty::I32 } else { Ty::F64 })
        }
        UnOp::BitNot if ok => OpKind::Native(Ty::I32),
        // A Number key stays a Number (the VM's `unary_op`).
        UnOp::ToPropertyKey if a.is_num() => OpKind::Native(a),
        UnOp::Plus => OpKind::Generic(Ty::F64),
        UnOp::Not => OpKind::Generic(Ty::Bool),
        UnOp::TypeOf | UnOp::ToString => OpKind::Generic(Ty::NonNum),
        _ => OpKind::Generic(Ty::Any),
    }
}

/// The type of number constant `n`.
pub(crate) fn number_ty(n: f64) -> Ty {
    if n.fract() == 0.0
        && (-2_147_483_648.0..=2_147_483_647.0).contains(&n)
        && !(n == 0.0 && n.is_sign_negative())
    {
        Ty::I32
    } else {
        Ty::F64
    }
}

/// Registers an instruction reads.
pub(crate) fn reads(insn: &Insn, out: &mut Vec<u32>) {
    out.clear();
    let range = |out: &mut Vec<u32>, a: u32, n: u32| out.extend((0..n).map(|i| a.wrapping_add(i)));
    match *insn {
        Insn::Ldar(r)
        | Insn::ArrayPush(r)
        | Insn::ArrayHole(r)
        | Insn::ArraySpread(r)
        | Insn::SetFunctionName { key: r, .. }
        | Insn::DefineNamed { obj: r, .. }
        | Insn::SetProtoLiteral { obj: r }
        | Insn::GetNamed { obj: r, .. }
        | Insn::GetKeyed { obj: r, .. }
        | Insn::SetNamed { obj: r, .. }
        | Insn::DeleteKeyed { obj: r }
        | Insn::GetMethod { obj: r, .. }
        | Insn::GetPrivate { obj: r }
        | Insn::PrivateIn { name: r }
        | Insn::SetClassFields { class: r }
        | Insn::InitFields { func: r }
        | Insn::RunStaticInit { class: r }
        | Insn::GetSuperConstructor { func: r }
        | Insn::Binary { lhs: r, .. }
        | Insn::BinaryInt { lhs: r, .. }
        | Insn::JumpIfIntEq { reg: r, .. }
        | Insn::LdaNameRef { base: r, .. }
        | Insn::StaNameRef { base: r, .. }
        | Insn::DynamicImport { options: r, .. }
        | Insn::Dispose { stack: r, .. } => out.push(r),
        Insn::Mov { src, .. } => out.push(src),
        Insn::DefineOwn { obj, key }
        | Insn::DefineMethod { obj, key, .. }
        | Insn::SetKeyed { obj, key }
        | Insn::DefineField { obj, key } => out.extend([obj, key]),
        Insn::SetPrivate { obj, name } => out.extend([obj, name]),
        Insn::GetSuper { home_fn, this } => out.extend([home_fn, this]),
        Insn::SetSuper { home_fn, this, key } => out.extend([home_fn, this, key]),
        Insn::CopyDataProperties {
            target,
            excluded,
            count,
        } => {
            out.push(target);
            range(out, excluded, count);
        }
        Insn::CreateClass { heritage, name, .. } => out.extend([heritage, name]),
        Insn::DefinePrivateMethod { class, name, .. } => out.extend([class, name]),
        Insn::FinishClass { class, proto } => out.extend([class, proto]),
        Insn::Call {
            callee,
            this,
            args,
            argc,
        }
        | Insn::CallEval {
            callee,
            this,
            args,
            argc,
            ..
        } => {
            out.extend([callee, this]);
            range(out, args, argc);
        }
        Insn::CallSpread { callee, this, args } => out.extend([callee, this, args]),
        Insn::CallApplyArgs {
            callee, this, args, ..
        } => out.extend([callee, this, args]),
        Insn::New { callee, args, argc } => {
            out.push(callee);
            range(out, args, argc);
        }
        Insn::NewSpread { callee, args } => out.extend([callee, args]),
        Insn::SuperCall {
            ctor,
            new_target,
            args,
            argc,
        } => {
            out.extend([ctor, new_target]);
            range(out, args, argc);
        }
        Insn::SuperCallSpread {
            ctor,
            new_target,
            args,
        } => out.extend([ctor, new_target, args]),
        Insn::SuperCallForward { ctor, new_target } => out.extend([ctor, new_target]),
        Insn::BinaryReg { lhs, rhs, .. } => out.extend([lhs, rhs]),
        Insn::IterStep { iter, .. }
        | Insn::ForInNext { iter, .. }
        | Insn::IterNext { iter }
        | Insn::IterClose { iter }
        | Insn::IterCloseQuiet { iter } => out.extend([iter, iter.wrapping_add(1)]),
        _ => {}
    }
}

/// Registers an instruction writes (besides the accumulator).
pub(crate) fn writes(insn: &Insn, out: &mut Vec<u32>) {
    out.clear();
    match *insn {
        Insn::Star(r) => out.push(r),
        Insn::Mov { dst, .. } => out.push(dst),
        Insn::LdaNameThis { this, .. } => out.push(this),
        Insn::ResolveName { dst, .. } => out.push(dst),
        Insn::CreateClass { proto_dst, .. } => out.push(proto_dst),
        Insn::GetIterator { dst, .. } | Insn::ForInPrepare { dst } => {
            out.extend([dst, dst.wrapping_add(1)]);
        }
        Insn::ForInNext { iter, .. } => out.push(iter.wrapping_add(1)),
        // The state of a lazy array iteration (`Insn::GetIterator::lazy`).
        Insn::IterStep { iter, .. } => out.push(iter),
        Insn::IterClose { iter } | Insn::IterCloseQuiet { iter } => {
            out.extend([iter, iter.wrapping_add(1)]);
        }
        _ => {}
    }
}

/// Whether control falls through to the next instruction.
pub(crate) fn falls_through(insn: &Insn) -> bool {
    !matches!(
        insn,
        Insn::Jump(_) | Insn::Return | Insn::Throw | Insn::ThrowError { .. }
    )
}

/// A set of registers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Regs(Vec<u64>);

impl Regs {
    fn empty(n: usize) -> Regs {
        Regs(vec![0; n.div_ceil(64)])
    }
    fn full(n: usize) -> Regs {
        Regs(vec![u64::MAX; n.div_ceil(64)])
    }
    pub(crate) fn has(&self, r: u32) -> bool {
        self.0
            .get(r as usize / 64)
            .is_some_and(|w| w & (1 << (r % 64)) != 0)
    }
    fn set(&mut self, r: u32) {
        if let Some(w) = self.0.get_mut(r as usize / 64) {
            *w |= 1 << (r % 64);
        }
    }
    fn clear(&mut self, r: u32) {
        if let Some(w) = self.0.get_mut(r as usize / 64) {
            *w &= !(1 << (r % 64));
        }
    }
    fn and(&mut self, o: &Regs) -> bool {
        let mut ch = false;
        for (a, b) in self.0.iter_mut().zip(&o.0) {
            let n = *a & b;
            ch |= n != *a;
            *a = n;
        }
        ch
    }
    fn or(&mut self, o: &Regs) -> bool {
        let mut ch = false;
        for (a, b) in self.0.iter_mut().zip(&o.0) {
            let n = *a | b;
            ch |= n != *a;
            *a = n;
        }
        ch
    }
}

/// How the optimized code represents a register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rep {
    /// In the VM's register file (a `Value`).
    Boxed,
    /// An unboxed `i32`.
    I32,
    /// An unboxed `f64`.
    F64,
}

/// `Math` functions the optimizing tier runs inline (guarded by the
/// callee's native function).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MathOp {
    Sqrt,
    Abs,
    Floor,
    Ceil,
    Trunc,
    Min,
    Max,
    Sin,
    Cos,
    Tan,
    Exp,
    Log,
    Atan,
    Atan2,
    /// `Math.pow`: `oxide_js_vm::conv::js_pow`, the built-in's own code.
    Pow,
}

impl MathOp {
    pub(crate) const ALL: [MathOp; 15] = [
        MathOp::Sqrt,
        MathOp::Abs,
        MathOp::Floor,
        MathOp::Ceil,
        MathOp::Trunc,
        MathOp::Min,
        MathOp::Max,
        MathOp::Sin,
        MathOp::Cos,
        MathOp::Tan,
        MathOp::Exp,
        MathOp::Log,
        MathOp::Atan,
        MathOp::Atan2,
        MathOp::Pow,
    ];

    pub(crate) fn from_u32(i: u32) -> Option<MathOp> {
        MathOp::ALL.get(i as usize).copied()
    }

    /// The `Math` method name.
    pub(crate) fn name(self) -> &'static str {
        match self {
            MathOp::Sqrt => "sqrt",
            MathOp::Abs => "abs",
            MathOp::Floor => "floor",
            MathOp::Ceil => "ceil",
            MathOp::Trunc => "trunc",
            MathOp::Min => "min",
            MathOp::Max => "max",
            MathOp::Sin => "sin",
            MathOp::Cos => "cos",
            MathOp::Tan => "tan",
            MathOp::Exp => "exp",
            MathOp::Log => "log",
            MathOp::Atan => "atan",
            MathOp::Atan2 => "atan2",
            MathOp::Pow => "pow",
        }
    }

    fn by_name(n: &str) -> Option<MathOp> {
        MathOp::ALL.iter().copied().find(|m| m.name() == n)
    }

    /// Arguments.
    pub(crate) fn arity(self) -> u32 {
        match self {
            MathOp::Min | MathOp::Max | MathOp::Atan2 | MathOp::Pow => 2,
            _ => 1,
        }
    }

    /// The built-in's result (`oxide_js_builtins::math`).
    pub(crate) fn eval(self, x: f64, y: f64) -> f64 {
        match self {
            MathOp::Sqrt => x.sqrt(),
            MathOp::Abs => x.abs(),
            MathOp::Floor => x.floor(),
            MathOp::Ceil => x.ceil(),
            MathOp::Trunc => x.trunc(),
            MathOp::Min | MathOp::Max => f64::NAN,
            MathOp::Sin => {
                if x == 0.0 {
                    x
                } else {
                    x.sin()
                }
            }
            MathOp::Cos => x.cos(),
            MathOp::Tan => {
                if x == 0.0 {
                    x
                } else {
                    x.tan()
                }
            }
            MathOp::Exp => x.exp(),
            MathOp::Log => x.ln(),
            MathOp::Atan => {
                if x == 0.0 {
                    x
                } else {
                    x.atan()
                }
            }
            MathOp::Atan2 => x.atan2(y),
            MathOp::Pow => oxide_js_vm::conv::js_pow(x, y),
        }
    }
}

/// A `Math` call the optimizing tier inlines: the function, the address of
/// the built-in's native behaviour and its offset in the native data.
pub(crate) type MathCall = (MathOp, usize, usize);

/// The property name a `Call`'s callee was loaded with: `GetNamed name;
/// Star callee` earlier in the same straight-line code.
fn callee_name(code: &Source, pc: usize, callee: u32) -> Option<&str> {
    let insns = &code.insns;
    let mut q = pc;
    while q > 1 {
        q -= 1;
        if crate::codegen::target(&insns[q]).is_some() || !falls_through(&insns[q]) {
            return None;
        }
        if let Insn::Star(r) = insns[q]
            && r == callee
        {
            let Insn::GetNamed { name, .. } = insns[q - 1] else {
                return None;
            };
            return code.strs.get(name as usize).and_then(|s| s.as_deref());
        }
    }
    None
}

/// `Call`s whose callee comes from a `GetNamed` of a `Math` method name
/// with the method's arity (`(pc, op)`); the caller resolves the built-in.
pub(crate) fn math_candidates(code: &Source) -> Vec<(usize, MathOp)> {
    let mut out = Vec::new();
    for (pc, insn) in code.insns.iter().enumerate() {
        let Insn::Call { callee, argc, .. } = *insn else {
            continue;
        };
        if let Some(op) = callee_name(code, pc, callee).and_then(MathOp::by_name)
            && op.arity() == argc
        {
            out.push((pc, op));
        }
    }
    out
}

/// String built-ins the optimizing tier runs through a direct helper
/// (guarded by the callee's native function).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StrOp {
    /// `s.charCodeAt(i)`: an int32 (deopt when `s` is not a string or `i`
    /// not an index of it).
    CharCodeAt,
    /// `String.fromCharCode(c)`: a one-unit string.
    FromCharCode,
    /// `a.push(v)`: an append to a dense Array (deopt otherwise), the new
    /// length as an int32.
    ArrayPush,
}

impl StrOp {
    /// The holder of the built-in (a path from the global object) and its
    /// name.
    pub(crate) fn builtin(self) -> (&'static str, &'static str) {
        match self {
            StrOp::CharCodeAt => ("String.prototype", "charCodeAt"),
            StrOp::FromCharCode => ("String", "fromCharCode"),
            StrOp::ArrayPush => ("Array.prototype", "push"),
        }
    }
}

/// A string built-in call the optimizing tier runs directly: the
/// function, the address of the built-in's native behaviour and its
/// offset in the native data.
pub(crate) type StrCall = (StrOp, usize, usize);

/// One-argument `Call`s of `charCodeAt` / `fromCharCode` (`(pc, op)`); the
/// caller resolves the built-ins.
pub(crate) fn str_candidates(code: &Source) -> Vec<(usize, StrOp)> {
    let mut out = Vec::new();
    for (pc, insn) in code.insns.iter().enumerate() {
        let Insn::Call {
            callee, argc: 1, ..
        } = *insn
        else {
            continue;
        };
        let op = match callee_name(code, pc, callee) {
            Some("charCodeAt") => StrOp::CharCodeAt,
            Some("fromCharCode") => StrOp::FromCharCode,
            Some("push") => StrOp::ArrayPush,
            _ => continue,
        };
        out.push((pc, op));
    }
    out
}

/// A deopt reason recorded by `rt::h_deopt`: a guard of the instruction at
/// the pc, or the entry check of a register at an entry point.
pub(crate) const REASON_ENTRY: u32 = 1 << 24;
/// Deopt reason of a bail-out of the call at the pc (in the low bits)
/// that optimized code ran inline (see `crate::inline`).
pub(crate) const REASON_INLINE: u32 = 1 << 25;
/// Deopt reason of a check that `ir::passes::licm` hoisted out of a loop,
/// for the instruction at the pc (in the low bits): the next compilation
/// hoists none of its checks.
pub(crate) const REASON_HOISTED: u32 = 1 << 26;
/// Deopt reason of a dense element access compiled to deoptimize on a
/// miss (a hole, an index outside the elements, another receiver;
/// design-jsir.md §14.30), for the instruction at the pc (in the low
/// bits): the next compilation keeps the VM bridge for its misses.
pub(crate) const REASON_DENSE: u32 = 1 << 27;
/// With [`REASON_HOISTED`]: the hoisted `CheckPacked` of the Array whose
/// `length` the instruction at the pc loads failed (its elements are
/// shorter: trailing holes); the next compilation hoists that length and
/// the Array's views without it (design-jsir.md §14.30).
pub(crate) const REASON_PACKED: u32 = 1 << 28;
/// Deopt reason of a slow path that escape analysis replaced by a deopt
/// (design-jsir.md §5.4, §14.31: an inline guard's or a store's), in code
/// run inline at the call (or `new`) at the pc in the low bits: the next
/// compilation keeps every slow path there.
pub(crate) const REASON_SINK: u32 = 1 << 29;
/// With [`REASON_INLINE`]: the guard or an argument check of a direct
/// WebAssembly call in code run inline at the call at the pc in the low
/// bits failed (`Op::CallWasm`): the next compilation calls through the
/// generic path there.
pub(crate) const REASON_WASM: u32 = 1 << 30;
/// Deopt reason of the int32 check of a counter the plan speculated to be
/// an int32 (see [`counters`]), for the `Star` / `Mov` at the pc (in the
/// low bits): the next compilation speculates a Float64 there.
pub(crate) const REASON_INT: u32 = 1 << 31;

/// `OXJS_IR_INT_COUNTERS=0`: counters loaded as values of no known type
/// are speculated to be Float64, not int32.
fn int_counters() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| super::env_flag("OXJS_IR_INT_COUNTERS").unwrap_or(true))
}

/// Registers the code increments or decrements (`Inc` / `Dec` stored back
/// into the register): loop counters and indices. Where such a register
/// takes a value of no known type (a parameter, an element), the plan
/// speculates an int32 rather than a Float64, so the counter's arithmetic,
/// compares and element indices stay integer (perf item 7 of
/// `docs/perf-compute-20261218.md`, `am3`'s Float64 counters).
fn counters(insns: &[Insn], nr: usize) -> Vec<bool> {
    let mut c = vec![false; nr];
    for w in insns.windows(2) {
        if let [Insn::Unary(UnOp::Inc | UnOp::Dec), Insn::Star(r)] = *w
            && let Some(b) = c.get_mut(r as usize)
        {
            *b = true;
        }
    }
    c
}

/// Whether dense element accesses may deoptimize on a miss
/// (design-jsir.md §14.30; `OXJS_IR_DENSE=0`: they take the VM bridge as
/// before, which makes their loops run JavaScript as far as the passes
/// know). Needs `ir::ranges`.
pub(crate) fn dense_deopts() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| super::ranges() && super::env_flag("OXJS_IR_DENSE").unwrap_or(true))
}

/// What the optimizing tier knows about a code block.
#[derive(Debug)]
pub(crate) struct Plan {
    /// Representation of each register.
    pub(crate) rep: Vec<Rep>,
    /// Type of each register (its values wherever it is defined).
    pub(crate) ty: Vec<Ty>,
    /// Type of the accumulator before each instruction.
    pub(crate) acc_in: Vec<Ty>,
    /// Whether operands of type `Any` may be speculated at each pc.
    pub(crate) spec: Vec<bool>,
    /// Pcs whose guards failed before.
    pub(crate) failed: Vec<bool>,
    /// Entry points (pc 0, loop headers, handler targets).
    pub(crate) entry: Vec<bool>,
    /// Unboxed registers to load at each entry point.
    pub(crate) entry_loads: Vec<Vec<u32>>,
    /// Must-defined registers before each instruction.
    pub(crate) mustdef: Vec<Regs>,
    /// Registers that may be read before they are written, from each pc
    /// on (handler edges included).
    pub(crate) live: Vec<Regs>,
    /// Registers whose entry check failed before (`REASON_ENTRY`): not
    /// speculated at entries again.
    pub(crate) entry_failed: Vec<bool>,
    /// Instructions whose hoisted checks failed (see [`REASON_HOISTED`]).
    pub(crate) no_hoist: Vec<bool>,
    /// `length` loads whose hoisted `CheckPacked` failed
    /// ([`REASON_PACKED`]).
    pub(crate) no_packed: Vec<bool>,
    /// Calls whose replaced slow paths deopted before ([`REASON_SINK`]);
    /// all of them after two such deopts.
    pub(crate) no_sink: Vec<bool>,
    /// The entry points the compiled code has (a subset of `entry`: pc 0,
    /// the handler targets and at most one loop header, the OSR entry of
    /// design-jsir.md §7.3); set by the caller of [`analyze`] (all of
    /// `entry` until then).
    pub(crate) code_entry: Vec<bool>,
    /// Unboxed registers read by each instruction (to flush before a
    /// generic instruction).
    pub(crate) reads: Vec<Vec<u32>>,
    /// Whether the accumulator may be read before it is overwritten, from
    /// each pc on.
    pub(crate) acc_live: Vec<bool>,
    /// Whether an exception handler of the code covers each pc (a throw
    /// there may continue this frame in the VM before compiled code sees
    /// the exit, so generic instructions write back every unboxed register).
    pub(crate) covered: Vec<bool>,
    /// Element accesses compiled for typed arrays (others: dense elements).
    pub(crate) typed: Vec<bool>,
    /// Typed-array loads of int32 element kinds only (others deoptimize).
    pub(crate) typed_int: Vec<bool>,
    /// Dense element accesses whose misses deoptimize
    /// ([`REASON_DENSE`]): the site's feedback saw no miss, and none of its
    /// dense deopts happened before (others take the VM bridge on a miss).
    pub(crate) dense: Vec<bool>,
    /// `GetNamed` of an Array's `length` (an unboxed int32).
    pub(crate) array_length: Vec<bool>,
    /// `Math` calls run inline.
    pub(crate) math: Vec<Option<MathCall>>,
    /// String built-in calls run through a direct helper.
    pub(crate) strcall: Vec<Option<StrCall>>,
    /// `GetNamed` of a primitive string's `length` (an unboxed int32).
    pub(crate) str_length: Vec<bool>,
    /// `GetNamed` (own data property) whose value is speculated to be a
    /// Number: it goes straight into the following `Star`'s register.
    pub(crate) named_num: Vec<bool>,
    /// `GetNamed` of a monomorphic own data property (the site's shape as
    /// an immediate, deopt on a miss) into the accumulator.
    pub(crate) named_obj: Vec<bool>,
    /// Calls run inline (see `crate::inline`).
    pub(crate) inline: Vec<Option<std::sync::Arc<crate::inline::InlineCall>>>,
    /// Named loads compiled without a deopt on a miss
    /// ([`super::graph::Op::LoadNamedSoft`], design-jsir.md §14.22).
    pub(crate) soft_named: Vec<bool>,
}

/// Whether `insn` overwrites the accumulator without reading it (`Some(true)`),
/// leaves it alone without reading it (`Some(false)`), or may read it (`None`).
fn acc_effect(insn: &Insn) -> Option<bool> {
    match insn {
        Insn::LdaUndefined
        | Insn::LdaNull
        | Insn::LdaTrue
        | Insn::LdaFalse
        | Insn::LdaHole
        | Insn::LdaInt(_)
        | Insn::LdaConst(_)
        | Insn::Ldar(_)
        | Insn::LdaThisArg
        | Insn::LdaArg(_)
        | Insn::LdaEnv { .. }
        | Insn::LdaGlobal { .. }
        | Insn::CreateClosure(_)
        | Insn::CreateObject { .. }
        | Insn::CreateArray
        | Insn::GetNamed { .. }
        | Insn::BinaryReg { .. }
        | Insn::BinaryInt { .. }
        | Insn::Call { .. }
        | Insn::New { .. } => Some(true),
        Insn::Mov { .. } | Insn::Jump(_) | Insn::Nop | Insn::JumpIfIntEq { .. } => Some(false),
        _ => None,
    }
}

impl Plan {
    pub(crate) fn unboxed(&self, r: u32) -> bool {
        self.rep.get(r as usize).is_some_and(|&x| x != Rep::Boxed)
    }

    /// The type a read of register `r` yields.
    pub(crate) fn reg_ty(&self, r: u32) -> Ty {
        self.ty.get(r as usize).copied().unwrap_or(Ty::Any)
    }

    /// Unboxed registers to flush at an exit from instruction `pc`.
    pub(crate) fn exit_regs(&self, pc: usize) -> Vec<u32> {
        let Some(m) = self.mustdef.get(pc) else {
            return Vec::new();
        };
        (0..self.rep.len() as u32)
            .filter(|&r| self.unboxed(r) && m.has(r))
            .collect()
    }

    /// A readable dump (`OXJS_OPT_DUMP`).
    pub(crate) fn dump(&self, code: &Source) -> String {
        use std::fmt::Write;
        let mut s = String::new();
        let regs: Vec<String> = self
            .rep
            .iter()
            .enumerate()
            .map(|(r, rep)| format!("r{r}:{rep:?}/{:?}", self.ty[r]))
            .collect();
        let _ = writeln!(s, "registers: {}", regs.join(" "));
        for (pc, insn) in code.insns.iter().enumerate() {
            let md: Vec<String> = (0..self.rep.len() as u32)
                .filter(|&r| self.unboxed(r) && self.mustdef[pc].has(r))
                .map(|r| format!("r{r}"))
                .collect();
            let _ = writeln!(
                s,
                "{pc:5} {:<40} acc {:?}{}{}{} def [{}]{}",
                format!("{insn:?}"),
                self.acc_in[pc],
                if self.acc_live[pc] { " live" } else { "" },
                if self.entry[pc] { " ENTRY" } else { "" },
                if self.spec[pc] { "" } else { " nospec" },
                md.join(" "),
                if self.entry_loads[pc].is_empty() {
                    String::new()
                } else {
                    format!(" loads {:?}", self.entry_loads[pc])
                }
            );
        }
        s
    }

    /// Whether the plan unboxes any register or inlines a call.
    pub(crate) fn unboxes(&self) -> bool {
        self.rep.iter().any(|&r| r != Rep::Boxed) || self.inline.iter().any(Option::is_some)
    }

    /// Whether optimizing pays: the plan unboxes something and the code
    /// runs enough instructions on unboxed values, in a loop or compared
    /// with its generic instructions. Code that mostly calls, allocates and
    /// accesses objects gains nothing and pays the write-backs around its
    /// generic instructions and an extra entry layer per call.
    pub(crate) fn useful(&self, code: &Source) -> bool {
        match useful_rule() {
            UsefulRule::Opt1 => self.useful_opt1(code),
            UsefulRule::All => true,
            UsefulRule::Jsir => self.useful_jsir(code),
        }
    }

    /// opt1's rule (see [`Self::useful`]).
    fn useful_opt1(&self, code: &Source) -> bool {
        // opt1's size limit.
        if !self.unboxes() || code.insns.len() > 500 {
            return false;
        }
        let (native, generic) = self.weights(code, None);
        // Loops: at least a third of their weight runs on unboxed values,
        // and they are at least a quarter of the code. Below that the
        // optimized code runs no faster than the baseline's and only its
        // compilation costs: box2d's 240-430 instruction functions, mostly
        // property accesses around a short loop, take tens of milliseconds
        // of compilation each on a worker thread, which slows the main
        // thread through the shared caches and memory bandwidth; a loop
        // that mostly calls (delta-blue's `Plan.execute`) pays write-backs
        // around each call.
        let l = in_loop(code);
        let (loop_native, loop_generic) = self.weights(code, Some(&l));
        // Inlined calls pay on their own (the code around them is the
        // baseline's) when one runs in a loop. Straight-line code with
        // inlined calls was measured too (a plan with at least one
        // inlined call per 36 generic weight): box2d lost 10% to the
        // compilations of its many straight-line methods. Large functions
        // need the numeric rules (box2d's 400-instruction functions with
        // one inlined call in a loop cost more to compile than they gain).
        let inlined = |only: Option<&[bool]>| {
            self.inline
                .iter()
                .enumerate()
                .filter(|&(pc, c)| c.is_some() && only.is_none_or(|o| o[pc]))
                .count()
        };
        (loop_native >= 4
            && 2 * loop_native >= loop_generic
            && 4 * (loop_native + loop_generic) >= native + generic)
            || 2 * native >= 3 * generic.max(4)
            || (inlined(Some(&l)) > 0 && code.insns.len() <= INLINE_CALLER_MAX_INSNS)
    }

    /// Unboxed arithmetic in loops: the instructions in loop bodies that
    /// compute on unboxed Numbers (arithmetic, comparisons, `Math` calls,
    /// numeric element accesses), and the loop bodies' whole JSIR weight
    /// (gain and generic, see [`Self::jsir_weights`]).
    pub(crate) fn loop_numeric(&self, code: &Source) -> (usize, usize) {
        let l = in_loop(code);
        let mut numeric = 0;
        for (pc, insn) in code.insns.iter().enumerate() {
            if !l[pc] || self.inline[pc].is_some() {
                continue;
            }
            let arith = matches!(
                insn,
                Insn::Binary { .. }
                    | Insn::BinaryReg { .. }
                    | Insn::BinaryInt { .. }
                    | Insn::Unary(_)
                    | Insn::GetKeyed { .. }
                    | Insn::SetKeyed { .. }
            ) || (matches!(insn, Insn::Call { .. }) && self.math[pc].is_some());
            if arith && self.insn_weights(pc, insn).0 > 0 {
                numeric += 1;
            }
        }
        let (gain, generic) = self.jsir_weights(code, Some(&l));
        (numeric, gain + generic)
    }

    /// Whether JSIR code of this plan compiles with Cranelift's
    /// optimization passes under `OXJS_IR_BACKEND=auto` (see
    /// [`super::Backend::Auto`]): small code, whose compilation is cheap,
    /// and code whose loops mostly compute on unboxed Numbers, where the
    /// e-graph pass (GVN, constant folding, LICM of the arithmetic) and the
    /// better register allocation pay. Large generic code, where most of
    /// the compile time goes, compiles without them.
    pub(crate) fn prefers_opt(&self, code: &Source) -> bool {
        let (small, min, ratio) = super::auto_params();
        if code.insns.len() <= small {
            return true;
        }
        let (numeric, total) = self.loop_numeric(code);
        numeric >= min && ratio * numeric >= total
    }

    /// The weights of the whole code and of its loop bodies (`OXJS_JIT_STATS`).
    pub(crate) fn weight_profile(&self, code: &Source) -> [usize; 4] {
        // JSIR's weights under JSIR's rule (gain, generic).
        let l = in_loop(code);
        let w = |only| {
            if useful_rule() == UsefulRule::Jsir {
                self.jsir_weights(code, only)
            } else {
                self.weights(code, only)
            }
        };
        let (n, g) = w(None);
        let (ln, lg) = w(Some(&l));
        [n, g, ln, lg]
    }

    /// Instructions lowered on unboxed values and generic ones (calls
    /// weigh more: each pays write-backs and the call path).
    fn weights(&self, code: &Source, only: Option<&[bool]>) -> (usize, usize) {
        let mut native = 0;
        let mut generic = 0;
        for (pc, insn) in code.insns.iter().enumerate() {
            if only.is_some_and(|o| !o[pc]) {
                continue;
            }
            let (n, g) = self.insn_weights(pc, insn);
            native += n;
            generic += g;
        }
        (native, generic)
    }

    /// Instruction `pc`'s (native, generic) weight for [`Self::weights`].
    fn insn_weights(&self, pc: usize, insn: &Insn) -> (usize, usize) {
        let k = |op, l, r| binary_kind(op, l, r, self.spec[pc], self.failed[pc]);
        let is_native = match *insn {
            Insn::Binary { op, lhs } => {
                matches!(k(op, self.reg_ty(lhs), self.acc_in[pc]), OpKind::Native(_))
            }
            Insn::BinaryReg { op, lhs, rhs } => {
                matches!(k(op, self.reg_ty(lhs), self.reg_ty(rhs)), OpKind::Native(_))
            }
            Insn::BinaryInt { op, lhs, .. } => {
                matches!(k(op, self.reg_ty(lhs), Ty::I32), OpKind::Native(_))
            }
            Insn::Unary(op) => matches!(
                unary_kind(op, self.acc_in[pc], self.spec[pc], self.failed[pc]),
                OpKind::Native(_)
            ),
            Insn::Ldar(r) | Insn::Star(r) => self.unboxed(r),
            Insn::Mov { src, dst } => self.unboxed(src) || self.unboxed(dst),
            Insn::GetKeyed { .. } => self.acc_in[pc].is_num(),
            Insn::SetKeyed { key, .. } => self.reg_ty(key).is_num(),
            Insn::GetNamed { .. } => {
                self.array_length[pc] || self.named_num[pc] || self.str_length[pc]
            }
            Insn::Call { .. } => self.math[pc].is_some() || self.strcall[pc].is_some(),
            _ => false,
        };
        if self.inline[pc].is_some() {
            // The call's machinery and the callee's own entry are gone.
            (INLINE_WEIGHT, 0)
        } else if is_native {
            (1, 0)
        } else {
            (
                0,
                match insn {
                    Insn::Call { .. }
                    | Insn::CallSpread { .. }
                    | Insn::CallEval { .. }
                    | Insn::New { .. }
                    | Insn::NewSpread { .. } => 3,
                    Insn::Jump(_)
                    | Insn::JumpIfTrue(_)
                    | Insn::JumpIfFalse(_)
                    | Insn::LdaInt(_)
                    | Insn::LdaConst(_)
                    | Insn::Return
                    | Insn::RequireObjectCoercible
                    | Insn::Nop => 0,
                    _ => 1,
                },
            )
        }
    }

    /// Whether named access `pc` (site `ic`) becomes JSIR field operations
    /// (design-jsir.md §14.20): an own data property of 1-4 shapes, or a
    /// prototype data or missing property (loads), and the site did not
    /// fail in this code.
    fn field_site(&self, code: &Source, pc: usize, ic: u32, load: bool) -> bool {
        if self.failed[pc] || code.ic_addr(ic).is_none() {
            return false;
        }
        let own = code.own_data_cases(ic).len();
        (1..=4).contains(&own) || (load && code.proto_chain(ic).is_some())
    }

    /// JSIR's weights (design-jsir.md §14.20): what the optimizing tier
    /// makes cheaper than the baseline (opt1's native weight, plus the
    /// named accesses that become field operations: 1 for one whose
    /// object has no shape fact yet, 2 for one whose shape check the facts
    /// pass removes, its object having been checked since the last
    /// instruction that forgets facts) and the generic weight (opt1's,
    /// without those accesses and without register moves, which are SSA
    /// renames in JSIR). Facts are forgotten at jump targets (joins) and
    /// at every generic instruction (a bridge may change any shape).
    fn jsir_weights(&self, code: &Source, only: Option<&[bool]>) -> (usize, usize) {
        let n = code.insns.len();
        let mut join = vec![false; n];
        for i in &code.insns {
            if let Some(t) = crate::codegen::target(i)
                && let Some(x) = join.get_mut(t as usize)
            {
                *x = true;
            }
        }
        let mut gain = 0;
        let mut generic = 0;
        let mut checked: Vec<u32> = Vec::new();
        for (pc, insn) in code.insns.iter().enumerate() {
            if join[pc] {
                checked.clear();
            }
            let counted = only.is_none_or(|o| o[pc]);
            let field = match *insn {
                Insn::GetNamed { obj, ic, .. } if self.field_site(code, pc, ic, true) => Some(obj),
                Insn::SetNamed { obj, ic, .. } if self.field_site(code, pc, ic, false) => Some(obj),
                _ => None,
            };
            let (g, x) = if let Some(obj) = field {
                let w = if checked.contains(&obj) {
                    2
                } else {
                    checked.push(obj);
                    1
                };
                (w, 0)
            } else {
                match *insn {
                    Insn::Ldar(_) | Insn::Mov { .. } => (0, 0),
                    Insn::Star(r) => {
                        checked.retain(|&c| c != r);
                        (0, 0)
                    }
                    _ => {
                        let (n, g) = self.insn_weights(pc, insn);
                        if g > 0 {
                            checked.clear();
                        }
                        (n, g)
                    }
                }
            };
            if let Insn::Mov { dst, .. } = *insn {
                checked.retain(|&c| c != dst);
            }
            if counted {
                gain += g;
                generic += x;
            }
        }
        (gain, generic)
    }

    /// Which named loads compile without a deopt (design-jsir.md §14.22):
    /// under JSIR's rule, all of a function that its loop clauses do not
    /// admit (generic code, admitted for its gain alone), and with
    /// `OXJS_IR_SOFT=site` those outside loops of the others.
    pub(crate) fn soft(&self, code: &Source) -> Soft {
        let mode = soft_mode();
        let generic = self.generic(code);
        let fallback = if generic && !generic_numbers() {
            Soft::NumbersOnly
        } else {
            Soft::None
        };
        if mode == SoftMode::Off || useful_rule() != UsefulRule::Jsir {
            return fallback;
        }
        if generic {
            let named_failed = self.failed.iter().enumerate().any(|(pc, &f)| {
                f && matches!(
                    code.insns[pc],
                    Insn::GetNamed { .. } | Insn::SetNamed { .. }
                )
            });
            if mode == SoftMode::After && !named_failed {
                fallback
            } else {
                Soft::All
            }
        } else if mode == SoftMode::Site {
            Soft::OutsideLoops
        } else {
            Soft::None
        }
    }

    /// Whether the code is generic code under JSIR's rule: admitted for
    /// its gain alone, not by the loop clauses (design-jsir.md §14.22).
    pub(crate) fn generic(&self, code: &Source) -> bool {
        useful_rule() == UsefulRule::Jsir && !self.loop_admitted(code)
    }

    /// Whether JSIR's loop clauses admit the code (see
    /// [`Self::useful_jsir`]).
    fn loop_admitted(&self, code: &Source) -> bool {
        let l = in_loop(code);
        let (gain, generic) = self.jsir_weights(code, None);
        let (loop_gain, loop_generic) = self.jsir_weights(code, Some(&l));
        let inlined_in_loop = self
            .inline
            .iter()
            .enumerate()
            .any(|(pc, c)| c.is_some() && l[pc]);
        (loop_gain >= 4
            && 2 * loop_gain >= loop_generic
            && 4 * (loop_gain + loop_generic) >= gain + generic)
            || (inlined_in_loop && code.insns.len() <= INLINE_CALLER_MAX_INSNS)
    }

    /// Whether a function JSIR's rule refuses still pays under the
    /// template baseline (`OXJS_TPL_JSIR_OPS=0`: never): at most
    /// [`TEMPLATE_OPS_MAX_INSNS`] instructions, with at least one operator
    /// (a stub call in T1', inline code in JSIR) per 8 units of generic
    /// weight.
    pub(crate) fn template_ops_pay(&self, code: &Source) -> bool {
        if !template_ops_on() || code.insns.len() > TEMPLATE_OPS_MAX_INSNS {
            return false;
        }
        let ops = code
            .insns
            .iter()
            .filter(|i| {
                matches!(
                    i,
                    Insn::Binary { .. }
                        | Insn::BinaryReg { .. }
                        | Insn::BinaryInt { .. }
                        | Insn::Unary(_)
                )
            })
            .count();
        let (_, generic) = self.jsir_weights(code, None);
        ops >= 2 && 8 * ops >= generic
    }

    /// JSIR's rule (design-jsir.md §14.20): opt1's thresholds on JSIR's
    /// weights ([`Self::jsir_weights`]).
    fn useful_jsir(&self, code: &Source) -> bool {
        let (gain, generic) = self.jsir_weights(code, None);
        // The compile-time budget: JSIR compiles at about 65-115 us per
        // instruction on a worker (design-jsir.md §14.20), so a function
        // above `LARGE_INSNS` must show a gain of at least one unit per
        // `LARGE_DENSITY` instructions.
        let n = code.insns.len();
        if n > LARGE_INSNS && LARGE_DENSITY * gain < n {
            return false;
        }
        (gain > 0 && useful_ratio() * gain >= generic) || self.loop_admitted(code)
    }
}

/// Whether each instruction lies between a loop header and one of its
/// back-edges.
pub(crate) fn in_loop(code: &Source) -> Vec<bool> {
    let mut l = vec![false; code.insns.len()];
    for (pc, i) in code.insns.iter().enumerate() {
        if let Some(t) = crate::codegen::target(i)
            && (t as usize) <= pc
        {
            for x in &mut l[t as usize..=pc] {
                *x = true;
            }
        }
    }
    l
}

/// Whether a failed named site also turns off the sites on the same object
/// register (`OXJS_IR_NAMED_SIBLINGS=0`: not) and the polymorphic sites
/// (`OXJS_IR_NAMED_POLY=0`: not).
fn named_related() -> (bool, bool) {
    static ON: std::sync::OnceLock<(bool, bool)> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = |k: &str| std::env::var(k).map_or(true, |v| v.trim() != "0");
        (on("OXJS_IR_NAMED_SIBLINGS"), on("OXJS_IR_NAMED_POLY"))
    })
}

/// Whether the arguments of the calls that ask for optimized code say
/// which argument registers hold Numbers (`OXJS_IR_ARG_HINTS=0`: not; all
/// of them are speculated then, as far as the code's operators suggest).
pub(crate) fn arg_hints() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_ARG_HINTS").map_or(true, |v| v.trim() != "0"))
}

/// Whether a failed named site turns off the field operations of the
/// sites that saw its shapes (`OXJS_IR_NAMED_GROUPS=0`: only its own).
fn named_groups() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_NAMED_GROUPS").map_or(true, |v| v.trim() != "0"))
}

/// Whether `insn` is an equality operator: generic code (design-jsir.md
/// §14.22) does not speculate its operands to be Numbers (it compares
/// objects and strings more often than Numbers, and the generic compare
/// of two words is cheap).
fn equality(insn: &Insn) -> bool {
    matches!(
        *insn,
        Insn::Binary { op, .. } | Insn::BinaryReg { op, .. } | Insn::BinaryInt { op, .. }
            if matches!(op, BinOp::Eq | BinOp::NotEq | BinOp::StrictEq | BinOp::StrictNotEq)
    )
}

/// Analyses `code`; `failed`: deopt reasons recorded so far.
#[allow(clippy::too_many_arguments)]
pub(crate) fn analyze(
    code: &Source,
    failed: &[u32],
    inline: bool,
    math_calls: &[(usize, MathCall)],
    str_calls: &[(usize, StrCall)],
    conservative: bool,
    inlines: &[(usize, std::sync::Arc<crate::inline::InlineCall>)],
    soft: Soft,
) -> Option<Plan> {
    let n = code.insns.len();
    let nr = code.num_regs as usize;
    if n == 0 || n > max_insns() || code.num_regs > OPT_MAX_REGS {
        return None;
    }
    let insns = &code.insns;
    let mut failed_pc = vec![false; n];
    let mut force_boxed = vec![false; nr];
    let mut no_hoist = vec![false; n];
    let mut no_packed = vec![false; n];
    let mut dense_failed = vec![false; n];
    let mut no_sink = vec![false; n];
    let mut no_int = vec![false; n];
    for &f in failed {
        if f == crate::rt::FORCED_EXIT {
            continue;
        }
        if f & REASON_INT != 0 {
            if let Some(b) = no_int.get_mut((f & 0xff_ffff) as usize) {
                *b = true;
            }
            continue;
        }
        if f & REASON_SINK != 0 {
            if let Some(b) = no_sink.get_mut((f & 0xff_ffff) as usize) {
                *b = true;
            }
            continue;
        }
        if f & REASON_INLINE != 0 {
            continue;
        }
        if f & REASON_DENSE != 0 {
            if let Some(b) = dense_failed.get_mut((f & 0xff_ffff) as usize) {
                *b = true;
            }
            continue;
        }
        if f & REASON_HOISTED != 0 {
            let flags = if f & REASON_PACKED != 0 {
                &mut no_packed
            } else {
                &mut no_hoist
            };
            if let Some(b) = flags.get_mut((f & 0xff_ffff) as usize) {
                *b = true;
            }
            continue;
        }
        if f & REASON_ENTRY != 0 {
            if let Some(b) = force_boxed.get_mut((f & 0xff_ffff) as usize) {
                *b = true;
            }
        } else if let Some(b) = failed_pc.get_mut(f as usize) {
            *b = true;
        }
    }
    // Two sink deopts in a function: no slow path of it is replaced any
    // more (one recompilation per replaced call otherwise).
    if no_sink.iter().filter(|&&b| b).count() >= 2 {
        no_sink.iter_mut().for_each(|b| *b = true);
    }

    // ---------------------------------------------------- CFG, entries
    let mut succ: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut entry = vec![false; n];
    entry[0] = true;
    let covering = |pc: usize| -> Vec<&Handler> {
        code.handlers
            .iter()
            .filter(|h| (h.start as usize..h.end as usize).contains(&pc))
            .collect()
    };
    for (pc, insn) in insns.iter().enumerate() {
        if falls_through(insn) && pc + 1 < n {
            succ[pc].push(pc + 1);
        }
        if let Some(t) = crate::codegen::target(insn) {
            let t = t as usize;
            if t < n {
                succ[pc].push(t);
                if t <= pc {
                    entry[t] = true;
                }
            }
        }
    }
    let mut handler_succ: Vec<Vec<usize>> = vec![Vec::new(); n];
    for h in &code.handlers {
        if (h.target as usize) < n {
            entry[h.target as usize] = true;
        }
    }
    for (pc, hs) in handler_succ.iter_mut().enumerate() {
        // Only the innermost handler catches; outer ones are reached from
        // the inner handler's code (which is covered by them).
        if let Some(h) = covering(pc).first()
            && (h.target as usize) < n
        {
            hs.push(h.target as usize);
        }
    }

    // ------------------------------------------------- must-defined
    let mut rd = Vec::new();
    let mut wr = Vec::new();
    let mut mustdef: Vec<Regs> = (0..n).map(|_| Regs::full(nr)).collect();
    mustdef[0] = Regs::empty(nr);
    let mut work: Vec<usize> = (0..n).collect();
    let mut queued = vec![true; n];
    while let Some(pc) = work.pop() {
        queued[pc] = false;
        writes(&insns[pc], &mut wr);
        let mut out = mustdef[pc].clone();
        for &w in &wr {
            out.set(w);
        }
        for &s in succ[pc].iter() {
            if mustdef[s].and(&out) && !queued[s] {
                queued[s] = true;
                work.push(s);
            }
        }
        // A throw happens before the instruction's writes.
        let before = mustdef[pc].clone();
        for &s in handler_succ[pc].iter() {
            if mustdef[s].and(&before) && !queued[s] {
                queued[s] = true;
                work.push(s);
            }
        }
    }
    // Handler targets and pc 0 are reached from outside too: the entry at
    // pc 0 has nothing defined; a handler target what its range defines.
    for (pc, insn) in insns.iter().enumerate() {
        reads(insn, &mut rd);
        for &r in &rd {
            if (r as usize) < nr && !mustdef[pc].has(r) {
                force_boxed[r as usize] = true;
            }
        }
    }

    // ------------------------------------------------ evidence, uses
    let mut evidence = vec![false; nr];
    let mut native_use = vec![false; nr];
    for (pc, insn) in insns.iter().enumerate() {
        match *insn {
            Insn::Binary { op, lhs } | Insn::BinaryInt { op, lhs, .. } => {
                native_use[lhs as usize] = true;
                if op != BinOp::Add && !matches!(op, BinOp::InstanceOf | BinOp::In) {
                    evidence[lhs as usize] = true;
                }
            }
            Insn::BinaryReg { op, lhs, rhs } => {
                native_use[lhs as usize] = true;
                native_use[rhs as usize] = true;
                if op != BinOp::Add && !matches!(op, BinOp::InstanceOf | BinOp::In) {
                    evidence[lhs as usize] = true;
                    evidence[rhs as usize] = true;
                }
            }
            Insn::JumpIfIntEq { reg, .. } => {
                native_use[reg as usize] = true;
                evidence[reg as usize] = true;
            }
            Insn::Ldar(r) => native_use[r as usize] = true,
            Insn::Mov { src, .. } => native_use[src as usize] = true,
            Insn::SetKeyed { key, .. } => native_use[key as usize] = true,
            Insn::Star(r) if pc > 0 => {
                let numeric = match insns[pc - 1] {
                    Insn::LdaInt(_) => true,
                    Insn::LdaConst(c) => {
                        matches!(code.consts.get(c as usize), Some(ConstKind::Number(_)))
                    }
                    Insn::Binary { op, .. }
                    | Insn::BinaryReg { op, .. }
                    | Insn::BinaryInt { op, .. } => {
                        !matches!(op, BinOp::Add | BinOp::Exp | BinOp::InstanceOf | BinOp::In)
                            && !relational(op)
                    }
                    Insn::Unary(UnOp::Inc | UnOp::Dec | UnOp::Neg | UnOp::BitNot) => true,
                    _ => false,
                };
                evidence[r as usize] |= numeric;
            }
            _ => {}
        }
    }
    let mut math: Vec<Option<MathCall>> = vec![None; n];
    for &(pc, m) in math_calls {
        if pc < n && !failed_pc[pc] && inline {
            math[pc] = Some(m);
            if let Insn::Call { args, argc, .. } = insns[pc] {
                for a in args..args + argc {
                    if let Some(e) = evidence.get_mut(a as usize) {
                        *e = true;
                        native_use[a as usize] = true;
                    }
                }
            }
        }
    }
    let mut strcall: Vec<Option<StrCall>> = vec![None; n];
    for &(pc, s) in str_calls {
        if pc < n && !failed_pc[pc] && inline {
            strcall[pc] = Some(s);
            if let Insn::Call { args, .. } = insns[pc]
                && s.0 != StrOp::ArrayPush
                && let Some(e) = evidence.get_mut(args as usize)
            {
                *e = true;
                native_use[args as usize] = true;
            }
        }
    }
    // Registers some instruction uses as an object (a property access's
    // base, a callee): bytecode temporaries are reused, and a temporary
    // that holds an object in one expression and a Number in another would
    // fail its Number guard at each store of an object (one recompilation
    // per site). Such registers stay boxed.
    let mut object_use = vec![false; nr];
    for insn in insns.iter() {
        let r = match *insn {
            Insn::GetNamed { obj, .. }
            | Insn::GetKeyed { obj, .. }
            | Insn::SetNamed { obj, .. }
            | Insn::SetKeyed { obj, .. }
            | Insn::DeleteKeyed { obj }
            | Insn::GetMethod { obj, .. }
            | Insn::GetPrivate { obj }
            | Insn::SetPrivate { obj, .. }
            | Insn::DefineNamed { obj, .. }
            | Insn::DefineOwn { obj, .. } => obj,
            Insn::Call { callee, .. }
            | Insn::CallEval { callee, .. }
            | Insn::CallSpread { callee, .. }
            | Insn::New { callee, .. }
            | Insn::NewSpread { callee, .. } => callee,
            _ => continue,
        };
        if let Some(o) = object_use.get_mut(r as usize) {
            *o = true;
        }
    }
    let candidate: Vec<bool> = (0..nr)
        .map(|r| evidence[r] && native_use[r] && !force_boxed[r] && !object_use[r])
        .collect();
    let counter = if int_counters() {
        counters(insns, nr)
    } else {
        vec![false; nr]
    };

    // ------------------------------------------- feedback, speculation
    let feedback = code.feedback.as_deref();
    // Deopts by kind of speculation: a kind that failed at two places of
    // the code is turned off for the whole code (neighbouring instructions
    // usually fail the same way, one recompilation at a time otherwise).
    // Not for named property accesses (design-jsir.md §14.16): a site
    // whose field operation failed reads the site at run time instead
    // (`LoadNamedSiteOrHole`, the bridge for stores), and so does every
    // site that saw one of its shapes (below); the other sites keep their
    // field operations.
    let mut kinds = [0u32; 4];
    for (pc, &f) in failed_pc.iter().enumerate() {
        if f {
            let k = match insns[pc] {
                Insn::GetNamed { .. } | Insn::SetNamed { .. } => 0,
                Insn::Star(_) | Insn::Mov { .. } => 1,
                Insn::GetKeyed { .. } | Insn::SetKeyed { .. } => 2,
                _ => 3,
            };
            kinds[k] += 1;
        }
    }
    if kinds[0] > 0 && named_groups() {
        // The receiver shapes of the failed named sites (the sites hold
        // the shapes seen since the deopt): objects of those shapes are
        // churning (constructors created again, prototypes replaced), so
        // the other sites that saw them would fail next, one
        // recompilation each.
        // Also (design-jsir.md §14.21) the sites on the same object
        // register as a failed one (the object whose shape was not the
        // expected one is read there too) and the sites that are already
        // polymorphic (2-4 shapes): a function whose named sites failed
        // sees more shapes than its sites have recorded.
        let mut bad: Vec<u32> = Vec::new();
        let mut objs: Vec<u32> = Vec::new();
        for (pc, insn) in insns.iter().enumerate() {
            if let Insn::GetNamed { obj, ic, .. } | Insn::SetNamed { obj, ic, .. } = *insn
                && failed_pc[pc]
            {
                bad.extend(code.site_shapes(ic));
                objs.push(obj);
            }
        }
        let (siblings, poly) = named_related();
        if !bad.is_empty() {
            for (pc, insn) in insns.iter().enumerate() {
                if let Insn::GetNamed { obj, ic, .. } | Insn::SetNamed { obj, ic, .. } = *insn
                    && !failed_pc[pc]
                    && (code.site_shapes(ic).iter().any(|s| bad.contains(s))
                        || (siblings && objs.contains(&obj))
                        || (poly && code.own_data_cases(ic).len() > 1))
                {
                    failed_pc[pc] = true;
                }
            }
        }
    }
    // Generic code (all its named loads soft): no Number speculation on
    // `Star` / `Mov` either (design-jsir.md §14.22: the guards of
    // temporaries that are not Numbers were most of the remaining first
    // failures); arithmetic keeps its operand speculation.
    let generic_spec_off = matches!(soft, Soft::All | Soft::NumbersOnly);
    let no_star = kinds[1] >= 2 || (generic_spec_off && !soft_keeps().0);
    // Arguments seen with something other than a Number: no Number guard
    // where they are stored into their registers (`Source::args_not_numbers`).
    if code.args_not_numbers != 0 {
        for pc in 1..n {
            if let (Insn::LdaArg(i), Insn::Star(_)) = (insns[pc - 1], insns[pc])
                && i < 64
                && code.args_not_numbers & (1 << i) != 0
            {
                failed_pc[pc] = true;
            }
        }
    }
    let loops = in_loop(code);
    let soft_named: Vec<bool> = (0..n)
        .map(|pc| {
            matches!(insns[pc], Insn::GetNamed { .. })
                && match soft {
                    Soft::None | Soft::NumbersOnly => false,
                    Soft::OutsideLoops => !loops[pc],
                    Soft::All => true,
                }
        })
        .collect();
    let no_typed = kinds[2] >= 2;
    let no_operands = kinds[3] >= 2;
    let spec: Vec<bool> = (0..n)
        .map(|pc| {
            !conservative
                && !no_operands
                && !failed_pc[pc]
                && !(generic_spec_off && !soft_keeps().1 && equality(&insns[pc]))
                && feedback
                    .and_then(|f| f.get(pc))
                    .is_none_or(|&b| b & JitInfo::SEEN_NON_NUMBER == 0)
        })
        .collect();

    // Element accesses the interpreter saw on typed arrays (and only
    // where compiled code reads objects in place).
    let typed: Vec<bool> = (0..n)
        .map(|pc| {
            inline
                && !no_typed
                && !failed_pc[pc]
                && feedback
                    .and_then(|f| f.get(pc))
                    .is_some_and(|&b| b & JitInfo::SEEN_TYPED_ARRAY != 0)
        })
        .collect();

    // Typed-array loads that only saw int32 element kinds load int32s.
    let typed_int: Vec<bool> = (0..n)
        .map(|pc| {
            typed[pc]
                && feedback
                    .and_then(|f| f.get(pc))
                    .is_some_and(|&b| b & JitInfo::SEEN_WIDE_ELEMENT == 0)
        })
        .collect();

    // Dense element accesses whose misses deoptimize: watched sites that
    // ran and never left the inline element paths (design-jsir.md §14.30;
    // after dense deopts at two places, none: neighbouring sites tend to
    // miss the same way).
    let dense_off = dense_failed.iter().filter(|&&b| b).count() >= 2 || !dense_deopts();
    let dense: Vec<bool> = (0..n)
        .map(|pc| {
            inline
                && !dense_off
                && !failed_pc[pc]
                && !dense_failed[pc]
                && matches!(insns[pc], Insn::GetKeyed { .. } | Insn::SetKeyed { .. })
                && feedback.and_then(|f| f.get(pc)).is_some_and(|&b| {
                    b & JitInfo::SEEN != 0
                        && b & JitInfo::SEEN_ELEMENT != 0
                        && b & (JitInfo::SEEN_DENSE_MISS | JitInfo::SEEN_TYPED_ARRAY) == 0
                })
        })
        .collect();

    // `length` loads whose site saw Arrays.
    let array_length: Vec<bool> = insns
        .iter()
        .enumerate()
        .map(|(pc, insn)| match *insn {
            Insn::GetNamed { ic, .. } => {
                inline && !failed_pc[pc] && code.ic_kind(ic) == oxide_js_vm::ic::kind::ARRAY_LENGTH
            }
            _ => false,
        })
        .collect();

    // `length` loads whose site saw primitive strings.
    let str_length: Vec<bool> = insns
        .iter()
        .enumerate()
        .map(|(pc, insn)| match *insn {
            Insn::GetNamed { ic, .. } => {
                inline && !failed_pc[pc] && code.ic_kind(ic) == oxide_js_vm::ic::kind::PRIM_LENGTH
            }
            _ => false,
        })
        .collect();

    // Own data property loads stored into an unboxed candidate register
    // right away: loaded as a Number (guarded) from the property's slot.
    let named_num: Vec<bool> = (0..n)
        .map(|pc| match (insns[pc], insns.get(pc + 1)) {
            (Insn::GetNamed { ic, .. }, Some(&Insn::Star(r))) => {
                !conservative
                    && inline
                    && !failed_pc[pc]
                    && !soft_named[pc]
                    && code.ic_kind(ic) == oxide_js_vm::ic::kind::OWN_DATA
                    && candidate[r as usize]
                    && !entry[pc + 1]
                    && !code.handlers.iter().any(|h| h.target as usize == pc + 1)
                    && !insns
                        .iter()
                        .any(|i| crate::codegen::target(i) == Some(pc as u32 + 1))
            }
            _ => false,
        })
        .collect();

    let named_obj: Vec<bool> = (0..n)
        .map(|pc| match insns[pc] {
            Insn::GetNamed { ic, .. } => {
                !conservative
                    && inline
                    && !failed_pc[pc]
                    && !named_num[pc]
                    && !soft_named[pc]
                    && code.ic_kind(ic) == oxide_js_vm::ic::kind::OWN_DATA
            }
            _ => false,
        })
        .collect();

    // ------------------------------------------------ type inference
    let mut ty = vec![Ty::Bot; nr];
    for (r, t) in ty.iter_mut().enumerate() {
        if force_boxed[r] {
            *t = Ty::Any;
        }
    }
    let mut acc_in = vec![Ty::Bot; n];
    let mut rounds = 0;
    loop {
        rounds += 1;
        let mut new_ty = ty.clone();
        // Accumulator: forward to a fixpoint for the current register types.
        acc_in.iter_mut().for_each(|t| *t = Ty::Bot);
        for (pc, e) in entry.iter().enumerate() {
            if *e {
                acc_in[pc] = Ty::Any;
            }
        }
        let mut work: Vec<usize> = (0..n).rev().collect();
        let mut queued = vec![true; n];
        while let Some(pc) = work.pop() {
            queued[pc] = false;
            let a = acc_in[pc];
            let out = if named_num[pc] {
                Ty::F64
            } else if str_length[pc] {
                Ty::I32
            } else if let (Some((op, ..)), Insn::Call { args, .. }) = (strcall[pc], insns[pc]) {
                let t = ty.get(args as usize).copied().unwrap_or(Ty::Any);
                match op {
                    StrOp::ArrayPush => Ty::I32,
                    _ if !(t.is_num() || (spec[pc] && t == Ty::Any)) => Ty::Any,
                    StrOp::CharCodeAt => Ty::I32,
                    StrOp::FromCharCode => Ty::NonNum,
                }
            } else {
                acc_out(
                    code,
                    &ty,
                    pc,
                    a,
                    &spec,
                    &failed_pc,
                    &typed,
                    &typed_int,
                    &array_length,
                    &math,
                )
            };
            for &s in &succ[pc] {
                let j = acc_in[s].join(out);
                if j != acc_in[s] {
                    acc_in[s] = j;
                    if !queued[s] {
                        queued[s] = true;
                        work.push(s);
                    }
                }
            }
            for &s in &handler_succ[pc] {
                if acc_in[s] != Ty::Any {
                    acc_in[s] = Ty::Any;
                    if !queued[s] {
                        queued[s] = true;
                        work.push(s);
                    }
                }
            }
        }
        // Register definitions.
        for (pc, insn) in insns.iter().enumerate() {
            match *insn {
                Insn::Star(r) => {
                    let mut t = acc_in[pc];
                    if t == Ty::Any
                        && candidate[r as usize]
                        && !failed_pc[pc]
                        && !conservative
                        && !no_star
                    {
                        t = if counter[r as usize] && !no_int[pc] {
                            Ty::I32
                        } else {
                            Ty::F64
                        };
                    }
                    new_ty[r as usize] = new_ty[r as usize].join(t);
                }
                Insn::Mov { src, dst } => {
                    let mut t = ty[src as usize];
                    if t == Ty::Any
                        && candidate[dst as usize]
                        && !failed_pc[pc]
                        && !conservative
                        && !no_star
                    {
                        t = if counter[dst as usize] && !no_int[pc] {
                            Ty::I32
                        } else {
                            Ty::F64
                        };
                    }
                    new_ty[dst as usize] = new_ty[dst as usize].join(t);
                }
                _ => {
                    writes(insn, &mut wr);
                    for &w in &wr {
                        if let Some(t) = new_ty.get_mut(w as usize) {
                            *t = Ty::Any;
                        }
                    }
                }
            }
        }
        if new_ty == ty || rounds > 50 {
            ty = new_ty;
            break;
        }
        ty = new_ty;
    }
    // Registers never defined in the code hold their initial `undefined`.
    for t in ty.iter_mut() {
        if *t == Ty::Bot {
            *t = Ty::Any;
        }
    }
    let rep: Vec<Rep> = (0..nr)
        .map(|r| match ty[r] {
            Ty::I32 if candidate[r] => Rep::I32,
            Ty::F64 if candidate[r] => Rep::F64,
            _ => Rep::Boxed,
        })
        .collect();
    if rounds > 50 {
        return None;
    }

    // ------------------------------------------------------- liveness
    let unboxed = |r: u32| rep.get(r as usize).is_some_and(|&x| x != Rep::Boxed);
    let mut live: Vec<Regs> = (0..n).map(|_| Regs::empty(nr)).collect();
    let mut changed = true;
    while changed {
        changed = false;
        for pc in (0..n).rev() {
            let mut out = Regs::empty(nr);
            for &s in succ[pc].iter().chain(handler_succ[pc].iter()) {
                out.or(&live[s]);
            }
            writes(&insns[pc], &mut wr);
            for &w in &wr {
                out.clear(w);
            }
            reads(&insns[pc], &mut rd);
            for &r in &rd {
                out.set(r);
            }
            if live[pc] != out {
                live[pc] = out;
                changed = true;
            }
        }
    }
    let entry_loads = (0..n)
        .map(|pc| {
            if entry[pc] && pc != 0 {
                (0..nr as u32)
                    .filter(|&r| unboxed(r) && live[pc].has(r) && mustdef[pc].has(r))
                    .collect()
            } else {
                Vec::new()
            }
        })
        .collect();
    let reads_unboxed = insns
        .iter()
        .map(|i| {
            reads(i, &mut rd);
            let mut v: Vec<u32> = rd.iter().copied().filter(|&r| unboxed(r)).collect();
            v.sort_unstable();
            v.dedup();
            v
        })
        .collect();
    // Accumulator liveness (handlers overwrite it with the exception).
    let mut acc_live = vec![false; n];
    let mut changed = true;
    while changed {
        changed = false;
        for pc in (0..n).rev() {
            let out = succ[pc].iter().any(|&s| acc_live[s]);
            let l = match acc_effect(&insns[pc]) {
                Some(true) => false,
                Some(false) => out,
                None => true,
            };
            if l != acc_live[pc] {
                acc_live[pc] = l;
                changed = true;
            }
        }
    }
    let code_entry = entry.clone();
    Some(Plan {
        rep,
        ty,
        acc_in,
        spec,
        failed: failed_pc,
        entry,
        entry_loads,
        mustdef,
        live,
        no_hoist,
        no_packed,
        no_sink,
        code_entry,
        entry_failed: (0..nr as u32)
            .map(|r| {
                failed
                    .iter()
                    .any(|&f| f & REASON_ENTRY != 0 && f & 0xff_ffff == r)
            })
            .collect(),
        reads: reads_unboxed,
        acc_live,
        covered: (0..n).map(|pc| !handler_succ[pc].is_empty()).collect(),
        typed,
        typed_int,
        dense,
        array_length,
        math,
        strcall,
        str_length,
        named_num,
        named_obj,
        soft_named,
        inline: {
            let mut v = vec![None; n];
            for (pc, c) in inlines {
                if *pc < n && matches!(insns[*pc], Insn::Call { .. } | Insn::New { .. }) {
                    v[*pc] = Some(c.clone());
                }
            }
            v
        },
    })
}

/// The accumulator's type after instruction `pc` (given `a` before it).
#[allow(clippy::too_many_arguments)]
fn acc_out(
    code: &Source,
    ty: &[Ty],
    pc: usize,
    a: Ty,
    spec: &[bool],
    failed: &[bool],
    typed: &[bool],
    typed_int: &[bool],
    array_length: &[bool],
    math: &[Option<MathCall>],
) -> Ty {
    let reg = |r: u32| ty.get(r as usize).copied().unwrap_or(Ty::Any);
    match code.insns[pc] {
        Insn::LdaUndefined | Insn::LdaNull | Insn::LdaHole => Ty::NonNum,
        Insn::LdaTrue | Insn::LdaFalse => Ty::Bool,
        Insn::LdaInt(_) => Ty::I32,
        Insn::LdaConst(c) => match code.consts.get(c as usize) {
            Some(ConstKind::Number(x)) => number_ty(*x),
            Some(ConstKind::String) => Ty::NonNum,
            _ => Ty::Any,
        },
        Insn::Ldar(r) => reg(r),
        Insn::Star(_)
        | Insn::Mov { .. }
        | Insn::Jump(_)
        | Insn::JumpIfTrue(_)
        | Insn::JumpIfFalse(_)
        | Insn::JumpIfIntEq { .. }
        | Insn::JumpIfNullish(_)
        | Insn::JumpIfNotNullish(_)
        | Insn::JumpIfUndefined(_)
        | Insn::JumpIfNotUndefined(_)
        | Insn::JumpIfObject(_)
        | Insn::JumpIfNotHole(_)
        | Insn::Nop
        | Insn::RequireObjectCoercible
        | Insn::SetNamed { .. }
        | Insn::SetKeyed { .. }
        | Insn::StaGlobal { .. }
        | Insn::StaEnv { .. } => a,
        Insn::Binary { op, lhs } => binary_kind(op, reg(lhs), a, spec[pc], failed[pc]).ty(),
        Insn::BinaryReg { op, lhs, rhs } => {
            binary_kind(op, reg(lhs), reg(rhs), spec[pc], failed[pc]).ty()
        }
        Insn::BinaryInt { op, lhs, .. } => {
            binary_kind(op, reg(lhs), Ty::I32, spec[pc], failed[pc]).ty()
        }
        Insn::Unary(op) => unary_kind(op, a, spec[pc], failed[pc]).ty(),
        Insn::CreateObject { .. } | Insn::CreateArray | Insn::CreateClosure(_) => Ty::NonNum,
        // Typed array elements are Numbers (BigInt arrays are not inline).
        Insn::GetKeyed { .. } if typed[pc] && a.is_num() => {
            if typed_int[pc] {
                Ty::I32
            } else {
                Ty::F64
            }
        }
        Insn::GetNamed { .. } if array_length[pc] => Ty::I32,
        Insn::Call { args, argc, .. }
            if math[pc].is_some()
                && (args..args + argc)
                    .all(|a| reg(a).is_num() || (spec[pc] && reg(a) == Ty::Any)) =>
        {
            Ty::F64
        }
        _ => Ty::Any,
    }
}

/// Whether the optimizing tier compiles `code` at all.
pub(crate) fn eligible(code: &oxide_js_bytecode::code::CodeBlock) -> bool {
    ineligible_reason(code).is_none()
}

/// Why the optimizing tier does not compile `code` (`None`: it may).
pub(crate) fn ineligible_reason(code: &oxide_js_bytecode::code::CodeBlock) -> Option<&'static str> {
    let (lo, hi) = size_window();
    if code.is_generator {
        Some("generator")
    } else if code.is_async {
        Some("async")
    } else if code.insns.len() > max_insns() {
        Some("size")
    } else if code.num_regs > OPT_MAX_REGS {
        Some("regs")
    } else if code
        .consts
        .iter()
        .any(|c| matches!(c, Constant::EvalInfo(_)))
    {
        Some("eval")
    } else if !(lo..=hi).contains(&code.insns.len()) {
        Some("window")
    } else {
        None
    }
}

/// `OXJS_OPT_INSNS=<min>-<max>`: only code blocks of that size are
/// optimized (a diagnostic for finding which functions lose time).
fn size_window() -> (usize, usize) {
    static W: std::sync::OnceLock<(usize, usize)> = std::sync::OnceLock::new();
    *W.get_or_init(|| {
        std::env::var("OXJS_OPT_INSNS")
            .ok()
            .and_then(|v| {
                let (a, b) = v.split_once('-')?;
                Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
            })
            .unwrap_or((0, usize::MAX))
    })
}
