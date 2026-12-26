//! The operations templates are written in (design-template-baseline.md
//! §5.3): named for what a template needs, not for machine instructions.
//! The machine registers, the calling convention and the encodings are
//! inside each implementation ([`super::x64::X64`], [`super::a64::A64`]);
//! templates and the driver are generic over [`Masm`] and contain no
//! `cfg(target_arch)`.
//!
//! The fixed registers of template code (§6.1): the frame's register 0
//! ([`Base::Regs`]), the address of the VM's accumulator ([`Base::Acc`]),
//! the context block ([`Base::Ctx`]), the helper table and the word
//! `undefined` ([`Masm::store_undef`], [`Masm::undef_plus`],
//! [`Masm::cmp_undef`]). Scratch registers ([`R`]) are never live across
//! a helper call or an instruction boundary.

/// A scratch register. `W0` holds a helper's result after
/// [`Masm::call_table`]; `W2` holds the entry pc from the prologue to the
/// dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum R {
    W0,
    W1,
    W2,
}

/// A scratch float register, no more live across a call or an instruction
/// boundary than an [`R`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum F {
    F0,
    F1,
}

/// The base of a memory operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Base {
    /// Register 0 of the frame (`Ctx::regs`, reloaded after helpers).
    Regs,
    /// The accumulator's address (`Ctx::acc`).
    Acc,
    /// The context block.
    Ctx,
    /// A scratch register holding an address.
    R(R),
}

/// A condition, after [`Masm::cmp`], [`Masm::cmp_imm`],
/// [`Masm::cmp_undef`], [`Masm::test`] or
/// [`Masm::sub_mem`] (which compare their operands: `a - b`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cond {
    Eq,
    Ne,
    /// Signed `<=`.
    Le,
    /// Signed `<`.
    Lt,
    /// Signed `>`.
    Gt,
    /// Signed `>=`.
    Ge,
    /// Unsigned `<=`.
    BelowEq,
    /// Unsigned `>`.
    Above,
    /// Signed overflow of the last [`IntOp::Add`] or [`IntOp::Sub`].
    Overflow,
}

/// A 32-bit integer operation ([`Masm::int_op`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IntOp {
    Add,
    Sub,
    And,
    Or,
    Xor,
    /// Shifts by the count modulo 32: left, arithmetic right, logical
    /// right.
    Shl,
    Sar,
    Shr,
}

/// A position in the code, bound once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Label(pub(crate) u32);

/// Why emission failed (the function stays with the other baseline).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Error {
    /// A label was used and never bound.
    Unbound,
    /// A branch or address does not reach its target (arm64's
    /// conditional branches, before the far form of S4).
    Range,
}

/// The emitter interface (design-template-baseline.md §5.3).
pub(crate) trait Masm {
    /// A fresh, unbound label.
    fn new_label(&mut self) -> Label;
    /// Binds `l` to the current offset.
    fn bind(&mut self, l: Label);

    /// The function's entry: saves the callee-saved registers, builds the
    /// fixed frame and loads the fixed registers (`table`: the helper
    /// table's address); the entry pc is in [`R::W2`] (zero-extended).
    fn prologue(&mut self, table: u64);
    /// The function's exit (bound by the caller to the epilogue label):
    /// restores the registers and returns [`R::W0`].
    fn epilogue(&mut self);
    /// Jumps through `table` (see [`Masm::dispatch_table`]) by the pc in
    /// [`R::W2`]; a pc above `n` jumps to `bad`.
    fn dispatch(&mut self, n: u32, table: Label, bad: Label);
    /// Binds `table` and emits it: one 32-bit offset per entry, relative to
    /// the table's start.
    fn dispatch_table(&mut self, table: Label, entries: &[Label]);

    /// `dst = [base + disp]` (64 bits).
    fn load(&mut self, dst: R, base: Base, disp: i32);
    /// `[base + disp] = src` (64 bits).
    fn store(&mut self, base: Base, disp: i32, src: R);
    /// `[base + disp] = undefined`.
    fn store_undef(&mut self, base: Base, disp: i32);
    /// `dst = v`.
    fn mov_imm(&mut self, dst: R, v: u64);
    /// `dst = src` (32 bits, zero-extended).
    fn mov32(&mut self, dst: R, src: R);
    /// `dst = undefined + k` (`null`, `false`, `true`, the hole).
    fn undef_plus(&mut self, dst: R, k: i32);
    /// `a >>= n` (logical).
    fn shr(&mut self, a: R, n: u8);
    /// `a |= v` (`v` small).
    fn or_imm(&mut self, a: R, v: u8);
    /// `dst = src >> 48`: the tag of the word in `src`.
    fn tag(&mut self, dst: R, src: R);
    /// `a |= t << 48`: the word with tag `t` (a tag as [`Masm::tag`]
    /// gives it) and the payload in `a`; `t` is lost.
    fn with_tag(&mut self, a: R, t: R);
    /// `a = a op b` on 32 bits, zero-extended; `b` is [`R::W1`] for the
    /// shifts. Sets [`Cond::Overflow`] for `Add` and `Sub`.
    fn int_op(&mut self, op: IntOp, a: R, b: R);
    /// Compares `a` with `b` (32 bits).
    fn cmp32(&mut self, a: R, b: R);
    /// Compares `a` with `v` (32 bits).
    fn cmp32_imm(&mut self, a: R, v: i32);
    /// `dst = src`, the bits as a double; the flags are kept.
    fn f_bits(&mut self, dst: F, src: R);
    /// `dst = src`, the signed 32-bit integer in it converted.
    fn f_int(&mut self, dst: F, src: R);
    /// Jumps to `l` if `a c b` (`Eq` or a signed order) holds; never if
    /// one of them is a NaN.
    fn f_jump(&mut self, c: Cond, a: F, b: F, l: Label);
    /// `dst = true` if `c` holds, else `false`; the flags are kept.
    fn bool_word(&mut self, dst: R, c: Cond);
    /// Compares `a` with `b` (64 bits).
    fn cmp(&mut self, a: R, b: R);
    /// Compares `a` with `v` (64 bits).
    fn cmp_imm(&mut self, a: R, v: i32);
    /// Compares `a` with the word `undefined`.
    fn cmp_undef(&mut self, a: R);
    /// Compares `a` (64 bits; 32 with `wide` false) with 0.
    fn test(&mut self, a: R, wide: bool);
    /// `[base + disp] -= v` (64 bits), compared as `old - v` with 0.
    fn sub_mem(&mut self, base: Base, disp: i32, v: u32);

    /// Jumps to `l`.
    fn jump(&mut self, l: Label);
    /// Jumps to `l` if `c` holds.
    fn jump_if(&mut self, c: Cond, l: Label);

    /// Starts a call: with `stub`, the callee is a stub (`stubs::STUB_CC`:
    /// System V argument registers, no callee-saved registers), and the
    /// next [`Masm::call_table`] restores every fixed register after it.
    fn begin_call(&mut self, stub: bool);
    /// Argument `i` of the next call = the context block.
    fn arg_ctx(&mut self, i: usize);
    /// Argument `i` of the next call = `v`.
    fn arg_imm(&mut self, i: usize, v: u64);
    /// Argument `i` of the next call = the address of the register word
    /// at `disp` (`regs + disp`; only for register arguments).
    fn arg_reg_addr(&mut self, i: usize, disp: i32);
    /// Calls helper table entry `entry`; the result is in [`R::W0`].
    fn call_table(&mut self, entry: u32);
    /// Calls the compiled entry at `[base + disp]` with `(ctx, pc)`; the
    /// result is in [`R::W0`].
    fn call_entry(&mut self, base: R, disp: i32, pc: u32);
    /// Reloads the frame's register 0 from the context block (the value
    /// stack may have moved).
    fn reload_regs(&mut self);
    /// Starts a listing line (`OXJS_TPL_DUMP`): text shown before the
    /// next operations.
    fn comment(&mut self, text: &dyn Fn() -> String);

    /// Resolves the labels; the machine code and the listing, if any.
    fn finish(self) -> Result<(Vec<u8>, Option<String>), Error>;
}

/// Labels and fixups shared by the implementations.
#[derive(Default)]
pub(crate) struct Labels {
    /// Offset of each label (`u32::MAX` while unbound).
    pub(crate) at: Vec<u32>,
}

impl Labels {
    pub(crate) fn new_label(&mut self) -> Label {
        self.at.push(u32::MAX);
        Label(self.at.len() as u32 - 1)
    }

    pub(crate) fn bind(&mut self, l: Label, off: usize) {
        debug_assert_eq!(self.at[l.0 as usize], u32::MAX, "label bound twice");
        self.at[l.0 as usize] = off as u32;
    }

    /// The offset of `l`, if bound.
    pub(crate) fn get(&self, l: Label) -> Option<usize> {
        let a = self.at[l.0 as usize];
        (a != u32::MAX).then_some(a as usize)
    }
}

/// The listing of a function being emitted (`OXJS_TPL_DUMP`): one line
/// per operation with its offset.
#[derive(Default)]
pub(crate) struct Listing {
    pub(crate) on: bool,
    pub(crate) text: String,
}

impl Listing {
    pub(crate) fn line(&mut self, off: usize, f: impl FnOnce() -> String) {
        if self.on {
            use std::fmt::Write;
            let _ = writeln!(self.text, "  {off:6x}  {}", f());
        }
    }

    pub(crate) fn comment(&mut self, f: &dyn Fn() -> String) {
        if self.on {
            self.text.push_str(&f());
            self.text.push('\n');
        }
    }
}
