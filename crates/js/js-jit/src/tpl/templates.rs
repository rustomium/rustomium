//! The one-pass translation (design-template-baseline.md §6, §7.3): a
//! template per instruction, architecture-independent above [`Masm`].
//!
//! Every template keeps T1's contract (§4): registers and the
//! accumulator in memory at every instruction boundary, the same leaders
//! and step charges (`codegen::run_lengths_of`), the same exit codes, the
//! same helpers with the same arguments. Templates move words and test
//! tags; everything else is a call through the helper table, whose
//! entries are `rt.rs` helpers or the shared stubs of `codegen::stubs`
//! (the same signatures). No value is held in a machine register across a
//! call or an instruction boundary.

use oxide_js_bytecode::code::{BinOp, Handler, InlineCache, Insn, KeyedCache, UnOp};
use oxide_js_vm::ic::kind;
use oxide_js_vm::jit::RETURN_BIT;
use oxide_js_vm::value::{RawValue, raw_layout as L};

use super::entry;
use super::masm::{Base, Cond, F, IntOp, Label, Masm, R};
use crate::codegen::{self, ConstKind};
use crate::rt;

/// What the translation reads of a code block (in place, see §7.4) and
/// the addresses compiled code embeds.
pub(crate) struct Input<'a> {
    pub(crate) insns: &'a [Insn],
    pub(crate) handlers: &'a [Handler],
    pub(crate) consts: &'a [ConstKind],
    /// Address and number of the inline-cache sites.
    pub(crate) ics: (usize, usize),
    /// Address and number of the keyed-load cache sites.
    pub(crate) keyed: (usize, usize),
    /// The constant pool (`codegen::pool`).
    pub(crate) pool: u64,
    /// The call sites (`codegen::call_sites`).
    pub(crate) calls: u64,
    /// The function's `rt::OptSlot` (0: no optimizing tier).
    pub(crate) slot: u64,
    /// The helper table.
    pub(crate) table: u64,
    /// The object layout's address (`rt::ObjLayout`; 0: objects are not
    /// read in place, no fast helpers).
    pub(crate) layout: u64,
    /// The kind of each inline-cache site's head when the compilation
    /// started.
    pub(crate) ic_kinds: &'a [u8],
    /// Per table entry: whether it holds a stub (`stubs::STUB_CC`).
    pub(crate) stubs: &'a [bool],
    /// Whether the table holds the operator stubs (`entry::BINARY0`,
    /// `entry::UNARY0`).
    pub(crate) ops: bool,
    /// Whether every leader calls the trace helper (`OXJS_JIT_TRACE`).
    pub(crate) trace: bool,
    /// Whether the VM produces int32 words (`LdaInt`).
    pub(crate) int32: bool,
}

impl Input<'_> {
    fn is_stub(&self, e: u32) -> bool {
        self.stubs.get(e as usize).copied().unwrap_or(false)
    }

    fn ic_addr(&self, i: u32) -> Option<u64> {
        let i = i as usize;
        (i < self.ics.1).then(|| (self.ics.0 + i * std::mem::size_of::<InlineCache>()) as u64)
    }

    fn keyed_addr(&self, i: u32) -> Option<u64> {
        let i = i as usize;
        (i < self.keyed.1).then(|| (self.keyed.0 + i * std::mem::size_of::<KeyedCache>()) as u64)
    }
}

/// The translation state of one function.
struct Gen<'a, M: Masm> {
    m: M,
    i: &'a Input<'a>,
    /// A label per instruction and the implicit return.
    pcs: Vec<Label>,
    runs: Vec<u32>,
    epilogue: Label,
    /// Back-edge fragments, one per loop header: `(label, target)`.
    backedges: Vec<(Label, usize)>,
    /// Labels of the back-edge fragments by target (`u32::MAX`: none).
    backedge_of: Vec<u32>,
    /// Cold fragments of helpers whose result may be the jump target:
    /// `(label, from, target)`.
    resumes: Vec<(Label, usize, usize)>,
    /// Binary operators whose operands are not two int32 words (or whose
    /// result is none), after their inline part.
    operators: Vec<ColdOperator>,
}

/// A right operand.
#[derive(Debug, Clone, Copy)]
enum Rhs {
    Acc,
    Reg(u32),
    Imm(i32),
}

/// What an operator computes of two int32 words.
#[derive(Debug, Clone, Copy)]
enum IntKind {
    /// A Boolean.
    Compare(Cond),
    /// An int32, unless `Add` or `Sub` overflows or `>>>` gives 2^31 or
    /// more.
    Arith(IntOp),
}

fn int_kind(op: BinOp) -> Option<IntKind> {
    Some(match op {
        BinOp::Eq | BinOp::StrictEq => IntKind::Compare(Cond::Eq),
        BinOp::NotEq | BinOp::StrictNotEq => IntKind::Compare(Cond::Ne),
        BinOp::Lt => IntKind::Compare(Cond::Lt),
        BinOp::LtEq => IntKind::Compare(Cond::Le),
        BinOp::Gt => IntKind::Compare(Cond::Gt),
        BinOp::GtEq => IntKind::Compare(Cond::Ge),
        BinOp::Add => IntKind::Arith(IntOp::Add),
        BinOp::Sub => IntKind::Arith(IntOp::Sub),
        BinOp::BitAnd => IntKind::Arith(IntOp::And),
        BinOp::BitOr => IntKind::Arith(IntOp::Or),
        BinOp::BitXor => IntKind::Arith(IntOp::Xor),
        BinOp::Shl => IntKind::Arith(IntOp::Shl),
        BinOp::Shr => IntKind::Arith(IntOp::Sar),
        BinOp::UShr => IntKind::Arith(IntOp::Shr),
        _ => return None,
    })
}

/// The rest of a binary operator, in the function's cold part.
struct ColdOperator {
    /// The operands are not two int32 words; they are in `W0` and `W1`.
    kinds: Label,
    /// To the stub, whatever the registers hold.
    stub: Label,
    pc: usize,
    op: BinOp,
    /// The right operand, if it is known.
    imm: Option<i32>,
    entry: u32,
    a: u32,
    b: u32,
}

/// The condition that holds when `c` does not.
fn inverse(c: Cond) -> Cond {
    match c {
        Cond::Eq => Cond::Ne,
        Cond::Ne => Cond::Eq,
        Cond::Lt => Cond::Ge,
        Cond::Ge => Cond::Lt,
        Cond::Le => Cond::Gt,
        Cond::Gt => Cond::Le,
        Cond::BelowEq | Cond::Above | Cond::Overflow => unreachable!("not a comparison"),
    }
}

/// Whether `r`'s word is in reach of a 32-bit displacement.
fn reg_disp(r: u32) -> Option<i32> {
    i32::try_from(u64::from(r) * L::SIZE as u64).ok()
}

/// Translates the function; `None` if it cannot be (an operand out of
/// reach, a label out of range): the caller keeps the other baseline.
pub(crate) fn translate<M: Masm>(m: M, input: &Input<'_>) -> Option<(Vec<u8>, Option<String>)> {
    let n = input.insns.len();
    if n >= i32::MAX as usize {
        return None;
    }
    let mut g = Gen {
        m,
        i: input,
        pcs: Vec::with_capacity(n + 1),
        runs: codegen::run_lengths_of(input.insns, input.handlers),
        epilogue: Label(0),
        backedges: Vec::new(),
        backedge_of: vec![u32::MAX; n + 1],
        resumes: Vec::new(),
        operators: Vec::new(),
    };
    for _ in 0..=n {
        let l = g.m.new_label();
        g.pcs.push(l);
    }
    g.epilogue = g.m.new_label();
    g.function()?;
    g.m.finish().ok()
}

impl<M: Masm> Gen<'_, M> {
    fn function(&mut self) -> Option<()> {
        let n = self.i.insns.len();
        let table = self.m.new_label();
        let bad = self.m.new_label();
        let dispatch = self.m.new_label();
        self.m.prologue(self.i.table);
        let slot = self.i.slot;
        let (go0, tier0) = (self.m.new_label(), self.m.new_label());
        if slot != 0 {
            // pc 0: the optimized code if installed, else count the call
            // (`Tx::emit_tier_up_entry`).
            self.m.test(R::W2, false);
            self.m.jump_if(Cond::Ne, dispatch);
            self.m.mov_imm(R::W0, slot);
            self.m.load(R::W1, Base::R(R::W0), rt::SLOT_OPT_ENTRY);
            self.m.test(R::W1, true);
            self.m.jump_if(Cond::Ne, go0);
            self.m.sub_mem(Base::R(R::W0), rt::SLOT_COUNTER, 1);
            self.m.jump_if(Cond::Le, tier0);
            self.m.jump(self.pcs[0]);
        }
        self.m.bind(dispatch);
        self.m.dispatch(n as u32, table, bad);

        let mut call_index = 0u64;
        for pc in 0..n {
            self.m.bind(self.pcs[pc]);
            let insn = self.i.insns[pc];
            self.m.comment(&|| format!("{pc:5} {insn:?}"));
            if self.runs[pc] > 0 {
                if self.i.trace {
                    self.m.arg_ctx(0);
                    self.m.arg_imm(1, pc as u64);
                    self.m.call_table(entry::TRACE);
                }
                self.m.sub_mem(Base::Ctx, rt::OFF_BUDGET, self.runs[pc]);
            }
            self.insn(pc, insn, &mut call_index)?;
        }
        // Past the last instruction: the implicit `return undefined`.
        self.m.bind(self.pcs[n]);
        self.m.comment(&|| format!("{n:5} (return undefined)"));
        self.m.store_undef(Base::Acc, 0);
        self.exit(RETURN_BIT as u64 | n as u64);

        // Cold code.
        self.m.comment(&|| "; cold".into());
        for c in std::mem::take(&mut self.operators) {
            self.cold_operator(&c);
        }
        let resumes = std::mem::take(&mut self.resumes);
        for (l, from, t) in resumes {
            self.m.bind(l);
            self.m.cmp_imm(R::W0, t as i32);
            let dest = self.edge(from, t);
            self.m.jump_if(Cond::Eq, dest);
            self.m.jump(self.epilogue);
        }
        let mut k = 0;
        while k < self.backedges.len() {
            let (l, t) = self.backedges[k];
            self.backedge(l, t);
            k += 1;
        }
        if slot != 0 {
            self.m.bind(go0);
            self.m.mov_imm(R::W0, slot);
            self.m.call_entry(R::W0, rt::SLOT_OPT_ENTRY, 0);
            self.m.jump(self.epilogue);
            self.m.bind(tier0);
            self.tier_up_call(0);
            self.m.jump_if(Cond::Eq, self.pcs[0]);
            self.m.jump(go0);
        }
        // Entries at a pc that is not a leader (or past the end) return
        // the pc (`Tx::emit_dispatch`).
        self.m.bind(bad);
        self.m.mov32(R::W0, R::W2);
        self.m.bind(self.epilogue);
        self.m.epilogue();
        let entries: Vec<Label> = (0..=n)
            .map(|i| {
                if i == n || self.runs[i] > 0 {
                    self.pcs[i]
                } else {
                    bad
                }
            })
            .collect();
        self.m.dispatch_table(table, &entries);
        Some(())
    }

    /// `h_tier_up(ctx, slot, pc)`; the flags say whether it returned 0.
    fn tier_up_call(&mut self, pc: usize) {
        self.m.arg_ctx(0);
        self.m.arg_imm(1, self.i.slot);
        self.m.arg_imm(2, pc as u64);
        self.m.call_table(entry::TIER_UP);
        self.m.reload_regs();
        self.m.test(R::W0, true);
    }

    /// The back-edge fragment to loop header `t` (`Tx::backedge` and
    /// `Tx::tier_up_backedge`): the hotness counter (on-stack replacement
    /// into optimized code), the step budget (a safepoint), then the
    /// header.
    fn backedge(&mut self, l: Label, t: usize) {
        self.m.bind(l);
        self.m.comment(&|| format!("; back-edge to {t}"));
        let slot = self.i.slot;
        let budget = self.m.new_label();
        if slot != 0 {
            let tier = self.m.new_label();
            self.m.mov_imm(R::W0, slot);
            self.m.sub_mem(Base::R(R::W0), rt::SLOT_COUNTER, 1);
            self.m.jump_if(Cond::Le, tier);
            self.m.bind(budget);
            self.budget_check(t);
            self.m.bind(tier);
            self.tier_up_call(t);
            self.m.jump_if(Cond::Eq, budget);
            self.m.mov_imm(R::W0, slot);
            self.m.call_entry(R::W0, rt::SLOT_OPT_ENTRY, t as u32);
            self.m.jump(self.epilogue);
        } else {
            self.m.bind(budget);
            self.budget_check(t);
        }
    }

    /// Jumps to `t`, through `h_safepoint` when the budget is exhausted.
    fn budget_check(&mut self, t: usize) {
        let sp = self.m.new_label();
        self.m.load(R::W1, Base::Ctx, rt::OFF_BUDGET);
        self.m.cmp_imm(R::W1, 0);
        self.m.jump_if(Cond::Le, sp);
        self.m.jump(self.pcs[t]);
        self.m.bind(sp);
        self.m.arg_ctx(0);
        self.m.arg_imm(1, t as u64);
        self.m.call_table(entry::SAFEPOINT);
        self.m.reload_regs();
        self.m.cmp_imm(R::W0, 0);
        self.m.jump_if(Cond::Lt, self.epilogue);
        self.m.jump(self.pcs[t]);
    }

    /// The label a branch from `from` to `t` goes to: the instruction, or
    /// for a back-edge its fragment.
    fn edge(&mut self, from: usize, t: usize) -> Label {
        if t > from {
            return self.pcs[t];
        }
        let k = self.backedge_of[t];
        if k != u32::MAX {
            return self.backedges[k as usize].0;
        }
        let l = self.m.new_label();
        self.backedge_of[t] = self.backedges.len() as u32;
        self.backedges.push((l, t));
        l
    }

    /// Leaves compiled code with exit code `code`.
    fn exit(&mut self, code: u64) {
        self.m.mov_imm(R::W0, code);
        self.m.jump(self.epilogue);
    }

    /// Continues after a helper of instruction `pc` returned (in `W0`):
    /// falls through to `pc + 1`, goes to the instruction's jump target,
    /// or leaves with the result (`Tx::resume`).
    fn resume(&mut self, pc: usize) {
        self.m.cmp_imm(R::W0, pc as i32 + 1);
        match codegen::target(&self.i.insns[pc]) {
            Some(t) if (t as usize) <= self.i.insns.len() => {
                let l = self.m.new_label();
                self.resumes.push((l, pc, t as usize));
                self.m.jump_if(Cond::Ne, l);
            }
            _ => self.m.jump_if(Cond::Ne, self.epilogue),
        }
    }

    /// Instruction `pc` through `h_exec` or `h_exec_light`.
    fn exec(&mut self, pc: usize) {
        // Allocations and frame reads: `h_light`, which needs no decoding
        // and, like `h_exec_light`, leaves the value stack where it is.
        if let Some((op, x, y)) = oxide_js_vm::jit::light_op::of(&self.i.insns[pc]) {
            self.m.arg_ctx(0);
            self.m.arg_imm(1, u64::from(op));
            self.m.arg_imm(2, u64::from(x));
            self.m.arg_imm(3, y);
            self.m.arg_imm(4, pc as u64);
            self.m.call_table(entry::LIGHT);
            self.resume(pc);
            return;
        }
        let light = codegen::light(&self.i.insns[pc]);
        let e = if light {
            entry::EXEC_LIGHT
        } else {
            entry::EXEC
        };
        self.exec_via(pc, e, !light);
    }

    /// Instruction `pc` through table entry `e` of `h_exec`'s signature.
    fn exec_via(&mut self, pc: usize, e: u32, reload: bool) {
        self.m.arg_ctx(0);
        self.m.arg_imm(1, pc as u64);
        self.m.call_table(e);
        if reload {
            self.m.reload_regs();
        }
        self.resume(pc);
    }

    /// Instruction `pc` through table entry `e` of the property helpers'
    /// signature `(ctx, a, b, site, pc)`.
    fn operand_call(&mut self, pc: usize, e: u32, a: u32, b: u32, site: u64) {
        let stub = self.i.is_stub(e);
        self.m.begin_call(stub);
        self.m.arg_ctx(0);
        self.m.arg_imm(1, u64::from(a));
        self.m.arg_imm(2, u64::from(b));
        self.m.arg_imm(3, site);
        self.m.arg_imm(4, pc as u64);
        self.m.call_table(e);
        if !stub {
            self.m.reload_regs();
        }
        self.resume(pc);
    }

    /// An operator through its stub `e` (`(ctx, a, b, 0, pc)`), or the VM.
    fn operator(&mut self, pc: usize, e: Option<u32>, a: u32, b: u32) {
        match e {
            Some(e) => self.operand_call(pc, e, a, b, 0),
            None => self.exec(pc),
        }
    }

    /// Binary operator `op` of register `lhs` and `rhs`: of two int32
    /// words here (with the conditional jump that follows a comparison),
    /// else through its stub.
    fn binary(&mut self, pc: usize, op: BinOp, lhs: u32, rhs: Rhs) -> Option<()> {
        let (k, b) = match rhs {
            Rhs::Acc => (entry::RHS_ACC, 0),
            Rhs::Reg(r) => (entry::RHS_REG, r),
            Rhs::Imm(i) => (entry::RHS_IMM, i as u32),
        };
        // The integer the instruction before put in the accumulator, in
        // the same run.
        let before = pc.checked_sub(1).filter(|_| self.runs[pc] == 0);
        let imm = match (rhs, before.map(|p| self.i.insns[p])) {
            (Rhs::Imm(i), _) | (Rhs::Acc, Some(Insn::LdaInt(i))) => Some(i),
            _ => None,
        };
        let e = entry::binary(op, k);
        let (Some(e), Some(kind), true) = (e, int_kind(op), self.i.int32) else {
            self.operator(pc, e, lhs, b);
            return Some(());
        };
        let c = ColdOperator {
            kinds: self.m.new_label(),
            stub: self.m.new_label(),
            pc,
            op,
            imm,
            entry: e,
            a: lhs,
            b,
        };
        self.m.load(R::W0, Base::Regs, reg_disp(lhs)?);
        match rhs {
            _ if imm.is_some() => {}
            Rhs::Reg(r) => self.m.load(R::W1, Base::Regs, reg_disp(r)?),
            _ => self.m.load(R::W1, Base::Acc, 0),
        }
        self.m.tag(R::W2, R::W0);
        self.m.cmp32_imm(R::W2, L::TAG_INT32 as i32);
        self.m.jump_if(Cond::Ne, c.kinds);
        if imm.is_none() {
            self.m.tag(R::W2, R::W1);
            self.m.cmp32_imm(R::W2, L::TAG_INT32 as i32);
            self.m.jump_if(Cond::Ne, c.kinds);
        }
        match kind {
            IntKind::Compare(cond) => {
                match imm {
                    Some(i) => self.m.cmp32_imm(R::W0, i),
                    None => self.m.cmp32(R::W0, R::W1),
                }
                self.m.bool_word(R::W0, cond);
                self.m.store(Base::Acc, 0, R::W0);
                // The jump on the result, in the same run (it is no jump
                // target): the instruction after it is next.
                let on = match self.i.insns.get(pc + 1) {
                    Some(&Insn::JumpIfTrue(t)) => Some((t as usize, cond)),
                    Some(&Insn::JumpIfFalse(t)) => Some((t as usize, inverse(cond))),
                    _ => None,
                };
                if let Some((t, cond)) = on
                    && self.runs[pc + 1] == 0
                {
                    self.branch(pc + 1, cond, t);
                    self.m.jump(self.pcs[pc + 2]);
                }
            }
            IntKind::Arith(op) => {
                if let Some(i) = imm {
                    self.m.mov_imm(R::W1, u64::from(i as u32));
                }
                self.m.int_op(op, R::W0, R::W1);
                match op {
                    IntOp::Add | IntOp::Sub => self.m.jump_if(Cond::Overflow, c.stub),
                    IntOp::Shr => {
                        self.m.test(R::W0, false);
                        self.m.jump_if(Cond::Lt, c.stub);
                    }
                    _ => {}
                }
                // `W2` holds the int32 tag from the last check.
                self.m.with_tag(R::W0, R::W2);
                self.m.store(Base::Acc, 0, R::W0);
            }
        }
        self.operators.push(c);
        Some(())
    }

    /// The cold part of [`Gen::binary`]: comparisons of numbers, `===` and
    /// `!==` of values whose kinds decide, else the stub; then the next
    /// instruction.
    fn cold_operator(&mut self, c: &ColdOperator) {
        self.m.bind(c.kinds);
        if let Some(IntKind::Compare(cond)) = int_kind(c.op) {
            let strict = matches!(c.op, BinOp::StrictEq | BinOp::StrictNotEq);
            // Of `!=` and `!==`, whether the values are equal.
            let (cond, holds) = match cond {
                Cond::Ne => (Cond::Eq, false),
                c => (c, true),
            };
            let [yes, no, left, right] = std::array::from_fn(|_| self.m.new_label());
            let (left, right) = match (strict, c.imm) {
                (false, _) => (c.stub, c.stub),
                (true, None) => (left, right),
                (true, Some(_)) => (no, right),
            };
            self.number(F::F0, R::W0, left);
            if let Some(i) = c.imm {
                self.m.mov_imm(R::W1, f64::from(i).to_bits());
                self.m.f_bits(F::F1, R::W1);
            } else {
                self.number(F::F1, R::W1, right);
            }
            self.m.f_jump(cond, F::F0, F::F1, yes);
            if strict && c.imm.is_none() {
                // A number and something else.
                self.m.bind(right);
            }
            self.m.bind(no);
            self.compared(c.pc, !holds);
            if strict && c.imm.is_none() {
                // `W0` is no number and `W2` its tag. The same word is the
                // same value; two kinds, two objects or two of
                // `undefined`, `null`, `false` and `true` differ.
                self.m.bind(left);
                self.m.cmp(R::W0, R::W1);
                self.m.jump_if(Cond::Eq, yes);
                self.m.tag(R::W0, R::W1);
                self.m.cmp32(R::W0, R::W2);
                self.m.jump_if(Cond::Ne, no);
                self.m.cmp32_imm(R::W2, L::TAG_OBJECT as i32);
                self.m.jump_if(Cond::BelowEq, no);
                self.m.jump(c.stub);
            }
            self.m.bind(yes);
            self.compared(c.pc, holds);
        }
        self.m.bind(c.stub);
        self.operand_call(c.pc, c.entry, c.a, c.b, 0);
        self.m.jump(self.pcs[c.pc + 1]);
    }

    /// `x` = the number in `w`, or a jump to `other`; its tag to `W2`.
    fn number(&mut self, x: F, w: R, other: Label) {
        let done = self.m.new_label();
        self.m.tag(R::W2, w);
        self.m.cmp32_imm(R::W2, L::TAG_INT32 as i32);
        self.m.jump_if(Cond::Above, other);
        self.m.f_bits(x, w);
        self.m.jump_if(Cond::Ne, done);
        self.m.f_int(x, w);
        self.m.bind(done);
    }

    /// Ends the comparison at `pc` with result `b`: at the instruction
    /// after a conditional jump that is not taken, else at the next one.
    fn compared(&mut self, pc: usize, b: bool) {
        self.acc_special(self.bool_special(b));
        let past = match self.i.insns.get(pc + 1) {
            Some(Insn::JumpIfTrue(_)) => !b,
            Some(Insn::JumpIfFalse(_)) => b,
            _ => false,
        };
        let skip = usize::from(past && self.runs[pc + 1] == 0);
        self.m.jump(self.pcs[pc + 1 + skip]);
    }

    /// The offset of Boolean `b`'s word from `undefined`'s.
    #[allow(clippy::unused_self)]
    fn bool_special(&self, b: bool) -> i32 {
        ((if b { L::TRUE } else { L::FALSE }) - L::UNDEFINED) as i32
    }

    /// `acc = [W0]`'s word stored.
    fn acc_word(&mut self, w: u64) {
        self.m.mov_imm(R::W0, w);
        self.m.store(Base::Acc, 0, R::W0);
    }

    /// `acc = undefined + k`.
    fn acc_special(&mut self, k: i32) {
        if k == 0 {
            self.m.store_undef(Base::Acc, 0);
        } else {
            self.m.undef_plus(R::W0, k);
            self.m.store(Base::Acc, 0, R::W0);
        }
    }

    /// Branches to `t` (from `pc`) if `c` holds after a comparison.
    fn branch(&mut self, pc: usize, c: Cond, t: usize) {
        let l = self.edge(pc, t);
        self.m.jump_if(c, l);
    }

    fn insn(&mut self, pc: usize, insn: Insn, call_index: &mut u64) -> Option<()> {
        let special = |bits: u64| (bits - L::UNDEFINED) as i32;
        match insn {
            Insn::LdaUndefined => self.acc_special(0),
            Insn::LdaNull => self.acc_special(special(L::NULL)),
            Insn::LdaFalse => self.acc_special(special(L::FALSE)),
            Insn::LdaTrue => self.acc_special(special(L::TRUE)),
            Insn::LdaHole => self.acc_special(special(L::EMPTY)),
            Insn::LdaInt(i) => {
                let w = if self.i.int32 {
                    RawValue::Int32(i).bits()
                } else {
                    RawValue::Number(f64::from(i)).bits()
                };
                self.acc_word(w);
            }
            Insn::LdaConst(c) => match self.i.consts.get(c as usize) {
                Some(ConstKind::Number(n)) => self.acc_word(RawValue::Number(*n).bits()),
                Some(ConstKind::String) => {
                    let at = self.i.pool + u64::from(c) * L::SIZE as u64;
                    self.m.mov_imm(R::W0, at);
                    self.m.load(R::W0, Base::R(R::W0), 0);
                    self.m.store(Base::Acc, 0, R::W0);
                }
                _ => self.exec(pc),
            },
            Insn::Ldar(r) => {
                let d = reg_disp(r)?;
                self.m.load(R::W0, Base::Regs, d);
                self.m.store(Base::Acc, 0, R::W0);
            }
            Insn::Star(r) => {
                let d = reg_disp(r)?;
                self.m.load(R::W0, Base::Acc, 0);
                self.m.store(Base::Regs, d, R::W0);
            }
            Insn::Mov { src, dst } => {
                let (s, d) = (reg_disp(src)?, reg_disp(dst)?);
                self.m.load(R::W0, Base::Regs, s);
                self.m.store(Base::Regs, d, R::W0);
            }
            Insn::LdaThisArg => {
                self.m.load(R::W0, Base::Ctx, rt::OFF_THIS);
                self.m.load(R::W0, Base::R(R::W0), 0);
                self.m.store(Base::Acc, 0, R::W0);
            }
            Insn::LdaArg(a) => {
                let (Ok(ai), Some(d)) = (i32::try_from(a), reg_disp(a)) else {
                    self.exec(pc);
                    return Some(());
                };
                let none = self.m.new_label();
                let done = self.m.new_label();
                self.m.load(R::W1, Base::Ctx, rt::OFF_ARGC);
                self.m.cmp_imm(R::W1, ai);
                self.m.jump_if(Cond::BelowEq, none);
                self.m.load(R::W0, Base::Ctx, rt::OFF_ARGS);
                self.m.load(R::W0, Base::R(R::W0), d);
                self.m.store(Base::Acc, 0, R::W0);
                self.m.jump(done);
                self.m.bind(none);
                self.m.store_undef(Base::Acc, 0);
                self.m.bind(done);
            }
            Insn::ThrowIfHole(_) => {
                let ok = self.m.new_label();
                self.m.load(R::W0, Base::Acc, 0);
                self.m.undef_plus(R::W1, special(L::EMPTY));
                self.m.cmp(R::W0, R::W1);
                self.m.jump_if(Cond::Ne, ok);
                self.exec(pc);
                self.m.bind(ok);
            }
            Insn::ThrowIfNotObject(_) => {
                // An object passes (every step of an iteration that calls
                // `next`); the VM throws the TypeError.
                let ok = self.m.new_label();
                self.m.load(R::W0, Base::Acc, 0);
                self.m.shr(R::W0, L::TAG_SHIFT as u8);
                self.m.cmp_imm(R::W0, L::TAG_OBJECT as i32);
                self.m.jump_if(Cond::Eq, ok);
                self.exec(pc);
                self.m.bind(ok);
            }
            Insn::RequireObjectCoercible => {
                // `undefined` and `null` differ in bit 0 only (as in
                // `JumpIfNullish`); the VM throws the TypeError.
                let ok = self.m.new_label();
                self.m.load(R::W0, Base::Acc, 0);
                self.m.or_imm(R::W0, 1);
                self.m.undef_plus(R::W1, special(L::NULL));
                self.m.cmp(R::W0, R::W1);
                self.m.jump_if(Cond::Ne, ok);
                self.exec(pc);
                self.m.bind(ok);
            }
            Insn::Jump(t) => {
                let l = self.edge(pc, t as usize);
                self.m.jump(l);
            }
            Insn::JumpIfTrue(t) | Insn::JumpIfFalse(t) => {
                let on_true = matches!(insn, Insn::JumpIfTrue(_));
                let t = t as usize;
                let to = self.edge(pc, t);
                let next = self.pcs[pc + 1];
                let (if_true, if_false) = if on_true { (to, next) } else { (next, to) };
                self.m.load(R::W0, Base::Acc, 0);
                self.m.undef_plus(R::W1, special(L::TRUE));
                self.m.cmp(R::W0, R::W1);
                self.m.jump_if(Cond::Eq, if_true);
                self.m.undef_plus(R::W1, special(L::FALSE));
                self.m.cmp(R::W0, R::W1);
                self.m.jump_if(Cond::Eq, if_false);
                self.m.arg_ctx(0);
                self.m.call_table(entry::TRUTHY);
                self.m.test(R::W0, false);
                self.m
                    .jump_if(if on_true { Cond::Ne } else { Cond::Eq }, to);
            }
            Insn::JumpIfNullish(t) | Insn::JumpIfNotNullish(t) => {
                self.m.load(R::W0, Base::Acc, 0);
                self.m.or_imm(R::W0, 1);
                self.m.undef_plus(R::W1, special(L::NULL));
                self.m.cmp(R::W0, R::W1);
                let c = if matches!(insn, Insn::JumpIfNullish(_)) {
                    Cond::Eq
                } else {
                    Cond::Ne
                };
                self.branch(pc, c, t as usize);
            }
            Insn::JumpIfUndefined(t) | Insn::JumpIfNotUndefined(t) => {
                self.m.load(R::W0, Base::Acc, 0);
                self.m.cmp_undef(R::W0);
                let c = if matches!(insn, Insn::JumpIfUndefined(_)) {
                    Cond::Eq
                } else {
                    Cond::Ne
                };
                self.branch(pc, c, t as usize);
            }
            Insn::JumpIfObject(t) => {
                self.m.load(R::W0, Base::Acc, 0);
                self.m.shr(R::W0, L::TAG_SHIFT as u8);
                self.m.cmp_imm(R::W0, L::TAG_OBJECT as i32);
                self.branch(pc, Cond::Eq, t as usize);
            }
            Insn::JumpIfNotHole(t) => {
                self.m.load(R::W0, Base::Acc, 0);
                self.m.undef_plus(R::W1, special(L::EMPTY));
                self.m.cmp(R::W0, R::W1);
                self.branch(pc, Cond::Ne, t as usize);
            }
            Insn::JumpIfIntEq { reg, value, target } => {
                // The Number in the register equals `value`: its int32
                // word, or a double with the same bits (or -0 for 0).
                let d = reg_disp(reg)?;
                self.m.load(R::W0, Base::Regs, d);
                let mut words = vec![RawValue::Number(f64::from(value)).bits()];
                if self.i.int32 {
                    words.push(RawValue::Int32(value).bits());
                }
                if value == 0 {
                    words.push((-0.0f64).to_bits());
                }
                for w in words {
                    self.m.mov_imm(R::W1, w);
                    self.m.cmp(R::W0, R::W1);
                    self.branch(pc, Cond::Eq, target as usize);
                }
            }
            Insn::Return => self.exit(RETURN_BIT as u64 | pc as u64),
            Insn::GeneratorStart | Insn::Yield | Insn::YieldRaw | Insn::Await => {
                self.exit(pc as u64);
            }
            Insn::GetNamed { obj, name, ic } | Insn::SetNamed { obj, name, ic } => {
                let e = if matches!(insn, Insn::GetNamed { .. }) {
                    entry::GET_NAMED
                } else {
                    entry::SET_NAMED
                };
                match self.i.ic_addr(ic) {
                    Some(site) => self.operand_call(pc, e, obj, name, site),
                    None => self.exec(pc),
                }
            }
            Insn::LdaGlobal { name, ic } | Insn::StaGlobal { name, ic } => {
                let e = if matches!(insn, Insn::LdaGlobal { .. }) {
                    entry::LDA_GLOBAL
                } else {
                    entry::STA_GLOBAL
                };
                match self.i.ic_addr(ic) {
                    Some(site) => self.operand_call(pc, e, 0, name, site),
                    None => self.exec(pc),
                }
            }
            Insn::GetKeyed { obj, ic } => match self.i.keyed_addr(ic) {
                Some(site) => self.operand_call(pc, entry::GET_KEYED, obj, ic, site),
                None => self.exec(pc),
            },
            Insn::SetKeyed { obj, key } => self.operand_call(pc, entry::SET_KEYED, obj, key, 0),
            Insn::LdaEnv { depth, slot } | Insn::StaEnv { depth, slot } => {
                let store = matches!(insn, Insn::StaEnv { .. });
                self.operand_call(pc, entry::env(store, depth), depth, slot, 0);
            }
            Insn::Call { .. } => {
                let site = self.i.calls + *call_index * std::mem::size_of::<rt::CallSite>() as u64;
                *call_index += 1;
                let stub = self.i.is_stub(entry::CALL);
                self.m.begin_call(stub);
                self.m.arg_ctx(0);
                self.m.arg_imm(1, site);
                self.m.call_table(entry::CALL);
                if !stub {
                    self.m.reload_regs();
                }
                self.resume(pc);
            }
            Insn::Binary { op, lhs } if self.i.ops => {
                self.binary(pc, op, lhs, Rhs::Acc)?;
            }
            Insn::BinaryReg { op, lhs, rhs } if self.i.ops => {
                self.binary(pc, op, lhs, Rhs::Reg(rhs))?;
            }
            Insn::BinaryInt { op, lhs, imm } if self.i.ops => {
                self.binary(pc, op, lhs, Rhs::Imm(imm))?;
            }
            Insn::Unary(op) if self.i.ops => {
                if op == UnOp::TypeOf {
                    // The names follow the constant pool (`codegen::pool`).
                    let names = self.i.pool + (self.i.consts.len() * L::SIZE) as u64;
                    match entry::unary(op) {
                        Some(e) => self.operand_call(pc, e, 0, 0, names),
                        None => self.exec(pc),
                    }
                } else {
                    self.operator(pc, entry::unary(op), 0, 0);
                }
            }
            Insn::DefineNamed { obj, ic, .. } => {
                // `Tx::define_named_fast`: the fast helper on a site that
                // defines (or has not run), then the VM.
                let site = self.i.ic_addr(ic).filter(|_| {
                    self.i.layout != 0
                        && matches!(
                            self.i.ic_kinds.get(ic as usize).copied().unwrap_or(0),
                            kind::DEFINE | kind::EMPTY
                        )
                });
                if let (Some(site), Some(d)) = (site, reg_disp(obj)) {
                    self.m.arg_ctx(0);
                    self.m.arg_reg_addr(1, d);
                    self.m.arg_imm(2, site);
                    self.m.arg_imm(3, self.i.layout);
                    self.m.call_table(entry::DEFINE_NAMED_FAST);
                    self.m.reload_regs();
                    self.m.test(R::W0, false);
                    self.m.jump_if(Cond::Ne, self.pcs[pc + 1]);
                }
                self.exec(pc);
            }
            Insn::ForInNext { .. } => self.exec_via(pc, entry::FOR_IN_NEXT, true),
            Insn::GetArgKeyed { .. } => self.exec_via(pc, entry::GET_ARG_KEYED, true),
            Insn::GetIterator { .. }
            | Insn::IterStep { .. }
            | Insn::IterClose { .. }
            | Insn::IterCloseQuiet { .. } => self.exec_via(pc, entry::ITER, true),
            _ => self.exec(pc),
        }
        Some(())
    }
}
