//! WebAssembly types ([§2.3](https://webassembly.github.io/spec/core/syntax/types.html)).

use std::fmt;

/// A value type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ValType {
    /// `i32`
    I32,
    /// `i64`
    I64,
    /// `f32`
    F32,
    /// `f64`
    F64,
    /// `v128`
    V128,
    /// `funcref`
    FuncRef,
    /// `externref`
    ExternRef,
    /// `exnref` (exception handling)
    ExnRef,
}

impl ValType {
    /// Decodes a value type byte.
    pub fn from_byte(b: u8) -> Option<ValType> {
        Some(match b {
            0x7F => ValType::I32,
            0x7E => ValType::I64,
            0x7D => ValType::F32,
            0x7C => ValType::F64,
            0x7B => ValType::V128,
            0x70 => ValType::FuncRef,
            0x6F => ValType::ExternRef,
            0x69 => ValType::ExnRef,
            _ => return None,
        })
    }

    /// Number of 64-bit slots a value of this type occupies.
    pub fn slots(self) -> u32 {
        if self == ValType::V128 { 2 } else { 1 }
    }

    /// Whether this is a reference type.
    pub fn is_ref(self) -> bool {
        matches!(
            self,
            ValType::FuncRef | ValType::ExternRef | ValType::ExnRef
        )
    }

    /// Whether this is a number type.
    pub fn is_num(self) -> bool {
        matches!(
            self,
            ValType::I32 | ValType::I64 | ValType::F32 | ValType::F64
        )
    }

    /// The type's name in the text format.
    pub fn name(self) -> &'static str {
        match self {
            ValType::I32 => "i32",
            ValType::I64 => "i64",
            ValType::F32 => "f32",
            ValType::F64 => "f64",
            ValType::V128 => "v128",
            ValType::FuncRef => "funcref",
            ValType::ExternRef => "externref",
            ValType::ExnRef => "exnref",
        }
    }
}

impl fmt::Display for ValType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A function type.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct FuncType {
    /// Parameter types.
    pub params: Box<[ValType]>,
    /// Result types.
    pub results: Box<[ValType]>,
}

impl FuncType {
    /// Slots taken by the parameters.
    pub fn param_slots(&self) -> u32 {
        self.params.iter().map(|t| t.slots()).sum()
    }

    /// Slots taken by the results.
    pub fn result_slots(&self) -> u32 {
        self.results.iter().map(|t| t.slots()).sum()
    }

    /// Whether any parameter or result is a reference or `v128`.
    pub fn has_ref_or_v128(&self) -> bool {
        self.params
            .iter()
            .chain(self.results.iter())
            .any(|t| t.is_ref() || *t == ValType::V128)
    }
}

impl fmt::Display for FuncType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[")?;
        for (i, t) in self.params.iter().enumerate() {
            if i > 0 {
                f.write_str(" ")?;
            }
            f.write_str(t.name())?;
        }
        f.write_str("] -> [")?;
        for (i, t) in self.results.iter().enumerate() {
            if i > 0 {
                f.write_str(" ")?;
            }
            f.write_str(t.name())?;
        }
        f.write_str("]")
    }
}

/// Size limits of a table or memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Limits {
    /// Minimum.
    pub min: u64,
    /// Maximum.
    pub max: Option<u64>,
    /// Shared memory (threads proposal; rejected by the validator).
    pub shared: bool,
    /// The address type is `i64` (memory64: 64-bit memories and tables,
    /// indexed with `i64` values).
    pub is64: bool,
}

impl Limits {
    /// The value type of addresses (indices) of a memory or table with
    /// these limits.
    pub fn addr_type(&self) -> ValType {
        if self.is64 {
            ValType::I64
        } else {
            ValType::I32
        }
    }
}

/// A table type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TableType {
    /// Element (reference) type.
    pub elem: ValType,
    /// Limits (in elements).
    pub limits: Limits,
}

/// A memory type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MemType {
    /// Limits (in 64 KiB pages).
    pub limits: Limits,
}

/// A global type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GlobalType {
    /// Value type.
    pub ty: ValType,
    /// Mutable.
    pub mutable: bool,
}

/// Bytes per memory page.
pub const PAGE_SIZE: usize = 65536;
/// Largest memory size (pages) the validator accepts.
pub const MAX_PAGES: u64 = 65536;
/// Largest size (pages) of a 64-bit memory the validator accepts.
pub const MAX_PAGES64: u64 = 1 << 48;
/// Largest memory this implementation allocates (pages; 1 GiB).
pub const RUNTIME_MAX_PAGES: u64 = 16384;
/// Largest table this implementation allocates (elements).
pub const RUNTIME_MAX_TABLE: u64 = 10_000_000;
