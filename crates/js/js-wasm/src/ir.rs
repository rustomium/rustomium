//! The internal code of validated functions, run by the interpreter
//! ([`crate::interp`]) and translated by the compiled tier.
//!
//! The validator ([`crate::validate`]) turns each function body into a
//! flat list of [`Op`]s over the 64-bit *slots* of a frame: parameters
//! first, then the other locals, then the operand stack. Every operand
//! stack position has a fixed slot (its height), so stack instructions
//! become slot-to-slot operations and control flow becomes jumps to op
//! indices. A `v128` takes two consecutive slots (low half first).
//!
//! Calls place the arguments at consecutive slots and pass their position
//! (`base`): the callee's frame starts there, so arguments become its
//! parameters in place and its results come back at the same position.
//! A function returns its results in slots `0..` of its frame.

use crate::types::{RefType, ValType};

macro_rules! define_ops {
    ($enum:ident, $( $name:ident = $code:literal : $ty:ident -> $rty:ident ),* $(,)?) => {
        /// Numeric operators (named after their instructions).
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[repr(u8)]
        #[allow(missing_docs)]
        pub enum $enum {
            $($name),*
        }

        impl $enum {
            /// The operator of an opcode (`0xFCnn` for `0xFC`-prefixed
            /// instructions).
            pub fn from_code(code: u32) -> Option<$enum> {
                match code {
                    $($code => Some($enum::$name),)*
                    _ => None,
                }
            }

            /// Operand type and result type.
            pub fn types(self) -> (ValType, ValType) {
                match self {
                    $($enum::$name => (ValType::$ty, ValType::$rty)),*
                }
            }

            /// Every operator.
            pub const ALL: &'static [$enum] = &[$($enum::$name),*];
        }
    };
}

define_ops!(
    UnOp,
    I32Eqz = 0x45: I32 -> I32,
    I64Eqz = 0x50: I64 -> I32,
    I32Clz = 0x67: I32 -> I32,
    I32Ctz = 0x68: I32 -> I32,
    I32Popcnt = 0x69: I32 -> I32,
    I64Clz = 0x79: I64 -> I64,
    I64Ctz = 0x7A: I64 -> I64,
    I64Popcnt = 0x7B: I64 -> I64,
    F32Abs = 0x8B: F32 -> F32,
    F32Neg = 0x8C: F32 -> F32,
    F32Ceil = 0x8D: F32 -> F32,
    F32Floor = 0x8E: F32 -> F32,
    F32Trunc = 0x8F: F32 -> F32,
    F32Nearest = 0x90: F32 -> F32,
    F32Sqrt = 0x91: F32 -> F32,
    F64Abs = 0x99: F64 -> F64,
    F64Neg = 0x9A: F64 -> F64,
    F64Ceil = 0x9B: F64 -> F64,
    F64Floor = 0x9C: F64 -> F64,
    F64Trunc = 0x9D: F64 -> F64,
    F64Nearest = 0x9E: F64 -> F64,
    F64Sqrt = 0x9F: F64 -> F64,
    I32WrapI64 = 0xA7: I64 -> I32,
    I32TruncF32S = 0xA8: F32 -> I32,
    I32TruncF32U = 0xA9: F32 -> I32,
    I32TruncF64S = 0xAA: F64 -> I32,
    I32TruncF64U = 0xAB: F64 -> I32,
    I64ExtendI32S = 0xAC: I32 -> I64,
    I64ExtendI32U = 0xAD: I32 -> I64,
    I64TruncF32S = 0xAE: F32 -> I64,
    I64TruncF32U = 0xAF: F32 -> I64,
    I64TruncF64S = 0xB0: F64 -> I64,
    I64TruncF64U = 0xB1: F64 -> I64,
    F32ConvertI32S = 0xB2: I32 -> F32,
    F32ConvertI32U = 0xB3: I32 -> F32,
    F32ConvertI64S = 0xB4: I64 -> F32,
    F32ConvertI64U = 0xB5: I64 -> F32,
    F32DemoteF64 = 0xB6: F64 -> F32,
    F64ConvertI32S = 0xB7: I32 -> F64,
    F64ConvertI32U = 0xB8: I32 -> F64,
    F64ConvertI64S = 0xB9: I64 -> F64,
    F64ConvertI64U = 0xBA: I64 -> F64,
    F64PromoteF32 = 0xBB: F32 -> F64,
    I32ReinterpretF32 = 0xBC: F32 -> I32,
    I64ReinterpretF64 = 0xBD: F64 -> I64,
    F32ReinterpretI32 = 0xBE: I32 -> F32,
    F64ReinterpretI64 = 0xBF: I64 -> F64,
    I32Extend8S = 0xC0: I32 -> I32,
    I32Extend16S = 0xC1: I32 -> I32,
    I64Extend8S = 0xC2: I64 -> I64,
    I64Extend16S = 0xC3: I64 -> I64,
    I64Extend32S = 0xC4: I64 -> I64,
    I32TruncSatF32S = 0xFC00: F32 -> I32,
    I32TruncSatF32U = 0xFC01: F32 -> I32,
    I32TruncSatF64S = 0xFC02: F64 -> I32,
    I32TruncSatF64U = 0xFC03: F64 -> I32,
    I64TruncSatF32S = 0xFC04: F32 -> I64,
    I64TruncSatF32U = 0xFC05: F32 -> I64,
    I64TruncSatF64S = 0xFC06: F64 -> I64,
    I64TruncSatF64U = 0xFC07: F64 -> I64,
);

define_ops!(
    BinOp,
    I32Eq = 0x46: I32 -> I32,
    I32Ne = 0x47: I32 -> I32,
    I32LtS = 0x48: I32 -> I32,
    I32LtU = 0x49: I32 -> I32,
    I32GtS = 0x4A: I32 -> I32,
    I32GtU = 0x4B: I32 -> I32,
    I32LeS = 0x4C: I32 -> I32,
    I32LeU = 0x4D: I32 -> I32,
    I32GeS = 0x4E: I32 -> I32,
    I32GeU = 0x4F: I32 -> I32,
    I64Eq = 0x51: I64 -> I32,
    I64Ne = 0x52: I64 -> I32,
    I64LtS = 0x53: I64 -> I32,
    I64LtU = 0x54: I64 -> I32,
    I64GtS = 0x55: I64 -> I32,
    I64GtU = 0x56: I64 -> I32,
    I64LeS = 0x57: I64 -> I32,
    I64LeU = 0x58: I64 -> I32,
    I64GeS = 0x59: I64 -> I32,
    I64GeU = 0x5A: I64 -> I32,
    F32Eq = 0x5B: F32 -> I32,
    F32Ne = 0x5C: F32 -> I32,
    F32Lt = 0x5D: F32 -> I32,
    F32Gt = 0x5E: F32 -> I32,
    F32Le = 0x5F: F32 -> I32,
    F32Ge = 0x60: F32 -> I32,
    F64Eq = 0x61: F64 -> I32,
    F64Ne = 0x62: F64 -> I32,
    F64Lt = 0x63: F64 -> I32,
    F64Gt = 0x64: F64 -> I32,
    F64Le = 0x65: F64 -> I32,
    F64Ge = 0x66: F64 -> I32,
    I32Add = 0x6A: I32 -> I32,
    I32Sub = 0x6B: I32 -> I32,
    I32Mul = 0x6C: I32 -> I32,
    I32DivS = 0x6D: I32 -> I32,
    I32DivU = 0x6E: I32 -> I32,
    I32RemS = 0x6F: I32 -> I32,
    I32RemU = 0x70: I32 -> I32,
    I32And = 0x71: I32 -> I32,
    I32Or = 0x72: I32 -> I32,
    I32Xor = 0x73: I32 -> I32,
    I32Shl = 0x74: I32 -> I32,
    I32ShrS = 0x75: I32 -> I32,
    I32ShrU = 0x76: I32 -> I32,
    I32Rotl = 0x77: I32 -> I32,
    I32Rotr = 0x78: I32 -> I32,
    I64Add = 0x7C: I64 -> I64,
    I64Sub = 0x7D: I64 -> I64,
    I64Mul = 0x7E: I64 -> I64,
    I64DivS = 0x7F: I64 -> I64,
    I64DivU = 0x80: I64 -> I64,
    I64RemS = 0x81: I64 -> I64,
    I64RemU = 0x82: I64 -> I64,
    I64And = 0x83: I64 -> I64,
    I64Or = 0x84: I64 -> I64,
    I64Xor = 0x85: I64 -> I64,
    I64Shl = 0x86: I64 -> I64,
    I64ShrS = 0x87: I64 -> I64,
    I64ShrU = 0x88: I64 -> I64,
    I64Rotl = 0x89: I64 -> I64,
    I64Rotr = 0x8A: I64 -> I64,
    F32Add = 0x92: F32 -> F32,
    F32Sub = 0x93: F32 -> F32,
    F32Mul = 0x94: F32 -> F32,
    F32Div = 0x95: F32 -> F32,
    F32Min = 0x96: F32 -> F32,
    F32Max = 0x97: F32 -> F32,
    F32Copysign = 0x98: F32 -> F32,
    F64Add = 0xA0: F64 -> F64,
    F64Sub = 0xA1: F64 -> F64,
    F64Mul = 0xA2: F64 -> F64,
    F64Div = 0xA3: F64 -> F64,
    F64Min = 0xA4: F64 -> F64,
    F64Max = 0xA5: F64 -> F64,
    F64Copysign = 0xA6: F64 -> F64,
);

/// Memory loads (`0x28..=0x35`; `V128` for `v128.load`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
#[allow(missing_docs)]
pub enum LoadKind {
    I32,
    I64,
    F32,
    F64,
    I32S8,
    I32U8,
    I32S16,
    I32U16,
    I64S8,
    I64U8,
    I64S16,
    I64U16,
    I64S32,
    I64U32,
    V128,
}

impl LoadKind {
    /// Bytes accessed.
    pub fn size(self) -> u32 {
        match self {
            LoadKind::I32S8 | LoadKind::I32U8 | LoadKind::I64S8 | LoadKind::I64U8 => 1,
            LoadKind::I32S16 | LoadKind::I32U16 | LoadKind::I64S16 | LoadKind::I64U16 => 2,
            LoadKind::I32 | LoadKind::F32 | LoadKind::I64S32 | LoadKind::I64U32 => 4,
            LoadKind::I64 | LoadKind::F64 => 8,
            LoadKind::V128 => 16,
        }
    }

    /// Result type.
    pub fn ty(self) -> ValType {
        match self {
            LoadKind::I32
            | LoadKind::I32S8
            | LoadKind::I32U8
            | LoadKind::I32S16
            | LoadKind::I32U16 => ValType::I32,
            LoadKind::F32 => ValType::F32,
            LoadKind::F64 => ValType::F64,
            LoadKind::V128 => ValType::V128,
            _ => ValType::I64,
        }
    }

    /// The load of opcode `op` (`0x28..=0x35`).
    pub fn from_code(op: u8) -> Option<LoadKind> {
        Some(match op {
            0x28 => LoadKind::I32,
            0x29 => LoadKind::I64,
            0x2A => LoadKind::F32,
            0x2B => LoadKind::F64,
            0x2C => LoadKind::I32S8,
            0x2D => LoadKind::I32U8,
            0x2E => LoadKind::I32S16,
            0x2F => LoadKind::I32U16,
            0x30 => LoadKind::I64S8,
            0x31 => LoadKind::I64U8,
            0x32 => LoadKind::I64S16,
            0x33 => LoadKind::I64U16,
            0x34 => LoadKind::I64S32,
            0x35 => LoadKind::I64U32,
            _ => return None,
        })
    }
}

/// Memory stores (`0x36..=0x3E`; `V128` for `v128.store`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
#[allow(missing_docs)]
pub enum StoreKind {
    I32,
    I64,
    F32,
    F64,
    I32As8,
    I32As16,
    I64As8,
    I64As16,
    I64As32,
    V128,
}

impl StoreKind {
    /// Bytes accessed.
    pub fn size(self) -> u32 {
        match self {
            StoreKind::I32As8 | StoreKind::I64As8 => 1,
            StoreKind::I32As16 | StoreKind::I64As16 => 2,
            StoreKind::I32 | StoreKind::F32 | StoreKind::I64As32 => 4,
            StoreKind::I64 | StoreKind::F64 => 8,
            StoreKind::V128 => 16,
        }
    }

    /// Operand type.
    pub fn ty(self) -> ValType {
        match self {
            StoreKind::I32 | StoreKind::I32As8 | StoreKind::I32As16 => ValType::I32,
            StoreKind::F32 => ValType::F32,
            StoreKind::F64 => ValType::F64,
            StoreKind::V128 => ValType::V128,
            _ => ValType::I64,
        }
    }

    /// The store of opcode `op` (`0x36..=0x3E`).
    pub fn from_code(op: u8) -> Option<StoreKind> {
        Some(match op {
            0x36 => StoreKind::I32,
            0x37 => StoreKind::I64,
            0x38 => StoreKind::F32,
            0x39 => StoreKind::F64,
            0x3A => StoreKind::I32As8,
            0x3B => StoreKind::I32As16,
            0x3C => StoreKind::I64As8,
            0x3D => StoreKind::I64As16,
            0x3E => StoreKind::I64As32,
            _ => return None,
        })
    }
}

/// One instruction of the internal code. Slot operands are relative to the
/// frame; `d` is the destination slot, `a`, `b`, `c` source slots. Type
/// operands (`ty`, `dt`, `st`) are module type indices.
#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(missing_docs)]
pub enum Op {
    /// Traps (`unreachable`).
    Unreachable,
    /// Jumps to op `to`.
    Br { to: u32 },
    /// Jumps if the i32 in slot `c` is not zero.
    BrIf { c: u32, to: u32 },
    /// Jumps if the i32 in slot `c` is zero.
    BrIfNot { c: u32, to: u32 },
    /// Jumps to entry `i` of jump table `tab` (the last entry is the
    /// default).
    BrTable { i: u32, tab: u32 },
    /// Returns (the results are in slots `0..`).
    Return,
    /// Calls function `f` with its frame at `base`; `refs` is the
    /// reference map of the caller's live reference slots (0: none).
    Call { f: u32, base: u32, refs: u32 },
    /// Throws an exception of tag `tag` with its payload at `base..`.
    Throw { tag: u32, base: u32 },
    /// Throws the exception of the `exnref` in slot `a` (traps if null).
    ThrowRef { a: u32 },
    /// Tail call (`return_call`) of function `f` with its arguments at
    /// `base`: the callee replaces the frame and its results are returned.
    ReturnCall { f: u32, base: u32 },
    /// Tail call through a table (`return_call_indirect`): call site
    /// `site`, element index in slot `i`, arguments at `base`.
    ReturnCallIndirect { site: u32, i: u32, base: u32 },
    /// Calls through a table: call site `site` (see
    /// [`FuncCode::indirect`]), element index in slot `i`.
    CallIndirect { site: u32, i: u32, base: u32 },
    /// Copies a value of type `t`.
    Copy { d: u32, s: u32, t: ValType },
    /// A constant (`hi` only for 64-bit types).
    Const {
        d: u32,
        lo: u32,
        hi: u32,
        t: ValType,
    },
    /// A `v128` constant ([`FuncCode::v128`]).
    ConstV128 { d: u32, idx: u32 },
    /// `select`: `d = c != 0 ? a : b`.
    Select {
        d: u32,
        a: u32,
        b: u32,
        c: u32,
        t: ValType,
    },
    /// `global.get`
    GlobalGet { d: u32, g: u32, t: ValType },
    /// `global.set`
    GlobalSet { s: u32, g: u32, t: ValType },
    /// A load from address slot `a` plus `off` in memory `m`.
    Load {
        k: LoadKind,
        d: u32,
        a: u32,
        off: u32,
        m: u32,
    },
    /// A store of slot `v` to address slot `a` plus `off` in memory `m`.
    Store {
        k: StoreKind,
        a: u32,
        v: u32,
        off: u32,
        m: u32,
    },
    /// A load from a 64-bit memory: the address in slot `a` is an `i64`
    /// (`off` is the static offset, at most `u32::MAX`, see
    /// [`crate::validate`]).
    Load64 {
        k: LoadKind,
        d: u32,
        a: u32,
        off: u32,
        m: u32,
    },
    /// A store to a 64-bit memory (see [`Op::Load64`]).
    Store64 {
        k: StoreKind,
        a: u32,
        v: u32,
        off: u32,
        m: u32,
    },
    /// `memory.size` (an `i64` for 64-bit memories: the address type of a
    /// memory is in its type, [`crate::decode::Module::mems`]; this holds
    /// for the other memory and table instructions too).
    MemorySize { d: u32, m: u32 },
    /// `memory.grow` (delta in slot `n`).
    MemoryGrow { d: u32, n: u32, m: u32 },
    /// `memory.fill`: destination, value, length at `base..base + 3`.
    MemoryFill { base: u32, m: u32 },
    /// `memory.copy dm sm`: destination, source, length at `base..base + 3`.
    MemoryCopy { base: u32, dm: u32, sm: u32 },
    /// `memory.init seg`: destination, source, length at `base..`.
    MemoryInit { seg: u32, base: u32, m: u32 },
    /// `data.drop`
    DataDrop { seg: u32 },
    /// `table.get`
    TableGet { d: u32, tab: u32, i: u32 },
    /// `table.set`
    TableSet { tab: u32, i: u32, v: u32 },
    /// `table.size`
    TableSize { d: u32, tab: u32 },
    /// `table.grow`: initial value in `v`, delta in `n`.
    TableGrow { d: u32, tab: u32, v: u32, n: u32 },
    /// `table.fill`: index, value, length at `base..base + 3`.
    TableFill { tab: u32, base: u32 },
    /// `table.copy dt st`: destination, source, length at `base..`.
    TableCopy { dt: u32, st: u32, base: u32 },
    /// `table.init tab seg`: destination, source, length at `base..`.
    TableInit { tab: u32, seg: u32, base: u32 },
    /// `elem.drop`
    ElemDrop { seg: u32 },
    /// `ref.null`
    RefNull { d: u32 },
    /// `ref.is_null`
    RefIsNull { d: u32, a: u32 },
    /// `ref.func f`
    RefFunc { d: u32, f: u32 },
    /// A unary numeric operator.
    Un { op: UnOp, d: u32, a: u32 },
    /// A binary numeric operator.
    Bin { op: BinOp, d: u32, a: u32, b: u32 },
    /// A SIMD instruction ([`crate::simd`]); `imm` indexes
    /// [`FuncCode::simd`].
    Simd { op: u16, d: u32, a: u32, imm: u32 },
    /// `call_ref`: calls the function reference in slot `a` (traps if
    /// null) with its frame at `base` (see [`Op::Call`]).
    CallRef { a: u32, base: u32, refs: u32 },
    /// `return_call_ref`: a tail call of the function reference in `a`.
    ReturnCallRef { a: u32, base: u32 },
    /// `ref.as_non_null`: copies `a` to `d`, trapping if it is null.
    RefAsNonNull { d: u32, a: u32 },
    /// Jumps if the reference in slot `a` is null.
    BrOnNull { a: u32, to: u32 },
    /// Jumps if the reference in slot `a` is not null.
    BrOnNonNull { a: u32, to: u32 },
    /// Jumps if whether the reference in slot `a` matches type `cast`
    /// ([`FuncCode::casts`]) is `on` (`br_on_cast`, `br_on_cast_fail`).
    BrOnCast {
        a: u32,
        cast: u32,
        to: u32,
        on: bool,
    },
    /// `ref.test`: whether `a` matches type `cast`.
    RefTest { d: u32, a: u32, cast: u32 },
    /// `ref.cast`: copies `a` to `d`, trapping if it does not match type
    /// `cast`.
    RefCast { d: u32, a: u32, cast: u32 },
    /// `ref.eq`
    RefEq { d: u32, a: u32, b: u32 },
    /// `ref.i31`
    RefI31 { d: u32, a: u32 },
    /// `i31.get_s` / `i31.get_u`
    I31Get { d: u32, a: u32, signed: bool },
    /// `struct.new ty` with the field values at `base..`.
    StructNew { d: u32, ty: u32, base: u32 },
    /// `struct.new_default ty`
    StructNewDefault { d: u32, ty: u32 },
    /// `struct.get{_s,_u} ty field` of the struct in `a`.
    StructGet {
        d: u32,
        a: u32,
        ty: u32,
        field: u32,
        ext: Ext,
    },
    /// `struct.set ty field`: the struct in `a`, the value in `v`.
    StructSet { a: u32, v: u32, ty: u32, field: u32 },
    /// `array.new ty`: value and length at `base..`.
    ArrayNew { d: u32, ty: u32, base: u32 },
    /// `array.new_default ty`: length in `n`.
    ArrayNewDefault { d: u32, ty: u32, n: u32 },
    /// `array.new_fixed ty n`: the values at `base..`.
    ArrayNewFixed { d: u32, ty: u32, base: u32, n: u32 },
    /// `array.new_data ty seg`: offset and length at `base..`.
    ArrayNewData {
        d: u32,
        ty: u32,
        seg: u32,
        base: u32,
    },
    /// `array.new_elem ty seg`: offset and length at `base..`.
    ArrayNewElem {
        d: u32,
        ty: u32,
        seg: u32,
        base: u32,
    },
    /// `array.get{_s,_u} ty`: the array in `a`, the index in `i`.
    ArrayGet {
        d: u32,
        a: u32,
        i: u32,
        ty: u32,
        ext: Ext,
    },
    /// `array.set ty`: array, index and value at `base..`.
    ArraySet { ty: u32, base: u32 },
    /// `array.len`
    ArrayLen { d: u32, a: u32 },
    /// `array.fill ty`: array, offset, value and length at `base..`.
    ArrayFill { ty: u32, base: u32 },
    /// `array.copy dt st`: destination array and offset, source array and
    /// offset, length at `base..`.
    ArrayCopy { dt: u32, st: u32, base: u32 },
    /// `array.init_data ty seg`: array, destination offset, source offset
    /// and length at `base..`.
    ArrayInitData { ty: u32, seg: u32, base: u32 },
    /// `array.init_elem ty seg` (operands as [`Op::ArrayInitData`]).
    ArrayInitElem { ty: u32, seg: u32, base: u32 },
}

/// How a packed field or element is read (`struct.get`, `array.get`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Ext {
    /// Not packed.
    No,
    /// Sign-extended (`_s`).
    S,
    /// Zero-extended (`_u`).
    U,
}

impl Op {
    /// The single destination slot of ops that write exactly one value
    /// (for the validator's peephole that stores into locals directly).
    pub(crate) fn dst_mut(&mut self) -> Option<&mut u32> {
        match self {
            Op::Const { d, .. }
            | Op::Select { d, .. }
            | Op::GlobalGet { d, .. }
            | Op::Load { d, .. }
            | Op::Load64 { d, .. }
            | Op::MemorySize { d, .. }
            | Op::MemoryGrow { d, .. }
            | Op::TableGet { d, .. }
            | Op::TableSize { d, .. }
            | Op::TableGrow { d, .. }
            | Op::RefNull { d }
            | Op::RefIsNull { d, .. }
            | Op::RefFunc { d, .. }
            | Op::Un { d, .. }
            | Op::Bin { d, .. }
            | Op::RefAsNonNull { d, .. }
            | Op::RefTest { d, .. }
            | Op::RefCast { d, .. }
            | Op::RefEq { d, .. }
            | Op::RefI31 { d, .. }
            | Op::I31Get { d, .. }
            | Op::StructNew { d, .. }
            | Op::StructNewDefault { d, .. }
            | Op::StructGet { d, .. }
            | Op::ArrayNew { d, .. }
            | Op::ArrayNewDefault { d, .. }
            | Op::ArrayNewFixed { d, .. }
            | Op::ArrayNewData { d, .. }
            | Op::ArrayNewElem { d, .. }
            | Op::ArrayGet { d, .. }
            | Op::ArrayLen { d, .. } => Some(d),
            _ => None,
        }
    }
}

/// A `call_indirect` site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndirectSite {
    /// Table index.
    pub table: u32,
    /// Expected type index.
    pub ty: u32,
    /// Reference map of the caller (see [`Op::Call`]).
    pub refs: u32,
    /// The table is 64-bit (the index is an `i64`).
    pub wide: bool,
}

/// The validated, compiled code of one function.
#[derive(Debug, Clone, Default)]
pub struct FuncCode {
    /// Type index.
    pub ty: u32,
    /// Instructions.
    pub ops: Vec<Op>,
    /// Jump tables of `BrTable` (op indices; last entry = default).
    pub tables: Vec<Box<[u32]>>,
    /// `call_indirect` sites.
    pub indirect: Vec<IndirectSite>,
    /// `v128` constants.
    pub v128: Vec<u128>,
    /// SIMD immediates (lane indices, shuffles, memory arguments).
    pub simd: Vec<crate::simd::SimdImm>,
    /// Reference maps: slots holding references while a call is made
    /// (entry 0 is empty).
    pub refmaps: Vec<Box<[u32]>>,
    /// Target types of casts (`ref.test`, `ref.cast`, `br_on_cast`), with
    /// module type indices.
    pub casts: Vec<RefType>,
    /// Types of the parameters and locals (in order).
    pub locals: Vec<ValType>,
    /// Slots of the parameters.
    pub param_slots: u32,
    /// Slots of the parameters and locals.
    pub local_slots: u32,
    /// Slots of the whole frame (locals and the deepest operand stack).
    pub frame_slots: u32,
    /// Whether the code uses reference values or tables of references.
    pub uses_refs: bool,
    /// Whether the code uses `v128` values.
    pub uses_simd: bool,
    /// Whether the code makes tail calls (`return_call*`).
    pub tail_calls: bool,
    /// Exception handlers (`try_table`, legacy `try`), in the order of
    /// their start: a handler encloses the handlers after it whose range
    /// lies within its own.
    pub handlers: Vec<Handler>,
}

/// An exception handler: exceptions thrown by ops `start..end` (calls:
/// by their callees) are matched against `catches` in order.
#[derive(Debug, Clone, PartialEq)]
pub struct Handler {
    /// First op covered.
    pub start: u32,
    /// Op after the last one covered.
    pub end: u32,
    /// The `catch` clauses.
    pub catches: Vec<Catch>,
    /// Legacy `delegate`: an exception no clause catches goes on to
    /// handler `d` and those enclosing it (`u32::MAX`: to the caller)
    /// instead of the next enclosing handler.
    pub delegate: Option<u32>,
}

/// A `catch` clause.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Catch {
    /// Tag index (`None`: any exception).
    pub tag: Option<u32>,
    /// Slot of the payload (of the label's values).
    pub dst: u32,
    /// Slot receiving the `exnref` (`catch_ref`; legacy catches: a slot
    /// of their own, for `rethrow`).
    pub exn: Option<u32>,
    /// Op to continue at ([`RETURN`]: return from the function, with the
    /// results in slots `0..`).
    pub to: u32,
}

/// [`Catch::to`] of a clause branching to the function's label.
pub const RETURN: u32 = u32::MAX;

impl FuncCode {
    /// The slot of each local (parameters first).
    pub fn local_offsets(&self) -> Vec<u32> {
        let mut off = 0;
        self.locals
            .iter()
            .map(|t| {
                let o = off;
                off += t.slots();
                o
            })
            .collect()
    }
}
