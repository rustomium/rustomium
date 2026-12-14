//! WebAssembly types ([§2.3](https://webassembly.github.io/spec/core/syntax/types.html)).

use std::fmt;

/// A type index or canonical type id in a [`HeapType`]: 24 bits, stored in
/// three bytes so that a [`ValType`] takes five bytes (it is part of the
/// interpreter's ops).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct TypeIdx([u8; 3]);

/// The largest type index or canonical id ([`TypeIdx`]).
pub const MAX_TYPE_IDX: u32 = 0xFF_FFFF;

impl TypeIdx {
    /// `i` (at most [`MAX_TYPE_IDX`]; larger values saturate).
    pub const fn new(i: u32) -> TypeIdx {
        let i = if i > MAX_TYPE_IDX { MAX_TYPE_IDX } else { i };
        TypeIdx([i as u8, (i >> 8) as u8, (i >> 16) as u8])
    }

    /// The index.
    pub const fn get(self) -> u32 {
        self.0[0] as u32 | (self.0[1] as u32) << 8 | (self.0[2] as u32) << 16
    }
}

impl fmt::Debug for TypeIdx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.get())
    }
}

/// A heap type ([§2.3.3](https://webassembly.github.io/gc/core/syntax/types.html#heap-types)):
/// abstract, or a concrete type.
///
/// `Concrete` holds a type index of the module in module types (the
/// decoded [`crate::decode::Module`], the validator), and a *canonical*
/// type id ([`crate::canon`]) in the types of runtime objects (function,
/// table, global and tag instances), which compare across modules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum HeapType {
    Func,
    NoFunc,
    Extern,
    NoExtern,
    Any,
    Eq,
    I31,
    Struct,
    Array,
    None,
    Exn,
    NoExn,
    /// A defined type (index or canonical id, see above).
    Concrete(TypeIdx),
    /// The bottom of every hierarchy: the type of a reference operand
    /// popped in unreachable code (validation only).
    Bot,
}

impl HeapType {
    /// `Concrete(i)`.
    pub const fn concrete(i: u32) -> HeapType {
        HeapType::Concrete(TypeIdx::new(i))
    }

    /// The type index (or id) of a concrete heap type.
    pub fn index(self) -> Option<u32> {
        match self {
            HeapType::Concrete(i) => Some(i.get()),
            _ => None,
        }
    }

    /// The abstract heap type of an encoding byte (`0x69..=0x74`).
    pub fn from_byte(b: u8) -> Option<HeapType> {
        Some(match b {
            0x70 => HeapType::Func,
            0x73 => HeapType::NoFunc,
            0x6F => HeapType::Extern,
            0x72 => HeapType::NoExtern,
            0x6E => HeapType::Any,
            0x6D => HeapType::Eq,
            0x6C => HeapType::I31,
            0x6B => HeapType::Struct,
            0x6A => HeapType::Array,
            0x71 => HeapType::None,
            0x69 => HeapType::Exn,
            0x74 => HeapType::NoExn,
            _ => return None,
        })
    }

    /// The name of an abstract heap type in the text format.
    pub fn name(self) -> &'static str {
        match self {
            HeapType::Func => "func",
            HeapType::NoFunc => "nofunc",
            HeapType::Extern => "extern",
            HeapType::NoExtern => "noextern",
            HeapType::Any => "any",
            HeapType::Eq => "eq",
            HeapType::I31 => "i31",
            HeapType::Struct => "struct",
            HeapType::Array => "array",
            HeapType::None => "none",
            HeapType::Exn => "exn",
            HeapType::NoExn => "noexn",
            HeapType::Concrete(_) => "concrete",
            HeapType::Bot => "bot",
        }
    }

    /// The bottom type of an abstract heap type's hierarchy (`None` for
    /// concrete types: their hierarchy depends on their definition).
    pub fn abstract_bottom(self) -> Option<HeapType> {
        Some(match self {
            HeapType::Func | HeapType::NoFunc => HeapType::NoFunc,
            HeapType::Extern | HeapType::NoExtern => HeapType::NoExtern,
            HeapType::Exn | HeapType::NoExn => HeapType::NoExn,
            HeapType::Concrete(_) | HeapType::Bot => return None,
            _ => HeapType::None,
        })
    }

    /// Whether this is the bottom type of its hierarchy.
    pub fn is_bottom(self) -> bool {
        matches!(
            self,
            HeapType::NoFunc | HeapType::NoExtern | HeapType::None | HeapType::NoExn
        )
    }
}

/// A reference type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RefType {
    /// Includes `null`.
    pub nullable: bool,
    /// The heap type.
    pub heap: HeapType,
}

impl RefType {
    /// `(ref null ht)`
    pub const fn null(heap: HeapType) -> RefType {
        RefType {
            nullable: true,
            heap,
        }
    }

    /// `(ref ht)`
    pub const fn non_null(heap: HeapType) -> RefType {
        RefType {
            nullable: false,
            heap,
        }
    }
}

/// A value type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
    /// A reference type.
    Ref(RefType),
}

#[allow(non_upper_case_globals)]
impl ValType {
    /// `funcref` (`(ref null func)`)
    pub const FuncRef: ValType = ValType::Ref(RefType::null(HeapType::Func));
    /// `externref`
    pub const ExternRef: ValType = ValType::Ref(RefType::null(HeapType::Extern));
    /// `exnref` (exception handling)
    pub const ExnRef: ValType = ValType::Ref(RefType::null(HeapType::Exn));
    /// `anyref`
    pub const AnyRef: ValType = ValType::Ref(RefType::null(HeapType::Any));

    /// Decodes a one-byte value type (numbers, vectors and the
    /// abbreviations of nullable abstract reference types).
    pub fn from_byte(b: u8) -> Option<ValType> {
        Some(match b {
            0x7F => ValType::I32,
            0x7E => ValType::I64,
            0x7D => ValType::F32,
            0x7C => ValType::F64,
            0x7B => ValType::V128,
            _ => ValType::Ref(RefType::null(HeapType::from_byte(b)?)),
        })
    }

    /// Number of 64-bit slots a value of this type occupies.
    pub fn slots(self) -> u32 {
        if self == ValType::V128 { 2 } else { 1 }
    }

    /// Whether this is a reference type.
    pub fn is_ref(self) -> bool {
        matches!(self, ValType::Ref(_))
    }

    /// The reference type, if this is one.
    pub fn as_ref(self) -> Option<RefType> {
        match self {
            ValType::Ref(r) => Some(r),
            _ => None,
        }
    }

    /// Whether this is a number type.
    pub fn is_num(self) -> bool {
        matches!(
            self,
            ValType::I32 | ValType::I64 | ValType::F32 | ValType::F64
        )
    }

    /// Whether locals of this type have a default value (all but
    /// non-nullable references).
    pub fn defaultable(self) -> bool {
        !matches!(
            self,
            ValType::Ref(RefType {
                nullable: false,
                ..
            })
        )
    }

    /// The type's name in the text format (abbreviations of the nullable
    /// abstract reference types; `ref` for others, see [`fmt::Display`]).
    pub fn name(self) -> &'static str {
        match self {
            ValType::I32 => "i32",
            ValType::I64 => "i64",
            ValType::F32 => "f32",
            ValType::F64 => "f64",
            ValType::V128 => "v128",
            ValType::Ref(RefType {
                nullable: true,
                heap,
            }) => match heap {
                HeapType::Func => "funcref",
                HeapType::NoFunc => "nullfuncref",
                HeapType::Extern => "externref",
                HeapType::NoExtern => "nullexternref",
                HeapType::Any => "anyref",
                HeapType::Eq => "eqref",
                HeapType::I31 => "i31ref",
                HeapType::Struct => "structref",
                HeapType::Array => "arrayref",
                HeapType::None => "nullref",
                HeapType::Exn => "exnref",
                HeapType::NoExn => "nullexnref",
                HeapType::Concrete(_) | HeapType::Bot => "ref",
            },
            ValType::Ref(_) => "ref",
        }
    }
}

impl fmt::Display for ValType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            ValType::Ref(r) if self.name() == "ref" => {
                f.write_str(if r.nullable { "(ref null " } else { "(ref " })?;
                match r.heap {
                    HeapType::Concrete(i) => write!(f, "{})", i.get()),
                    h => write!(f, "{})", h.name()),
                }
            }
            _ => f.write_str(self.name()),
        }
    }
}

/// A storage type of a struct field or array element: a value type or a
/// packed integer type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StorageType {
    /// A value type.
    Val(ValType),
    /// `i8`
    I8,
    /// `i16`
    I16,
}

impl StorageType {
    /// The type of values read and written (packed types: `i32`).
    pub fn unpacked(self) -> ValType {
        match self {
            StorageType::Val(t) => t,
            _ => ValType::I32,
        }
    }

    /// Whether this is a packed type.
    pub fn is_packed(self) -> bool {
        !matches!(self, StorageType::Val(_))
    }

    /// Slots a value takes in an object.
    pub fn slots(self) -> u32 {
        self.unpacked().slots()
    }
}

/// A struct field or array element type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FieldType {
    /// Storage type.
    pub storage: StorageType,
    /// Mutable.
    pub mutable: bool,
}

/// A composite type: a function, struct or array type.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CompositeType {
    /// A function type.
    Func(FuncType),
    /// A struct type (its fields).
    Struct(Box<[FieldType]>),
    /// An array type (its element type).
    Array(FieldType),
}

/// A subtype definition (`sub final? x* comptype`); a type defined
/// without `sub` is final with no supertype.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SubType {
    /// `final`: no type may declare it as its supertype.
    pub is_final: bool,
    /// The declared supertype (at most one).
    pub supertype: Option<u32>,
    /// The structure.
    pub composite: CompositeType,
}

impl SubType {
    /// The function type, if this is one.
    pub fn func(&self) -> Option<&FuncType> {
        match &self.composite {
            CompositeType::Func(f) => Some(f),
            _ => None,
        }
    }

    /// Every value type the definition mentions (with mutable access, to
    /// map type indices).
    pub fn for_each_type(&mut self, f: &mut dyn FnMut(&mut ValType)) {
        let field = |ft: &mut FieldType, f: &mut dyn FnMut(&mut ValType)| {
            if let StorageType::Val(t) = &mut ft.storage {
                f(t);
            }
        };
        match &mut self.composite {
            CompositeType::Func(ft) => {
                for t in ft.params.iter_mut().chain(ft.results.iter_mut()) {
                    f(t);
                }
            }
            CompositeType::Struct(fields) => {
                for ft in fields.iter_mut() {
                    field(ft, f);
                }
            }
            CompositeType::Array(ft) => field(ft, f),
        }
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
            write!(f, "{t}")?;
        }
        f.write_str("] -> [")?;
        for (i, t) in self.results.iter().enumerate() {
            if i > 0 {
                f.write_str(" ")?;
            }
            write!(f, "{t}")?;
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
