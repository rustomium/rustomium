//! Types and representations of JSIR values (design-jsir.md §3.4, §3.5).
//!
//! A [`Type`] is a proven fact about a value: a set of the kinds below,
//! joined by union. It never comes from feedback; speculation inserts a
//! check whose result has the narrower type. A [`Rep`] says how the value
//! is held in machine code.

use cranelift_codegen::ir::{Type as ClifType, types};

/// A set of value kinds (16 bits).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(crate) struct Type(pub(crate) u16);

// The whole lattice of design-jsir.md §3.4: stage (a) proves few of these
// kinds (its speculation is opt1's); the facts pass of stage (b) uses them.
#[allow(dead_code)]
impl Type {
    pub(crate) const BOT: Type = Type(0);
    /// A Number that is an int32 and not -0.
    pub(crate) const INT32: Type = Type(1);
    /// Any other Number.
    pub(crate) const DOUBLE: Type = Type(1 << 1);
    pub(crate) const BOOL: Type = Type(1 << 2);
    pub(crate) const UNDEFINED: Type = Type(1 << 3);
    pub(crate) const NULL: Type = Type(1 << 4);
    /// The `empty` word.
    pub(crate) const HOLE: Type = Type(1 << 5);
    pub(crate) const STRING: Type = Type(1 << 6);
    pub(crate) const SYMBOL: Type = Type(1 << 7);
    pub(crate) const BIGINT: Type = Type(1 << 8);
    pub(crate) const FUNCTION: Type = Type(1 << 9);
    pub(crate) const ARRAY: Type = Type(1 << 10);
    pub(crate) const TYPED_ARRAY: Type = Type(1 << 11);
    pub(crate) const OTHER_OBJECT: Type = Type(1 << 12);

    pub(crate) const NUMBER: Type = Type(Self::INT32.0 | Self::DOUBLE.0);
    pub(crate) const OBJECT: Type =
        Type(Self::FUNCTION.0 | Self::ARRAY.0 | Self::TYPED_ARRAY.0 | Self::OTHER_OBJECT.0);
    pub(crate) const ANY: Type = Type((1 << 13) - 1);
    /// Not a Number (opt1's `NonNum`).
    pub(crate) const NON_NUMBER: Type = Type(Self::ANY.0 & !Self::NUMBER.0);

    pub(crate) fn join(self, o: Type) -> Type {
        Type(self.0 | o.0)
    }

    pub(crate) fn meet(self, o: Type) -> Type {
        Type(self.0 & o.0)
    }

    pub(crate) fn is_subset(self, o: Type) -> bool {
        self.0 & !o.0 == 0
    }

    /// The type of opt1's abstract type `t` (see `super::analysis::Ty`).
    pub(crate) fn from_opt(t: super::analysis::Ty) -> Type {
        use super::analysis::Ty;
        match t {
            Ty::Bot => Type::BOT,
            Ty::I32 => Type::INT32,
            Ty::F64 => Type::NUMBER,
            Ty::Bool => Type::BOOL,
            Ty::NonNum => Type::NON_NUMBER,
            Ty::Any => Type::ANY,
        }
    }
}

impl std::fmt::Debug for Type {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const NAMES: [(Type, &str); 6] = [
            (Type::ANY, "Any"),
            (Type::NON_NUMBER, "NonNum"),
            (Type::NUMBER, "Number"),
            (Type::OBJECT, "Object"),
            (Type::BOT, "Bot"),
            (Type::INT32, "Int32"),
        ];
        if let Some((_, n)) = NAMES.iter().find(|(t, _)| t == self) {
            return f.write_str(n);
        }
        const BITS: [&str; 13] = [
            "Int32",
            "Double",
            "Bool",
            "Undefined",
            "Null",
            "Hole",
            "String",
            "Symbol",
            "BigInt",
            "Function",
            "Array",
            "TypedArray",
            "OtherObject",
        ];
        let mut first = true;
        for (i, n) in BITS.iter().enumerate() {
            if self.0 & (1 << i) != 0 {
                if !first {
                    f.write_str("|")?;
                }
                f.write_str(n)?;
                first = false;
            }
        }
        Ok(())
    }
}

/// How a value is held (design-jsir.md §3.5; `CellPtr` arrives with
/// first-class field operations in stage (b)).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Rep {
    /// A `RawValue` word (`i64`).
    Tagged,
    /// An unboxed int32 (`i32`).
    Int32,
    /// An unboxed double (`f64`).
    Float64,
    /// 0 / 1 (`i8`).
    Bool,
    /// A raw machine word that is not a JavaScript value (`i64`): a typed
    /// array's data address ([`super::graph::Op::TypedView`]). Never boxed,
    /// never in a frame state or a block parameter, not a GC root.
    Word,
}

impl Rep {
    /// The Cranelift type of a value of this representation.
    pub(crate) fn clif(self) -> ClifType {
        match self {
            Rep::Tagged => types::I64,
            Rep::Int32 => types::I32,
            Rep::Float64 => types::F64,
            Rep::Bool => types::I8,
            Rep::Word => types::I64,
        }
    }

    /// The short name used by the text format.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Rep::Tagged => "t",
            Rep::Int32 => "i",
            Rep::Float64 => "f",
            Rep::Bool => "b",
            Rep::Word => "w",
        }
    }
}
