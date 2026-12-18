//! The JSIR graph (design-jsir.md §3.1): basic blocks with parameters,
//! instructions in order inside a block, one terminator per block, SSA
//! values. Everything lives in flat vectors indexed by `u32` newtypes; the
//! graph holds no pointer into the VM, so it is `Send`.

use oxide_js_bytecode::code::BinOp;

use super::state::FrameState;
use super::types::{Rep, Type};

macro_rules! id {
    ($name:ident, $prefix:literal) => {
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub(crate) struct $name(pub(crate) u32);

        impl $name {
            pub(crate) fn index(self) -> usize {
                self.0 as usize
            }
        }

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, concat!($prefix, "{}"), self.0)
            }
        }
    };
}

id!(ValueId, "v");
id!(BlockId, "b");
id!(StateId, "s");

/// A slot of the interpreter frame: a register or the accumulator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Slot {
    Reg(u32),
    Acc,
}

/// Integer and floating-point arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Arith {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

/// Int32 bitwise operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Bits {
    And,
    Or,
    Xor,
    Shl,
    /// `>>`.
    Sar,
    /// `>>>` (the result's bits; its value is unsigned).
    Shr,
}

/// A comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Cmp {
    Lt,
    Gt,
    Le,
    Ge,
    Eq,
    Ne,
}

impl Cmp {
    /// The comparison a relational or equality operator makes on Numbers.
    pub(crate) fn of(op: BinOp) -> Option<Cmp> {
        Some(match op {
            BinOp::Lt => Cmp::Lt,
            BinOp::Gt => Cmp::Gt,
            BinOp::LtEq => Cmp::Le,
            BinOp::GtEq => Cmp::Ge,
            BinOp::Eq | BinOp::StrictEq => Cmp::Eq,
            BinOp::NotEq | BinOp::StrictNotEq => Cmp::Ne,
            _ => return None,
        })
    }
}

/// An operation (design-jsir.md §3.7; stage (a) has the operations opt1
/// lowers natively, everything else is an [`Op::Insn`] bridge).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Op {
    /// Parameter `i` of the instruction's block.
    Param(u32),
    ConstInt32(i32),
    /// A double, by its bits.
    ConstFloat64(u64),
    ConstBool(bool),
    /// A raw value word (`undefined`, `null`, Booleans, the hole).
    ConstWord(u64),
    /// The word in a frame slot (tagged).
    FrameLoad(Slot),
    /// Stores its operand (any representation, boxed as it is stored)
    /// into a frame slot. No result.
    FrameStore(Slot),
    BoxInt32,
    BoxFloat64,
    BoxBool,
    /// A word known to be a Number with an int32 value (opt1's `I32`
    /// type): its int32.
    UnboxInt32,
    /// A word known to be a Number: its `f64`.
    UnboxNumber,
    /// A word that may be anything: its `f64`, or a deopt.
    CheckedUnboxNumber,
    /// An `f64` that must be an int32 other than -0, or a deopt.
    CheckedFloat64ToInt32,
    Int32ToFloat64,
    /// An `i32` read as unsigned.
    Uint32ToFloat64,
    /// ToInt32 of an `f64`.
    TruncateFloat64ToInt32,
    /// `Add`, `Sub`, `Mul` on int32s; a deopt on overflow and -0.
    CheckedInt32Arith(Arith),
    /// `%` on int32s; a deopt for a non-positive divisor or a -0 result.
    CheckedInt32Rem,
    Int32Bits(Bits),
    Int32Not,
    /// `x + delta` (`++` / `--`); a deopt on overflow.
    CheckedInt32Step(i32),
    /// `-x`; a deopt for 0 and the minimum.
    CheckedInt32Neg,
    /// [`Op::CheckedInt32Arith`] (`Add`, `Sub`, `Mul`) whose operands' ranges
    /// exclude overflow and a -0 result (design-jsir.md §5.5,
    /// [`super::passes::ranges`]): the wrapping machine operation.
    Int32Arith(Arith),
    /// [`Op::CheckedInt32Step`] whose operand's range excludes overflow.
    Int32Step(i32),
    Float64Arith(Arith),
    Float64Neg,
    Int32Compare(Cmp),
    Float64Compare(Cmp),
    BoolNot,
    /// ToBoolean of the accumulator in the frame (`Tx::truthy_acc`).
    TruthyAcc,
    /// The truth of a Boolean word.
    BoolWordTruth,
    Int32Truth,
    Float64Truth,
    /// `Math.<op>` with the built-in proven by identity (opt1's inline
    /// `Math` calls): register `callee` must hold the native function whose
    /// behaviour is `f` (at offset `off` of its native data), else a deopt.
    /// Operands: the arguments as `f64`s (one or two).
    MathCall {
        op: super::analysis::MathOp,
        callee: u32,
        f: usize,
        off: usize,
    },
    /// `s.charCodeAt(i)` (`h_char_code_at`), `s` in register `this`:
    /// the code unit, or a deopt (another callee, not a string, not an
    /// index of it). Operand: the index as an `f64`.
    CharCodeAt {
        callee: u32,
        this: u32,
        f: usize,
        off: usize,
    },
    /// `String.fromCharCode(c)` into `Vm::acc` (`h_from_char_code`), or a
    /// deopt for another callee. Operand: the code as an `f64`. No result.
    FromCharCode {
        callee: u32,
        f: usize,
        off: usize,
    },
    /// `a.push(v)` (`h_array_push`), `a` and `v` in registers `this` and
    /// `arg`: the new length, or a deopt (another callee, not a dense
    /// Array append).
    ArrayPush {
        callee: u32,
        this: u32,
        arg: u32,
        f: usize,
        off: usize,
    },
    /// The `length` of the Array in register `.0` (an int32), or a deopt.
    ArrayLength(u32),
    /// The `length` of the primitive string in register `.0`, or a deopt.
    StrLength(u32),
    /// Checks that the operand (a word) is a live ordinary object or
    /// function in shaped mode with one of the shapes of shape set `set`
    /// ([`Graph::shape_sets`]), or deopts (design-jsir.md §3.7.3). No result:
    /// the facts pass ([`super::passes::facts`]) records the shape set of
    /// the operand value, and the field operations below rely on a
    /// dominating check of their object operand. (The prototype check of
    /// prototype-data loads, `CheckProto`, comes as an operation of its own
    /// on the receiver, or folded into the shape once `[[Prototype]]` is
    /// part of it.)
    /// `kinds`: also that the object's kind tag is in this mask (bit `t`
    /// for `kind_tags` tag `t`; a receiver, `ic::receiver_ok`: the kinds
    /// whose named properties are ordinary, see [`recv_kinds`]);
    /// [`KINDS_ANY`]: only the shape is compared (a prototype-chain level
    /// the site names, whose kind the site's fill checked: the receiver's
    /// shape implies the object).
    /// `lay`: any shape with the layout of one of the set's shapes passes
    /// (design-jsir.md §14.17: an own data property's slot depends only on
    /// the layout); proves nothing about the prototype, so it never
    /// stands for a check without `lay`.
    CheckShape {
        set: u32,
        kinds: u32,
        lay: bool,
    },
    /// Slot word `slot` of the object operand, which a dominating
    /// [`Op::CheckShape`] proved to have a shape whose word `slot` is a
    /// data property. Deopts only if an overflow word is missing (it
    /// cannot be, by the shape).
    LoadField {
        slot: u32,
    },
    /// The slot word of shape set `set` selected by the object operand's
    /// shape (a dominating [`Op::CheckShape`] with that set or a subset).
    LoadFieldPoly {
        set: u32,
    },
    /// Stores the Number operand (`Int32` or `Float64`, boxed) into slot
    /// word `slot` of the object operand (a dominating [`Op::CheckShape`]:
    /// a writable data property there). Operands: the object word and the
    /// value. No result; Numbers need no write barrier.
    StoreFieldNum {
        slot: u32,
    },
    /// Stores the tagged operand into slot word `slot` of the object operand
    /// (a dominating [`Op::CheckShape`]: a writable data property there),
    /// with the GC write barrier. Operands: the object word and the value.
    /// No result.
    StoreField {
        slot: u32,
    },
    /// An element of the typed array in register `reg` (opt1's typed-array
    /// loads): an int32 (`int`: int32 element kinds only) or a double, or a
    /// deopt (another receiver or kind, out of bounds, detached). Operand:
    /// the index (`Int32` or `Float64`).
    TypedLoad {
        reg: u32,
        int: bool,
    },
    /// Stores a Number into an element of the typed array in register
    /// `reg`, converted as the element kind says, or a deopt. Operands: the
    /// index (`Int32` or `Float64`) and the value (`Float64`). No result.
    TypedStore {
        reg: u32,
    },
    /// The address of element 0 of the typed array operand (a word), or a
    /// deopt: not a live typed array, a length-tracking view, a detached
    /// buffer, a view not within its buffer, more than `i32::MAX` elements
    /// (design-jsir.md §5.5, §14.29). Only JavaScript can detach, resize
    /// or transfer a buffer (a collection moves no bytes), so the address,
    /// [`Op::TypedLength`] and [`Op::TypedKind`] stay valid up to the next
    /// operation that may run JavaScript ([`super::effects::may_run_js`]);
    /// the passes keep them only that long ([`super::passes::bounds`]).
    TypedView,
    /// The element count of a typed array (an int32 in `[0, i32::MAX]`).
    /// Operands: the array word and its [`Op::TypedView`] (which passed).
    TypedLength,
    /// The element kind of a typed array (an index of
    /// `codegen::elements::KINDS`). Operands as [`Op::TypedLength`].
    TypedKind,
    /// An element of a typed array through its view: an int32 (`int`: int32
    /// element kinds only, others deopt) or a double. Operands: the view's
    /// address, kind and length, the index (`Int32` or `Float64`), the
    /// array word (which keeps the buffer alive across safepoints).
    /// `bounds`: the index is checked (an integral value in
    /// `[0, length)`, else a deopt); without, a pass proved it
    /// ([`super::passes::ranges`], [`super::passes::bounds`]).
    TypedLoadAt {
        int: bool,
        bounds: bool,
    },
    /// Stores a Number into an element of a typed array through its view,
    /// converted as the element kind says. Operands as
    /// [`Op::TypedLoadAt`], then the value (`Float64`). No result.
    TypedStoreAt {
        bounds: bool,
    },
    /// Deopts unless the index operand (`Int32` or `Float64`) is an
    /// integral value in `[0, length)`, the length operand an `Int32`
    /// (design-jsir.md §3.7.3's `CheckBounds`): a typed element access's
    /// bounds check moved to a loop's preheader (the index is loop
    /// invariant). No result.
    CheckBounds,
    /// The bounds check of a typed element access in a loop, moved to the
    /// loop's preheader ([`super::passes::bounds`], design-jsir.md §5.6):
    /// the access's index is `q + inv + k` for an induction variable `q`
    /// that starts at `q0` and changes by `step` per iteration and a loop
    /// invariant `inv`, and the loop runs while its induction variable `p`
    /// (start `p0`, `+1` per iteration, `-1` with `dec`) satisfies
    /// `p cmp bound`. Operands: `p0`, `bound`, `q0` (each `Int32` or
    /// `Float64`), the length (`Int32`), `inv` (`Int32` or `Float64`).
    /// Deopts unless `p0` is integral and either no iteration runs or
    /// `p0`, `q0` and `inv` are integral and below 2^31 in magnitude (a
    /// double `p` of 2^53 stops counting while `q` goes on) and every
    /// index of the iterations that run (`t` = 0, 1, ... while the test
    /// holds) is in `[0, length)`. No result.
    CheckIvBounds {
        cmp: Cmp,
        dec: bool,
        step: i32,
        k: i32,
    },
    /// The address of dense element 0 of the object operand (a word), or a
    /// deopt: not a live ordinary object or Array whose elements are dense,
    /// more than `i32::MAX` elements; `store`: an extensible Array whose
    /// elements are no longer than its `length` (design-jsir.md §5.5,
    /// §14.30). An element vector moves or changes length only when an
    /// operation adds or removes elements ([`super::effects::may_change_elements`]:
    /// a bridge, `push`, an inlined callee's appending store), and a
    /// collection moves no element storage, so the address and
    /// [`Op::DenseLength`] stay valid up to the next such operation.
    DenseView {
        store: bool,
    },
    /// Deopts unless the object operand is an Array whose dense elements
    /// are exactly as long as its `length` (design-jsir.md §5.5's
    /// `CheckPacked`): then a loop test `i < a.length` bounds the elements.
    /// Operands: the object word and its [`Op::DenseView`] (which passed).
    /// No result.
    CheckPacked,
    /// The length of the dense elements of an object (an int32 in
    /// `[0, i32::MAX]`). Operands: the object word and its
    /// [`Op::DenseView`] (which passed).
    DenseLength,
    /// A dense element through a view: the element's word, or a deopt for
    /// a hole. Operands: the view's address and length, the index (`Int32`
    /// or `Float64`), the object word (which keeps the elements alive
    /// across safepoints). `bounds`: the index is checked (an integral
    /// value in `[0, length)`, else a deopt); without, a pass proved or
    /// hoisted it.
    DenseLoadAt {
        bounds: bool,
    },
    /// Stores into a present dense element through a view (a deopt for a
    /// hole: storing there may reach a setter on the prototype chain).
    /// Operands as [`Op::DenseLoadAt`], then the value (`Int32` or
    /// `Float64`, boxed as it is stored, or a tagged word, with the GC
    /// write barrier). No result.
    DenseStoreAt {
        bounds: bool,
    },
    /// The `length` of the Array operand (a word; an int32), or a deopt
    /// (stage (e)'s [`Op::ArrayLength`] on a value, so the passes can hoist
    /// it and relate it to the elements' length).
    LoadArrayLength,
    /// Stores the Number operand (`Int32` or `Float64`) into the own data
    /// property inline-cache site `ic` holds for the object in register
    /// `reg` (the site read at run time: opt1's numeric `SetNamed`).
    /// Result: whether it stored (on a miss the caller runs the bridge).
    StoreNamedOwnNum {
        reg: u32,
        ic: u32,
    },
    /// The present dense element at the index operand (`Int32` or
    /// `Float64`) of the ordinary object or Array in register `reg`, or the
    /// hole word for any miss (the caller then runs the bridge).
    LoadDenseElement {
        reg: u32,
    },
    /// Stores into an existing element below an extensible Array's length
    /// in register `reg`. Operands: the index, and the value, an unboxed
    /// Number or the tagged accumulator (which is in `Vm::acc`; the store
    /// takes the write barrier check). Result: whether it stored.
    StoreDenseElement {
        reg: u32,
    },
    /// Whether a word is not the hole.
    IsNotHole,
    /// opt1's inlining guards for the `Call` whose callee and `this` are in
    /// registers `callee` and `this`: the callee is the function with code
    /// `code_word` of the running frame's realm, the native stack and the
    /// frame vector have room (a bail-out pushes the callee's frame), and
    /// `this` is an object if `this_object`. Result: whether they hold.
    InlineGuard {
        callee: u32,
        this: u32,
        code_word: u64,
        this_object: bool,
    },
    /// [`Op::InlineGuard`] on values (a call inside an inlined callee,
    /// design-jsir.md §5.3's `CheckFunction`): operands the callee and
    /// `this` words. Result: whether the callee is the function with code
    /// `code_word` of the running frame's realm, with room for the frames
    /// a bail-out pushes, and `this` an object if `this_object`.
    InlineGuardV {
        code_word: u64,
        this_object: bool,
    },
    /// Whether the operand word is the native function with behaviour `f`
    /// (at offset `off` of its native data): `Function.prototype.apply` for an
    /// inlined callee's `CallApplyArgs` (design-jsir.md §14.25).
    IsBuiltin {
        f: usize,
        off: usize,
    },
    /// Instruction `pc` of the innermost inlined callee of the operation's
    /// state run by the VM (stage (c): calls, allocations and anything
    /// else inlined code has no operation for): the outermost frame's
    /// values written, the inlined frames pushed and written
    /// (`h_push_virtual`), the instruction run in the innermost one
    /// (`rt::h_exec_inlined`: a call runs to completion), the frames
    /// popped again; its result is in `Vm::acc` (the instruction writes no
    /// register). Operand: the innermost callee's accumulator before the
    /// instruction. The state (`After`, innermost frame's accumulator
    /// `None`) is where compiled code leaves if the instruction does not
    /// complete (an exception: the frames stay, so handlers and stack
    /// traces see them) or the code was invalidated meanwhile.
    ExecInlined {
        pc: u32,
    },
    /// The `Call` at callee instruction `pc` of the innermost inlined callee
    /// of the operation's state, called with lazy inlined frames
    /// (design-jsir.md §14.25): the inlined frames' functions and arguments
    /// stored in extra slots of the frame, the frame's virtual-frames word
    /// set to descriptor `desc`, the callee's frame pushed from the template
    /// of call site `site` (the callee's own site of the call) and entered
    /// directly; the result in `Vm::acc`. When the template's guards fail,
    /// [`Op::ExecInlined`] (the frames materialized). Operands: the callee's
    /// accumulator, the call's callee, `this` and `argc` arguments, then per
    /// inlined frame (outermost first) its function and arguments.
    /// `kind` [`LAZY_GET`] / [`LAZY_SET`]: the inlined callee's `GetNamed` /
    /// `SetNamed` at `pc` through its inline-cache site `site` instead
    /// (an accessor run as a nested call with the frames described,
    /// `rt::h_accessor_lazy`); operands: the callee's accumulator (a store's
    /// value), the receiver, the receiver again, then the frames' values.
    /// `name`: the address of a load's property name in the callee's constant
    /// pool (0: none), for `[[Get]]` when the site does not apply.
    /// `ways` (a call): nonzero, `site` is an `rt::LazySites` of that many
    /// frame templates (design-jsir.md §14.26).
    CallLazy {
        pc: u32,
        site: i64,
        desc: u32,
        argc: u32,
        kind: u8,
        name: i64,
        ways: u8,
    },
    /// The `Call` at callee instruction `pc` of the innermost inlined callee
    /// of the operation's state as a direct call of a WebAssembly function
    /// (`rt::h_call_wasm`), after a guard on the callee's word: the inlined
    /// frames described as for [`Op::CallLazy`] (descriptor `desc`) while
    /// it runs; `site` is the `wasm::jscall::WasmDirect` of the function,
    /// `sig` its signature (`wasm::jscall::sig_code`). Operands: per inlined
    /// frame (outermost first) its function and arguments (tagged), then
    /// the converted arguments (`Int32` for `i32` parameters, `Float64`
    /// for the others). Result: an `i32` result as `Int32`, an `f32` or
    /// `f64` one as `Float64` (canonical NaN), else an unused `Int32`. The
    /// state (`After`) is where an exception leaves (as for `CallLazy`).
    CallWasm {
        pc: u32,
        site: i64,
        desc: u32,
        sig: u32,
    },
    /// [`Op::MathCall`] in an inlined callee: operands the callee word
    /// (which must be the built-in with behaviour `f`), then the arguments
    /// as `f64`s; a deopt otherwise.
    MathCallV {
        op: super::analysis::MathOp,
        f: usize,
        off: usize,
    },
    /// The word at a fixed address (an inlined callee's constant pool).
    PoolWord(i64),
    /// Equality operator `op` (`==`, `!=`, `===` or `!==`) of two words
    /// (design-jsir.md §14.24: an inlined callee's operator whose feedback
    /// saw other values than Numbers): the Boolean word, or the hole when
    /// the VM must decide (`==` with conversions, `[[IsHTMLDDA]]`
    /// objects). Operands: the two words.
    EqWords {
        op: BinOp,
    },
    /// [`Op::LoadDenseElement`] on words (an inlined callee's `GetKeyed`):
    /// the present dense element of the ordinary object or Array; on a miss
    /// `rt::h_keyed_get_v` (holes and indexes past the elements, string
    /// keys through the keyed site at `site`, 0: none); the hole if that
    /// misses too. Operands: the object and key words. `typed`: the
    /// callee's site saw a typed array, whose in-bounds elements (not the
    /// BigInt kinds) are read in machine code before the helper
    /// (design-jsir.md §14.32).
    LoadElementV {
        site: i64,
        typed: bool,
    },
    /// [`Op::StoreDenseElement`] on words (an inlined callee's
    /// `SetKeyed`): stores into an existing element below an extensible
    /// Array's length, with the write barrier; on a miss
    /// `rt::h_keyed_set_v` (appends). Operands: the object, key and value
    /// words. Result: whether it stored.
    StoreElementV,
    /// `LdaEnv { depth, slot }` of an inlined callee (`rt::h_value_op`):
    /// the slot of its function's environment. Operand: the function word.
    EnvLoad {
        depth: u32,
        slot: u32,
    },
    /// `StaEnv { depth, slot }` of an inlined callee. Operands: the
    /// function word and the value. No result.
    EnvStore {
        depth: u32,
        slot: u32,
    },
    /// `CreateClosure(c)` of an inlined callee: the new closure over its
    /// function's environment, or the hole. Allocates (no safepoint).
    /// Operand: the function word.
    ClosureV {
        c: u32,
    },
    /// An allocation or frame read of the compiled function's own frame
    /// (`oxide_js_vm::jit::light_op` operation `op`, operands `x`, `y`;
    /// `rt::h_light_v`): the new object or the value, or the hole (the
    /// bridge runs the instruction then). Allocates (no safepoint), reads
    /// the frame (its environment, function, arguments count, `new.target`)
    /// but no register or accumulator. No operand.
    LightV {
        op: u32,
        x: u32,
        y: u32,
    },
    /// `GetNamed` of an inlined callee through its site at `site`
    /// (`rt::h_named_get_v`: the site's fast path, then the megamorphic
    /// cache with the name at pool address `name`, 0: none): the
    /// property's word, or the hole for a miss. Operand: the object word.
    NamedGetV {
        site: i64,
        name: i64,
    },
    /// `SetNamed` of an inlined callee through its site at `site`
    /// (`rt::h_named_set_v`: an own data property or a cached transition,
    /// which changes the object's shape). Operands: the object word and
    /// the value. Result: whether it stored.
    NamedSetV {
        site: i64,
    },
    /// The receiver of a `new` run inline (`ConstructKnown`, design-jsir.md
    /// §14.24; `Vm::jit_construct_this` through `rt::h_value_op`): an
    /// ordinary object whose prototype is the constructor's `prototype`,
    /// or the hole. Allocates (no safepoint). Operand: the constructor.
    NewThis,
    /// The prototype the receiver of a `new` run inline gets
    /// (`Vm::jit_ctor_proto`: the constructor's `prototype`, else
    /// `%Object.prototype%`), or the hole. What [`Op::NewThis`] becomes when
    /// escape analysis sinks the receiver (design-jsir.md §5.4,
    /// [`super::passes::escape`]): the object is not allocated, only its
    /// prototype read. May create the prototype object (allocates, no
    /// safepoint). Operand: the constructor.
    CtorProto,
    /// Deopts unless the operand word is `.0` (an object's handle bits:
    /// the prototype of a sunk receiver is the one the compilation assumed,
    /// [`super::passes::escape`]). No result.
    CheckWord(u64),
    /// Deopts if the operand word is `undefined` or `null`
    /// (`RequireObjectCoercible`: the VM throws the TypeError after the
    /// deopt). No result; no other effect, so it keeps nothing in a loop
    /// from being hoisted.
    CheckNotNullish,
    /// An allocation that escape analysis removed (design-jsir.md §5.4):
    /// it has no machine value and appears only in frame states, whose
    /// [`super::state::FrameState::sunk`] says how to build the object if
    /// compiled code leaves there. Never lowered.
    Virtual(u32),
    /// Whether a word is an object.
    IsObject,
    /// Whether `InitFields` of the class constructor operand has nothing
    /// to do (`rt::value_op::NO_FIELDS`).
    NoFields,
    /// A named load through the inline-cache site at address `site`, read
    /// at run time (an own data property at `depth` 0, with the site's
    /// polymorphic entries, or a prototype data property `depth` levels
    /// up): the hole word on any miss
    /// (the caller then runs the bridge, which updates the site). For sites
    /// whose shapes changed after the code was compiled (a field operation
    /// deopted there), so later hits follow the site. Operand: the object
    /// word.
    LoadNamedSiteOrHole {
        site: i64,
        depth: u8,
    },
    /// The getter (`setter`: the setter) of the prototype accessor the
    /// plain inline-cache site at `site` resolves to, read at run time (the
    /// receiver's shape and the cached chain's shapes `depth` levels up,
    /// then the holder's slot): a function word or `undefined`; the hole
    /// word on a miss. Design-jsir.md §14.26 (inlined accessors). Operand:
    /// the receiver word.
    AccessorFn {
        site: i64,
        depth: u8,
        setter: bool,
    },
    /// A named load of generic code without a deopt (design-jsir.md
    /// §14.22): the field operations of [`Graph::soft_loads`]`[load]`
    /// (the receiver's shapes, or layouts, and the prototype chain's
    /// shapes as compiled) on a hit; on a miss the site at `site` read at
    /// run time ([`Op::LoadNamedSiteOrHole`] with `depth`; `u8::MAX`: no
    /// site read), else the hole word (the caller then runs the bridge).
    /// Proves no shape. Operand: the object word.
    LoadNamedSoft {
        load: u32,
        site: i64,
        depth: u8,
    },
    /// A global variable through the site at `site` of kind `kind`
    /// (`oxide_js_vm::ic::kind::GLOBAL_*`). Deopts.
    LoadGlobalSite {
        site: i64,
        kind: u8,
    },
    /// Whether a word is `undefined` or `null`.
    IsNullish,
    /// Whether a word is `undefined`.
    IsUndefined,
    /// Charges `n` instructions to the step budget.
    Charge(u32),
    /// The budget check of a loop back-edge to the header at `pc`
    /// (`h_safepoint` when the budget is used up). Its state says what to
    /// write back if the safepoint leaves compiled code.
    Safepoint(u32),
    /// The bridge: bytecode instruction `pc` run by the baseline's emitter,
    /// its operands in the frame, its results read back with
    /// [`Op::FrameLoad`]. Its state says what to write back if the
    /// instruction leaves compiled code.
    Insn(u32),
}

/// [`Graph::quiet`]: the bridge may run JavaScript.
pub(crate) const QUIET_NONE: u8 = 0;
/// [`Graph::quiet`]: the bridge runs no JavaScript, but may add elements
/// (an Array literal's elements).
pub(crate) const QUIET_ELEMENTS: u8 = 1;
/// [`Graph::quiet`]: the bridge runs no JavaScript and changes no object's
/// elements (it may allocate, and throw).
pub(crate) const QUIET_ALL: u8 = 2;

/// The type of a parameter or result in a signature of [`Op::CallWasm`]
/// (`wasm::jscall::sig_code`).
pub(crate) const SIG_I32: u32 = 1;
pub(crate) const SIG_F32: u32 = 2;
pub(crate) const SIG_F64: u32 = 3;

/// The number of parameters of signature `sig` (`wasm::jscall::sig_code`).
pub(crate) fn sig_params(sig: u32) -> usize {
    ((sig >> 16) & 0xf) as usize
}

/// The type of parameter `i` of signature `sig` (`wasm::jscall::sig_code`).
pub(crate) fn sig_param(sig: u32, i: usize) -> u32 {
    (sig >> (2 * i)) & 3
}

/// The result type of signature `sig` (`wasm::jscall::sig_code`; 0: none).
pub(crate) fn sig_result(sig: u32) -> u32 {
    (sig >> 20) & 3
}

/// [`Op::CallLazy`] kinds.
pub(crate) const LAZY_CALL: u8 = 0;
pub(crate) const LAZY_GET: u8 = 1;
pub(crate) const LAZY_SET: u8 = 2;
/// [`LAZY_SET`] of strict code (design-jsir.md §14.26: a store whose site
/// does not apply does `[[Set]]` by name, which throws on failure).
pub(crate) const LAZY_SET_STRICT: u8 = 3;

impl Op {
    /// Whether the operation defines a value.
    pub(crate) fn has_result(self) -> bool {
        !matches!(
            self,
            Op::FrameStore(_)
                | Op::Charge(_)
                | Op::Safepoint(_)
                | Op::Insn(_)
                | Op::ExecInlined { .. }
                | Op::CallLazy { .. }
                | Op::FromCharCode { .. }
                | Op::TypedStore { .. }
                | Op::CheckShape { .. }
                | Op::StoreFieldNum { .. }
                | Op::StoreField { .. }
                | Op::EnvStore { .. }
                | Op::TypedStoreAt { .. }
                | Op::CheckBounds
                | Op::CheckIvBounds { .. }
                | Op::DenseStoreAt { .. }
                | Op::CheckPacked
                | Op::CheckWord(_)
                | Op::CheckNotNullish
        )
    }

    /// Whether the operation may deoptimize (needs a [`FrameState`] whose
    /// exit is a deopt).
    pub(crate) fn deopts(self) -> bool {
        matches!(
            self,
            Op::CheckedUnboxNumber
                | Op::CheckedFloat64ToInt32
                | Op::CheckedInt32Arith(_)
                | Op::CheckedInt32Rem
                | Op::CheckedInt32Step(_)
                | Op::CheckedInt32Neg
                | Op::MathCall { .. }
                | Op::MathCallV { .. }
                | Op::CharCodeAt { .. }
                | Op::FromCharCode { .. }
                | Op::ArrayPush { .. }
                | Op::ArrayLength(_)
                | Op::StrLength(_)
                | Op::CheckShape { .. }
                | Op::LoadField { .. }
                | Op::LoadFieldPoly { .. }
                | Op::StoreFieldNum { .. }
                | Op::StoreField { .. }
                | Op::TypedLoad { .. }
                | Op::TypedStore { .. }
                | Op::LoadGlobalSite { .. }
                | Op::TypedView
                | Op::TypedLoadAt { .. }
                | Op::TypedStoreAt { .. }
                | Op::CheckBounds
                | Op::CheckIvBounds { .. }
                | Op::DenseView { .. }
                | Op::DenseLoadAt { .. }
                | Op::DenseStoreAt { .. }
                | Op::LoadArrayLength
                | Op::CheckPacked
                | Op::CheckWord(_)
                | Op::CheckNotNullish
        )
    }

    /// Whether the operation needs a state (a deopt, or an exit that
    /// writes the frame back).
    pub(crate) fn needs_state(self) -> bool {
        self.deopts()
            || matches!(
                self,
                Op::Safepoint(_)
                    | Op::Insn(_)
                    | Op::ExecInlined { .. }
                    | Op::CallLazy { .. }
                    | Op::CallWasm { .. }
            )
    }

    /// Whether the operation is a safepoint at which compiled code calls
    /// into the VM (it may collect, run JavaScript and leave compiled
    /// code): a back-edge's budget check or a bridge.
    pub(crate) fn is_safepoint(self) -> bool {
        matches!(
            self,
            Op::Safepoint(_)
                | Op::Insn(_)
                | Op::ExecInlined { .. }
                | Op::CallLazy { .. }
                | Op::CallWasm { .. }
        )
    }

    /// The representations of the operands, if fixed (`None`: any, as for
    /// [`Op::FrameStore`]).
    pub(crate) fn operand_rep(self) -> Option<Rep> {
        Some(match self {
            Op::BoxInt32
            | Op::Int32ToFloat64
            | Op::Uint32ToFloat64
            | Op::CheckedInt32Arith(_)
            | Op::Int32Arith(_)
            | Op::CheckedInt32Rem
            | Op::Int32Bits(_)
            | Op::Int32Not
            | Op::CheckedInt32Step(_)
            | Op::Int32Step(_)
            | Op::CheckedInt32Neg
            | Op::Int32Compare(_)
            | Op::Int32Truth => Rep::Int32,
            Op::BoxFloat64
            | Op::CheckedFloat64ToInt32
            | Op::TruncateFloat64ToInt32
            | Op::Float64Arith(_)
            | Op::Float64Neg
            | Op::Float64Compare(_)
            | Op::Float64Truth
            | Op::MathCall { .. }
            | Op::CharCodeAt { .. }
            | Op::FromCharCode { .. } => Rep::Float64,
            Op::BoxBool | Op::BoolNot => Rep::Bool,
            Op::UnboxInt32
            | Op::UnboxNumber
            | Op::CheckedUnboxNumber
            | Op::BoolWordTruth
            | Op::IsNotHole
            | Op::IsNullish
            | Op::IsUndefined
            | Op::LoadNamedSiteOrHole { .. }
            | Op::AccessorFn { .. }
            | Op::LoadNamedSoft { .. }
            | Op::CheckShape { .. }
            | Op::LoadField { .. }
            | Op::LoadFieldPoly { .. }
            | Op::StoreField { .. }
            | Op::InlineGuardV { .. }
            | Op::IsBuiltin { .. }
            | Op::ExecInlined { .. }
            | Op::CallLazy { .. }
            | Op::EqWords { .. }
            | Op::LoadElementV { .. }
            | Op::StoreElementV
            | Op::EnvLoad { .. }
            | Op::EnvStore { .. }
            | Op::ClosureV { .. }
            | Op::LightV { .. }
            | Op::NamedGetV { .. }
            | Op::NamedSetV { .. }
            | Op::NewThis
            | Op::CtorProto
            | Op::CheckWord(_)
            | Op::CheckNotNullish
            | Op::IsObject
            | Op::NoFields
            | Op::TypedView
            | Op::DenseView { .. }
            | Op::LoadArrayLength => Rep::Tagged,
            _ => return None,
        })
    }

    /// The number of operands (`None`: variable).
    pub(crate) fn arity(self) -> Option<usize> {
        Some(match self {
            Op::Param(_)
            | Op::ConstInt32(_)
            | Op::ConstFloat64(_)
            | Op::ConstBool(_)
            | Op::ConstWord(_)
            | Op::FrameLoad(_)
            | Op::TruthyAcc
            | Op::Charge(_)
            | Op::Safepoint(_)
            | Op::Insn(_)
            | Op::ArrayPush { .. }
            | Op::ArrayLength(_)
            | Op::StrLength(_)
            | Op::InlineGuard { .. }
            | Op::LightV { .. }
            | Op::PoolWord(_)
            | Op::Virtual(_)
            | Op::LoadGlobalSite { .. } => 0,
            Op::MathCall { .. }
            | Op::MathCallV { .. }
            | Op::CallLazy { .. }
            | Op::CallWasm { .. } => return None,
            Op::TypedLoadAt { .. } => 5,
            Op::TypedStoreAt { .. } => 6,
            Op::CheckIvBounds { .. } => 5,
            Op::DenseLoadAt { .. } => 4,
            Op::DenseStoreAt { .. } => 5,
            Op::CheckedInt32Arith(_)
            | Op::Int32Arith(_)
            | Op::TypedLength
            | Op::TypedKind
            | Op::DenseLength
            | Op::CheckPacked
            | Op::CheckBounds
            | Op::CheckedInt32Rem
            | Op::Int32Bits(_)
            | Op::Float64Arith(_)
            | Op::Int32Compare(_)
            | Op::Float64Compare(_)
            | Op::TypedStore { .. }
            | Op::StoreDenseElement { .. }
            | Op::StoreFieldNum { .. }
            | Op::StoreField { .. }
            | Op::InlineGuardV { .. }
            | Op::EqWords { .. }
            | Op::LoadElementV { .. }
            | Op::EnvStore { .. }
            | Op::NamedSetV { .. } => 2,
            Op::StoreElementV => 3,
            _ => 1,
        })
    }
}

/// One instruction; its id is the id of the value it defines.
#[derive(Debug, Clone)]
pub(crate) struct InstData {
    pub(crate) op: Op,
    pub(crate) args: Vec<ValueId>,
    pub(crate) ty: Type,
    pub(crate) rep: Rep,
    pub(crate) state: Option<StateId>,
    pub(crate) block: BlockId,
    /// The bytecode instruction it belongs to.
    pub(crate) pc: u32,
}

/// A control-flow edge with the arguments of the target's parameters.
#[derive(Debug, Clone)]
pub(crate) struct Edge {
    pub(crate) to: BlockId,
    pub(crate) args: Vec<ValueId>,
}

/// How a block ends.
#[derive(Debug, Clone)]
pub(crate) enum Term {
    /// Not built yet (the verifier rejects it).
    Unset,
    Jump(Edge),
    Branch {
        cond: ValueId,
        then: Edge,
        else_: Edge,
    },
    /// The bridge for bytecode instruction `pc`, which has a jump target
    /// or does not fall through: the baseline's emitter continues at
    /// `next` (`None`: leaves compiled code at `pc + 1`) or at `target`
    /// (`None`: leaves compiled code at the target). `state`: what to write
    /// back when it leaves.
    Bridge {
        pc: u32,
        next: Option<Edge>,
        target: Option<Edge>,
        state: StateId,
    },
    /// Returns from the frame (the result is in the accumulator).
    Return {
        pc: u32,
    },
    /// Leaves compiled code through the state's exit without recording a
    /// deopt reason (the code stays): the interpreter runs the state's
    /// instruction (an inlined callee's `throw`, from its materialized
    /// frame, so handlers and stack traces see the inlined frames).
    Leave(StateId),
    /// Deoptimizes through the state's exit, recording its reason: a slow
    /// path that escape analysis replaced (design-jsir.md §5.4,
    /// [`super::passes::escape`]; the reason makes the next compilation
    /// keep the slow path).
    Deopt(StateId),
}

impl Term {
    /// The edges of the terminator.
    pub(crate) fn edges(&self) -> Vec<&Edge> {
        match self {
            Term::Unset | Term::Return { .. } | Term::Leave(_) | Term::Deopt(_) => Vec::new(),
            Term::Jump(e) => vec![e],
            Term::Branch { then, else_, .. } => vec![then, else_],
            Term::Bridge { next, target, .. } => next.iter().chain(target.iter()).collect(),
        }
    }
}

/// What a block is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockKind {
    Normal,
    /// Entered from the dispatch at pc 0.
    Entry,
    /// Entered from the dispatch at a loop header or handler target `pc`
    /// (OSR and catch entries): loads and checks the registers the target
    /// block takes as parameters.
    PcEntry(u32),
    /// A loop back-edge: the step budget check, then the jump to the
    /// header.
    BackEdge,
}

#[derive(Debug, Clone)]
pub(crate) struct BlockData {
    pub(crate) kind: BlockKind,
    /// The bytecode instruction it starts at.
    pub(crate) pc: u32,
    pub(crate) params: Vec<ValueId>,
    pub(crate) insts: Vec<ValueId>,
    pub(crate) term: Term,
}

/// A function in JSIR.
#[derive(Debug, Clone, Default)]
pub(crate) struct Graph {
    pub(crate) blocks: Vec<BlockData>,
    pub(crate) insts: Vec<InstData>,
    pub(crate) states: Vec<FrameState>,
    /// The entry blocks: pc 0 first, then the loop headers and handler
    /// targets, by pc.
    pub(crate) entries: Vec<(u32, BlockId)>,
    /// The bytecode instruction count of the function.
    pub(crate) num_insns: u32,
    /// Shape sets of [`Op::CheckShape`] and [`Op::LoadFieldPoly`]: 1-4
    /// `(shape, slot word)` pairs, distinct shapes.
    pub(crate) shape_sets: Vec<Vec<(u32, u64)>>,
    /// The layouts of the shapes of the sets (shape, layout; from
    /// `Source::layouts`), for `CheckShape { lay: true }`.
    pub(crate) layouts: Vec<(u32, u32)>,
    /// The fast paths of [`Op::LoadNamedSoft`].
    pub(crate) soft_loads: Vec<SoftLoad>,
    /// The loops, by header.
    pub(crate) loops: Vec<Loop>,
    /// Bytecode instructions whose checks are not hoisted (a hoisted one
    /// failed before: `REASON_HOISTED`).
    pub(crate) no_hoist: Vec<bool>,
    /// `length` loads whose hoisted [`Op::CheckPacked`] failed before
    /// (`REASON_HOISTED | REASON_PACKED`).
    pub(crate) no_packed: Vec<bool>,
    /// Per bytecode instruction, what its bridge ([`Op::Insn`]) may do
    /// besides reading and writing the frame ([`super::effects::bridge_quiet`]):
    /// [`QUIET_NONE`], [`QUIET_ELEMENTS`] or [`QUIET_ALL`].
    pub(crate) quiet: Vec<u8>,
    /// The values stored in extra root slots at each safepoint (computed
    /// last, [`super::passes::roots`]).
    pub(crate) roots: super::passes::roots::Roots,
    /// Whether code may leave through an `Op::CallLazy`'s state after the
    /// call (a dependency check, the after-calls test mode): if not, only
    /// the outermost part of those states (written on an exception) needs
    /// to survive the call (design-jsir.md §14.25).
    pub(crate) lazy_states: bool,
    /// Slow paths of inline guards and fast paths that escape analysis may
    /// replace by a deopt (design-jsir.md §5.4, [`super::passes::escape`]).
    pub(crate) slow_arms: Vec<SlowArm>,
    /// The receivers of `new`s run inline ([`Op::NewThis`]) whose
    /// prototype and empty shape the snapshot knew: (prototype bits,
    /// shape, the `new`'s deopt state for [`SlowArm`]s).
    pub(crate) receivers: std::collections::HashMap<ValueId, (u64, u32, StateId)>,
    /// What the inline-cache site of each [`Op::NamedSetV`] held when the
    /// code was submitted, if escape analysis can use it.
    pub(crate) store_sites: std::collections::HashMap<ValueId, StoreSite>,
    /// The compiled function's registers that may be read before they are
    /// written, from each pc on (bit sets; `opt::Plan::live`), and whether
    /// the accumulator may be.
    pub(crate) live: Vec<super::analysis::Regs>,
    pub(crate) acc_live: Vec<bool>,
    /// Calls (pcs of the compiled function) at which a slow path escape
    /// analysis replaced deopted before (`REASON_SINK`): none is replaced
    /// in their inlined code.
    pub(crate) no_sink: Vec<bool>,
}

/// A slow path escape analysis may replace by a deopt (design-jsir.md
/// §5.4): block `arm` (and what only it reaches); `state` re-runs the
/// instruction the fast path stands for (a `Before` state with reason
/// `REASON_SINK | root_pc`).
#[derive(Debug, Clone)]
pub(crate) struct SlowArm {
    pub(crate) arm: BlockId,
    pub(crate) state: StateId,
}

/// An inline-cache site of a named store as the snapshot saw it, for
/// stores into sunk objects (design-jsir.md §5.4).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StoreSite {
    /// The receiver shape the site applies to.
    pub(crate) shape: u32,
    /// The slot word stored.
    pub(crate) slot: u32,
    /// An `ADD` transition: the shape after it (the property is appended
    /// at `slot`); `None`: a store into an existing own data property.
    pub(crate) to: Option<u32>,
    /// For `ADD`: the prototype chain the site guards, per level the
    /// object's value word and its shape (`None`: a stable shape the code
    /// depends on).
    pub(crate) chain: Vec<(u64, Option<u32>)>,
}

/// The fast path of an [`Op::LoadNamedSoft`]: the receiver's check
/// (`CheckShape`'s `set`, `kinds`, `lay`), then either the receiver's slot
/// (`own`; the set's slots, selected by shape if they differ) or, per
/// prototype level (none for a property missing on a receiver without
/// prototype), the level's object (a constant word) and its
/// shape (`None`: a stable shape, design-jsir.md §7.4), then the holder's
/// slot `slot` or `undefined` (`missing`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SoftLoad {
    pub(crate) set: u32,
    pub(crate) kinds: u32,
    pub(crate) lay: bool,
    pub(crate) own: bool,
    pub(crate) chain: Vec<(u64, Option<u32>)>,
    pub(crate) slot: u64,
    pub(crate) missing: bool,
}

/// `CheckShape::kinds` of a check that does not look at the kind.
pub(crate) const KINDS_ANY: u32 = u32::MAX;

/// `CheckShape::kinds` of a receiver check (design-jsir.md §14.19): the
/// kinds whose named properties the VM's sites treat as ordinary
/// (`ic::recv_class` is `Recv::Plain`: `kind_tags::PLAIN_MASK`, and with
/// `OXJS_IC_ARGUMENTS` on, which the VM reads once, arguments objects and
/// typed arrays, whose exotic keys no site caches); without Arrays for a
/// site whose key is `length` (`ic::FLAG_LENGTH`: an Array's `length` is
/// not in its shape). Host objects (their class decides) and the exotic
/// kinds (proxies, strings, module namespaces, ...) are never included.
pub(crate) fn recv_kinds(length: bool) -> u32 {
    use oxide_js_vm::object::kind_tags as t;
    let mut m = t::PLAIN_MASK;
    if oxide_js_vm::icstats::knobs().arguments {
        m |= (1 << t::ARGUMENTS) | (1 << t::TYPED_ARRAY);
    }
    if length {
        m &= !(1 << t::ARRAY);
    }
    debug_assert!(m >> 32 == 0 && m & (1 << t::HOST) == 0);
    m as u32
}

/// A loop of the bytecode (a header with back-edges into it).
#[derive(Debug, Clone)]
pub(crate) struct Loop {
    /// The header's pc.
    pub(crate) pc: u32,
    /// The header block: its predecessors are the preheader and the
    /// back-edge blocks.
    pub(crate) header: BlockId,
    /// The preheader: the join of the forward edges into the loop and of
    /// its entry block; jumps to the header.
    pub(crate) pre: BlockId,
    /// The values a deopt at the end of the preheader writes back (`Before`
    /// the header): its unboxed registers.
    pub(crate) state_regs: Vec<(u32, ValueId)>,
}

impl Graph {
    pub(crate) fn add_block(&mut self, kind: BlockKind, pc: u32) -> BlockId {
        let id = BlockId(self.blocks.len() as u32);
        self.blocks.push(BlockData {
            kind,
            pc,
            params: Vec::new(),
            insts: Vec::new(),
            term: Term::Unset,
        });
        id
    }

    pub(crate) fn block(&self, b: BlockId) -> &BlockData {
        &self.blocks[b.index()]
    }

    pub(crate) fn block_mut(&mut self, b: BlockId) -> &mut BlockData {
        &mut self.blocks[b.index()]
    }

    pub(crate) fn inst(&self, v: ValueId) -> &InstData {
        &self.insts[v.index()]
    }

    /// Adds a parameter of representation `rep` and type `ty` to `b`.
    pub(crate) fn add_param(&mut self, b: BlockId, rep: Rep, ty: Type) -> ValueId {
        let i = self.block(b).params.len() as u32;
        let pc = self.block(b).pc;
        let v = ValueId(self.insts.len() as u32);
        self.insts.push(InstData {
            op: Op::Param(i),
            args: Vec::new(),
            ty,
            rep,
            state: None,
            block: b,
            pc,
        });
        self.block_mut(b).params.push(v);
        v
    }

    /// Appends an instruction to `b`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push(
        &mut self,
        b: BlockId,
        op: Op,
        args: Vec<ValueId>,
        rep: Rep,
        ty: Type,
        state: Option<StateId>,
        pc: u32,
    ) -> ValueId {
        let v = ValueId(self.insts.len() as u32);
        self.insts.push(InstData {
            op,
            args,
            ty,
            rep,
            state,
            block: b,
            pc,
        });
        self.block_mut(b).insts.push(v);
        v
    }

    pub(crate) fn add_state(&mut self, s: FrameState) -> StateId {
        let id = StateId(self.states.len() as u32);
        self.states.push(s);
        id
    }

    pub(crate) fn state(&self, s: StateId) -> &FrameState {
        &self.states[s.index()]
    }

    /// The values of instruction `v`'s state that code may still write after
    /// it (a safepoint's state: all of them, except for an `Op::CallLazy`
    /// without [`Graph::lazy_states`], whose outermost part only).
    pub(crate) fn state_values_after(&self, v: ValueId) -> Vec<ValueId> {
        let d = self.inst(v);
        let Some(s) = d.state else {
            return Vec::new();
        };
        let st = self.state(s);
        if matches!(d.op, Op::CallLazy { .. } | Op::CallWasm { .. }) && !self.lazy_states {
            return st
                .acc
                .iter()
                .copied()
                .chain(st.regs.iter().map(|r| r.1))
                .collect();
        }
        st.values().collect()
    }

    /// The successors of `b`.
    pub(crate) fn succs(&self, b: BlockId) -> Vec<BlockId> {
        self.block(b).term.edges().iter().map(|e| e.to).collect()
    }

    /// The instruction count (statistics).
    pub(crate) fn size(&self) -> usize {
        self.blocks.iter().map(|b| b.insts.len() + 1).sum()
    }
}

impl Graph {
    /// The blocks reachable from the entries in reverse post-order (each
    /// entry's blocks after those of the entries before it).
    pub(crate) fn rpo(&self) -> Vec<BlockId> {
        let n = self.blocks.len();
        let mut seen = vec![false; n];
        let mut post = Vec::with_capacity(n);
        for &(_, e) in self.entries.iter().rev() {
            if seen[e.index()] {
                continue;
            }
            // Iterative DFS: (block, next successor to visit).
            seen[e.index()] = true;
            let mut stack = vec![(e, 0usize)];
            while let Some(&mut (b, ref mut i)) = stack.last_mut() {
                let succs = self.succs(b);
                if let Some(&s) = succs.get(*i) {
                    *i += 1;
                    if !seen[s.index()] {
                        seen[s.index()] = true;
                        stack.push((s, 0));
                    }
                } else {
                    post.push(b);
                    stack.pop();
                }
            }
        }
        post.reverse();
        post
    }
}

impl Term {
    /// The edges of the terminator, mutable.
    pub(crate) fn edges_mut(&mut self) -> Vec<&mut Edge> {
        match self {
            Term::Unset | Term::Return { .. } | Term::Leave(_) | Term::Deopt(_) => Vec::new(),
            Term::Jump(e) => vec![e],
            Term::Branch { then, else_, .. } => vec![then, else_],
            Term::Bridge { next, target, .. } => next.iter_mut().chain(target.iter_mut()).collect(),
        }
    }
}

impl Graph {
    /// The layout of shape `s` ([`Graph::layouts`]).
    pub(crate) fn layout_of(&self, s: u32) -> Option<u32> {
        self.layouts.iter().find(|c| c.0 == s).map(|c| c.1)
    }

    /// The distinct layouts of shape set `set`, if all are known.
    pub(crate) fn set_layouts(&self, set: u32) -> Option<Vec<u32>> {
        let mut out: Vec<u32> = Vec::new();
        for c in &self.shape_sets[set as usize] {
            let l = self.layout_of(c.0)?;
            if !out.contains(&l) {
                out.push(l);
            }
        }
        out.sort_unstable();
        Some(out)
    }

    /// Adds a shape set (see [`Graph::shape_sets`]).
    pub(crate) fn add_shape_set(&mut self, cases: Vec<(u32, u64)>) -> u32 {
        if let Some(i) = self.shape_sets.iter().position(|s| *s == cases) {
            return i as u32;
        }
        self.shape_sets.push(cases);
        (self.shape_sets.len() - 1) as u32
    }

    /// The predecessors of each block, with each edge's index among the
    /// predecessor's edges.
    pub(crate) fn preds(&self) -> Vec<Vec<(BlockId, usize)>> {
        let mut p = vec![Vec::new(); self.blocks.len()];
        for (bi, b) in self.blocks.iter().enumerate() {
            for (ei, e) in b.term.edges().iter().enumerate() {
                p[e.to.index()].push((BlockId(bi as u32), ei));
            }
        }
        p
    }

    /// Replaces every use of a value (operands, branch conditions, edge
    /// arguments, frame-state values) by `f(value)`.
    pub(crate) fn substitute(&mut self, f: &dyn Fn(ValueId) -> ValueId) {
        for d in self.insts.iter_mut() {
            for a in d.args.iter_mut() {
                *a = f(*a);
            }
        }
        for b in self.blocks.iter_mut() {
            if let Term::Branch { cond, .. } = &mut b.term {
                *cond = f(*cond);
            }
            for e in b.term.edges_mut() {
                for a in e.args.iter_mut() {
                    *a = f(*a);
                }
            }
        }
        for l in self.loops.iter_mut() {
            for (_, v) in l.state_regs.iter_mut() {
                *v = f(*v);
            }
        }
        for s in self.states.iter_mut() {
            if let Some(a) = s.acc.as_mut() {
                *a = f(*a);
            }
            for (_, v) in s.regs.iter_mut() {
                *v = f(*v);
            }
            for fr in s.inlined.iter_mut() {
                for v in fr.values_mut() {
                    *v = f(*v);
                }
            }
            for o in s.sunk.iter_mut() {
                for v in o.values_mut() {
                    *v = f(*v);
                }
            }
        }
    }
}
