//! The binary format ([§5](https://webassembly.github.io/spec/core/binary/index.html)):
//! decoding a module into a [`Module`]. Function bodies are kept as bytes
//! here and decoded by the validator ([`crate::validate`]), which also
//! compiles them.

use crate::types::{
    CompositeType, FieldType, FuncType, GlobalType, HeapType, Limits, MemType, RefType,
    StorageType, SubType, TableType, ValType,
};

/// A decoding or validation error (`WebAssembly.CompileError`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileError {
    /// Message.
    pub message: String,
    /// Byte offset in the module.
    pub offset: usize,
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (at byte {})", self.message, self.offset)
    }
}

impl std::error::Error for CompileError {}

pub(crate) type Result<T> = std::result::Result<T, CompileError>;

pub(crate) fn err<T>(offset: usize, msg: impl Into<String>) -> Result<T> {
    Err(CompileError {
        message: msg.into(),
        offset,
    })
}

/// A byte reader with LEB128 decoding.
#[derive(Debug, Clone)]
pub(crate) struct Reader<'a> {
    pub(crate) data: &'a [u8],
    pub(crate) pos: usize,
    /// Offset of `data[0]` in the module (for messages).
    pub(crate) base: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(data: &'a [u8], base: usize) -> Self {
        Reader { data, pos: 0, base }
    }

    pub(crate) fn offset(&self) -> usize {
        self.base + self.pos
    }

    pub(crate) fn eof(&self) -> bool {
        self.pos >= self.data.len()
    }

    pub(crate) fn fail<T>(&self, msg: &str) -> Result<T> {
        err(self.offset(), msg)
    }

    pub(crate) fn u8(&mut self) -> Result<u8> {
        match self.data.get(self.pos) {
            Some(&b) => {
                self.pos += 1;
                Ok(b)
            }
            None => self.fail("unexpected end"),
        }
    }

    pub(crate) fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.data.len() - self.pos < n {
            return self.fail("unexpected end");
        }
        let s = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn leb_unsigned(&mut self, bits: u32) -> Result<u64> {
        let mut result: u64 = 0;
        let mut shift = 0u32;
        loop {
            let b = match self.data.get(self.pos) {
                Some(&b) => b,
                None => return self.fail("unexpected end"),
            };
            self.pos += 1;
            let low = u64::from(b & 0x7F);
            if shift + 7 > bits {
                // Last allowed byte: no continuation, unused bits zero.
                if b & 0x80 != 0 {
                    return self.fail("integer representation too long");
                }
                let used = bits - shift;
                if used < 7 && (low >> used) != 0 {
                    return self.fail("integer too large");
                }
                result |= low << shift;
                return Ok(result);
            }
            result |= low << shift;
            shift += 7;
            if b & 0x80 == 0 {
                return Ok(result);
            }
        }
    }

    fn leb_signed(&mut self, bits: u32) -> Result<i64> {
        let mut result: i64 = 0;
        let mut shift = 0u32;
        loop {
            let b = match self.data.get(self.pos) {
                Some(&b) => b,
                None => return self.fail("unexpected end"),
            };
            self.pos += 1;
            let low = i64::from(b & 0x7F);
            if shift + 7 >= bits {
                if b & 0x80 != 0 {
                    return self.fail("integer representation too long");
                }
                // The unused high bits of the last byte must be the sign
                // extension of the last used bit.
                let used = bits - shift; // 1..=7
                let mask_bits = 7 - used; // unused bits in this byte (excluding continuation)
                if mask_bits > 0 {
                    let unused = (b & 0x7F) >> used;
                    let sign = (b >> (used - 1)) & 1;
                    let expect = if sign == 1 { (1u8 << mask_bits) - 1 } else { 0 };
                    if unused != expect {
                        return self.fail("integer too large");
                    }
                }
                result |= low << shift;
                // Sign-extend from `bits`.
                let s = 64 - bits;
                return Ok((result << s) >> s);
            }
            result |= low << shift;
            shift += 7;
            if b & 0x80 == 0 {
                if shift < 64 && b & 0x40 != 0 {
                    result |= -1i64 << shift;
                }
                return Ok(result);
            }
        }
    }

    pub(crate) fn u32(&mut self) -> Result<u32> {
        self.leb_unsigned(32).map(|v| v as u32)
    }

    pub(crate) fn u64(&mut self) -> Result<u64> {
        self.leb_unsigned(64)
    }

    pub(crate) fn s32(&mut self) -> Result<i32> {
        self.leb_signed(32).map(|v| v as i32)
    }

    pub(crate) fn s33(&mut self) -> Result<i64> {
        self.leb_signed(33)
    }

    pub(crate) fn s64(&mut self) -> Result<i64> {
        self.leb_signed(64)
    }

    pub(crate) fn f32_bits(&mut self) -> Result<u32> {
        let b = self.bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub(crate) fn f64_bits(&mut self) -> Result<u64> {
        let b = self.bytes(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_le_bytes(a))
    }

    pub(crate) fn v128(&mut self) -> Result<u128> {
        let b = self.bytes(16)?;
        let mut a = [0u8; 16];
        a.copy_from_slice(b);
        Ok(u128::from_le_bytes(a))
    }

    pub(crate) fn name(&mut self) -> Result<String> {
        let n = self.u32()? as usize;
        let start = self.offset();
        let b = self.bytes(n)?;
        match std::str::from_utf8(b) {
            Ok(s) => Ok(s.to_owned()),
            Err(_) => err(start, "malformed UTF-8 encoding"),
        }
    }

    /// A heap type: an abstract type's byte or a type index (`s33`).
    pub(crate) fn heap_type(&mut self) -> Result<HeapType> {
        let at = self.offset();
        if let Some(&b) = self.data.get(self.pos)
            && let Some(h) = HeapType::from_byte(b)
        {
            self.pos += 1;
            return Ok(h);
        }
        let i = self.s33()?;
        if i < 0 || i > i64::from(u32::MAX) {
            return err(at, "malformed heap type");
        }
        Ok(HeapType::concrete(i as u32))
    }

    /// The rest of a reference type after its first byte `b` (`None`: `b`
    /// starts no reference type).
    fn ref_type_after(&mut self, b: u8) -> Result<Option<RefType>> {
        Ok(Some(match b {
            0x64 => RefType::non_null(self.heap_type()?),
            0x63 => RefType::null(self.heap_type()?),
            _ => match HeapType::from_byte(b) {
                Some(h) => RefType::null(h),
                None => return Ok(None),
            },
        }))
    }

    pub(crate) fn val_type(&mut self) -> Result<ValType> {
        let b = self.u8()?;
        if let Some(t) = ValType::from_byte(b) {
            return Ok(t);
        }
        match self.ref_type_after(b)? {
            Some(r) => Ok(ValType::Ref(r)),
            None => err(self.offset() - 1, "malformed value type"),
        }
    }

    pub(crate) fn ref_type(&mut self) -> Result<ValType> {
        let b = self.u8()?;
        match self.ref_type_after(b)? {
            Some(r) => Ok(ValType::Ref(r)),
            None => err(self.offset() - 1, "malformed reference type"),
        }
    }

    /// A storage type (a value type or a packed type).
    pub(crate) fn storage_type(&mut self) -> Result<StorageType> {
        match self.data.get(self.pos) {
            Some(0x78) => {
                self.pos += 1;
                Ok(StorageType::I8)
            }
            Some(0x77) => {
                self.pos += 1;
                Ok(StorageType::I16)
            }
            _ => Ok(StorageType::Val(self.val_type()?)),
        }
    }

    /// A vector length, checked against the bytes left (each element takes
    /// at least `min_size` bytes).
    pub(crate) fn len(&mut self, min_size: usize) -> Result<u32> {
        let n = self.u32()?;
        if (n as usize).saturating_mul(min_size) > self.data.len() - self.pos {
            return self.fail("unexpected end of section or function");
        }
        Ok(n)
    }
}

/// What an import provides.
#[derive(Debug, Clone, PartialEq)]
pub enum ImportDesc {
    /// A function of the given type index.
    Func(u32),
    /// A table.
    Table(TableType),
    /// A memory.
    Memory(MemType),
    /// A global.
    Global(GlobalType),
    /// A tag of the given type index.
    Tag(u32),
}

/// An import.
#[derive(Debug, Clone, PartialEq)]
pub struct Import {
    /// Module name.
    pub module: String,
    /// Field name.
    pub name: String,
    /// What is imported.
    pub desc: ImportDesc,
}

/// Kinds of exports (and of external values).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternKind {
    /// Function.
    Func,
    /// Table.
    Table,
    /// Memory.
    Memory,
    /// Global.
    Global,
    /// Tag (exception handling).
    Tag,
}

impl ExternKind {
    /// The kind's name in the JS API (`ModuleExportDescriptor.kind`).
    pub fn name(self) -> &'static str {
        match self {
            ExternKind::Func => "function",
            ExternKind::Table => "table",
            ExternKind::Memory => "memory",
            ExternKind::Global => "global",
            ExternKind::Tag => "tag",
        }
    }
}

/// An export.
#[derive(Debug, Clone, PartialEq)]
pub struct Export {
    /// Name.
    pub name: String,
    /// Kind.
    pub kind: ExternKind,
    /// Index in the kind's index space.
    pub index: u32,
}

/// An instruction of a constant expression.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ConstOp {
    /// `i32.const`
    I32(i32),
    /// `i64.const`
    I64(i64),
    /// `f32.const` (bits)
    F32(u32),
    /// `f64.const` (bits)
    F64(u64),
    /// `v128.const`
    V128(u128),
    /// `ref.null ht`
    RefNull(HeapType),
    /// `ref.func x`
    RefFunc(u32),
    /// `global.get x`
    GlobalGet(u32),
    /// Extended constant expressions: `i32.add` etc.
    I32Add,
    /// `i32.sub`
    I32Sub,
    /// `i32.mul`
    I32Mul,
    /// `i64.add`
    I64Add,
    /// `i64.sub`
    I64Sub,
    /// `i64.mul`
    I64Mul,
    /// `struct.new x`
    StructNew(u32),
    /// `struct.new_default x`
    StructNewDefault(u32),
    /// `array.new x`
    ArrayNew(u32),
    /// `array.new_default x`
    ArrayNewDefault(u32),
    /// `array.new_fixed x n`
    ArrayNewFixed(u32, u32),
    /// `ref.i31`
    RefI31,
    /// `any.convert_extern`
    AnyConvertExtern,
    /// `extern.convert_any`
    ExternConvertAny,
}

/// A constant expression.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ConstExpr {
    /// Instructions (without the final `end`).
    pub ops: Vec<ConstOp>,
    /// Offset in the module.
    pub offset: usize,
}

/// Element segment modes.
#[derive(Debug, Clone, PartialEq)]
pub enum ElemMode {
    /// Passive.
    Passive,
    /// Declarative.
    Declarative,
    /// Active: copied into a table at instantiation.
    Active {
        /// Table index.
        table: u32,
        /// Offset expression.
        offset: ConstExpr,
    },
}

/// An element segment.
#[derive(Debug, Clone, PartialEq)]
pub struct ElemSegment {
    /// Mode.
    pub mode: ElemMode,
    /// Element type.
    pub ty: ValType,
    /// Initializers.
    pub items: Vec<ConstExpr>,
}

/// A data segment.
#[derive(Debug, Clone, PartialEq)]
pub struct DataSegment {
    /// `Some((memory, offset))` for active segments.
    pub active: Option<(u32, ConstExpr)>,
    /// Bytes.
    pub bytes: Vec<u8>,
}

/// A function body before validation.
#[derive(Debug, Clone, PartialEq)]
pub struct Body {
    /// Declared locals (expanded).
    pub locals: Vec<ValType>,
    /// Code bytes (the expression, including the final `end`).
    pub code: Vec<u8>,
    /// Offset of `code` in the module.
    pub offset: usize,
}

/// A decoded module.
#[derive(Debug, Clone, Default)]
pub struct Module {
    /// The function type of every type index (empty for struct and array
    /// types; the validator checks that function types are used where one
    /// is expected).
    pub types: Vec<FuncType>,
    /// Every type definition (GC: subtypes, struct and array types).
    pub sub_types: Vec<SubType>,
    /// Recursion groups: (first type index, number of types).
    pub rec_groups: Vec<(u32, u32)>,
    /// Canonical type id of every type index ([`crate::canon`]; set by the
    /// validator).
    pub canon: Vec<u32>,
    /// Initializers of the defined tables (`None`: null).
    pub table_inits: Vec<Option<ConstExpr>>,
    /// Imports.
    pub imports: Vec<Import>,
    /// Type index of every function (imports first).
    pub funcs: Vec<u32>,
    /// Number of imported functions.
    pub imported_funcs: u32,
    /// Every table (imports first).
    pub tables: Vec<TableType>,
    /// Number of imported tables.
    pub imported_tables: u32,
    /// Every memory (imports first).
    pub mems: Vec<MemType>,
    /// Number of imported memories.
    pub imported_mems: u32,
    /// Every global (imports first).
    pub globals: Vec<GlobalType>,
    /// Number of imported globals.
    pub imported_globals: u32,
    /// Initializers of the defined globals.
    pub global_inits: Vec<ConstExpr>,
    /// Exports.
    pub exports: Vec<Export>,
    /// Start function.
    pub start: Option<u32>,
    /// Element segments.
    pub elems: Vec<ElemSegment>,
    /// Data segments.
    pub datas: Vec<DataSegment>,
    /// The data count section.
    pub data_count: Option<u32>,
    /// Function bodies of the defined functions.
    pub bodies: Vec<Body>,
    /// Custom sections (name, contents), in order.
    pub customs: Vec<(String, Vec<u8>)>,
    /// Type index of each tag (imported first).
    pub tags: Vec<u32>,
    /// Number of imported tags.
    pub imported_tags: u32,
}

impl Module {
    /// The type of function `f`.
    pub fn func_type(&self, f: u32) -> Option<&FuncType> {
        self.types.get(*self.funcs.get(f as usize)? as usize)
    }
}

fn limits(r: &mut Reader<'_>, memory: bool) -> Result<Limits> {
    let flag = r.u8()?;
    // Bit 0: a maximum; bit 1: shared (memories); bit 2: 64-bit addresses.
    let ok = if memory { flag < 8 } else { flag & !5 == 0 };
    if !ok {
        return err(
            r.offset() - 1,
            if memory {
                "malformed memory limits flags"
            } else {
                "malformed table limits flags"
            },
        );
    }
    let (has_max, shared, is64) = (flag & 1 != 0, flag & 2 != 0, flag & 4 != 0);
    let read = |r: &mut Reader<'_>| {
        if is64 {
            r.u64()
        } else {
            r.u32().map(u64::from)
        }
    };
    let min = read(r)?;
    let max = if has_max { Some(read(r)?) } else { None };
    Ok(Limits {
        min,
        max,
        shared,
        is64,
    })
}

fn table_type(r: &mut Reader<'_>) -> Result<TableType> {
    let elem = r.ref_type()?;
    let limits = limits(r, false)?;
    Ok(TableType { elem, limits })
}

fn mem_type(r: &mut Reader<'_>) -> Result<MemType> {
    Ok(MemType {
        limits: limits(r, true)?,
    })
}

fn global_type(r: &mut Reader<'_>) -> Result<GlobalType> {
    let ty = r.val_type()?;
    let m = r.u8()?;
    let mutable = match m {
        0 => false,
        1 => true,
        _ => return err(r.offset() - 1, "malformed mutability"),
    };
    Ok(GlobalType { ty, mutable })
}

pub(crate) fn const_expr(r: &mut Reader<'_>) -> Result<ConstExpr> {
    let offset = r.offset();
    let mut ops = Vec::new();
    loop {
        let op = r.u8()?;
        ops.push(match op {
            0x0B => break,
            0x41 => ConstOp::I32(r.s32()?),
            0x42 => ConstOp::I64(r.s64()?),
            0x43 => ConstOp::F32(r.f32_bits()?),
            0x44 => ConstOp::F64(r.f64_bits()?),
            0xD0 => ConstOp::RefNull(r.heap_type()?),
            0xD2 => ConstOp::RefFunc(r.u32()?),
            0x23 => ConstOp::GlobalGet(r.u32()?),
            0x6A => ConstOp::I32Add,
            0x6B => ConstOp::I32Sub,
            0x6C => ConstOp::I32Mul,
            0x7C => ConstOp::I64Add,
            0x7D => ConstOp::I64Sub,
            0x7E => ConstOp::I64Mul,
            0xFB => match r.u32()? {
                0 => ConstOp::StructNew(r.u32()?),
                1 => ConstOp::StructNewDefault(r.u32()?),
                6 => ConstOp::ArrayNew(r.u32()?),
                7 => ConstOp::ArrayNewDefault(r.u32()?),
                8 => ConstOp::ArrayNewFixed(r.u32()?, r.u32()?),
                26 => ConstOp::AnyConvertExtern,
                27 => ConstOp::ExternConvertAny,
                28 => ConstOp::RefI31,
                _ => return err(r.offset(), "constant expression required"),
            },
            0xFD => {
                let sub = r.u32()?;
                if sub != 12 {
                    return err(r.offset(), "constant expression required");
                }
                ConstOp::V128(r.v128()?)
            }
            _ => return err(r.offset() - 1, "constant expression required"),
        });
    }
    Ok(ConstExpr { ops, offset })
}

const SEC_ORDER: [u8; 12] = [1, 2, 3, 4, 5, 13, 6, 7, 8, 9, 12, 10];

fn order_of(id: u8) -> Option<usize> {
    if id == 11 {
        return Some(12);
    }
    SEC_ORDER.iter().position(|&s| s == id)
}

/// Decodes a module (without validating function bodies or indices).
pub fn decode(bytes: &[u8]) -> Result<Module> {
    let mut r = Reader::new(bytes, 0);
    if bytes.len() < 4 || &bytes[..4] != b"\0asm" {
        return err(0, "magic header not detected");
    }
    r.pos = 4;
    if bytes.len() < 8 {
        return err(4, "unexpected end");
    }
    if bytes[4..8] != [1, 0, 0, 0] {
        return err(4, "unknown binary version");
    }
    r.pos = 8;
    let mut m = Module::default();
    let mut last: Option<usize> = None;
    let mut func_decls: Option<Vec<u32>> = None;
    while !r.eof() {
        let id = r.u8()?;
        let size = r.u32()? as usize;
        let start = r.pos;
        if r.data.len() - start < size {
            return r.fail("length out of bounds");
        }
        let mut s = Reader::new(&bytes[start..start + size], start);
        r.pos = start + size;
        if id != 0 {
            let Some(o) = order_of(id) else {
                return err(start - 1, "malformed section id");
            };
            if last.is_some_and(|l| l >= o) {
                return err(start - 1, "unexpected content after last section");
            }
            last = Some(o);
        }
        match id {
            0 => {
                let name = s.name()?;
                let rest = s.data[s.pos..].to_vec();
                s.pos = s.data.len();
                m.customs.push((name, rest));
            }
            1 => {
                let n = s.len(1)?;
                for _ in 0..n {
                    let start = m.sub_types.len() as u32;
                    if s.data.get(s.pos) == Some(&0x4E) {
                        s.pos += 1;
                        let k = s.len(1)?;
                        for _ in 0..k {
                            m.sub_types.push(sub_type(&mut s)?);
                        }
                    } else {
                        m.sub_types.push(sub_type(&mut s)?);
                    }
                    let len = m.sub_types.len() as u32 - start;
                    m.rec_groups.push((start, len));
                }
                m.types = m
                    .sub_types
                    .iter()
                    .map(|t| t.func().cloned().unwrap_or_default())
                    .collect();
            }
            2 => {
                let n = s.len(3)?;
                for _ in 0..n {
                    let module = s.name()?;
                    let name = s.name()?;
                    let kind = s.u8()?;
                    let desc = match kind {
                        0 => {
                            m.imported_funcs += 1;
                            let t = s.u32()?;
                            m.funcs.push(t);
                            ImportDesc::Func(t)
                        }
                        1 => {
                            m.imported_tables += 1;
                            let t = table_type(&mut s)?;
                            m.tables.push(t);
                            ImportDesc::Table(t)
                        }
                        2 => {
                            m.imported_mems += 1;
                            let t = mem_type(&mut s)?;
                            m.mems.push(t);
                            ImportDesc::Memory(t)
                        }
                        3 => {
                            m.imported_globals += 1;
                            let t = global_type(&mut s)?;
                            m.globals.push(t);
                            ImportDesc::Global(t)
                        }
                        4 => {
                            m.imported_tags += 1;
                            let t = tag_type(&mut s)?;
                            m.tags.push(t);
                            ImportDesc::Tag(t)
                        }
                        _ => return err(s.offset() - 1, "malformed import kind"),
                    };
                    m.imports.push(Import { module, name, desc });
                }
            }
            3 => {
                let n = s.len(1)?;
                let v = (0..n).map(|_| s.u32()).collect::<Result<Vec<_>>>()?;
                func_decls = Some(v);
            }
            4 => {
                let n = s.len(3)?;
                for _ in 0..n {
                    if s.data.get(s.pos) == Some(&0x40) {
                        // A table with an initializer expression.
                        s.pos += 1;
                        if s.u8()? != 0 {
                            return s.fail("malformed table");
                        }
                        m.tables.push(table_type(&mut s)?);
                        m.table_inits.push(Some(const_expr(&mut s)?));
                    } else {
                        m.tables.push(table_type(&mut s)?);
                        m.table_inits.push(None);
                    }
                }
            }
            5 => {
                let n = s.len(2)?;
                for _ in 0..n {
                    m.mems.push(mem_type(&mut s)?);
                }
            }
            6 => {
                let n = s.len(3)?;
                for _ in 0..n {
                    let t = global_type(&mut s)?;
                    m.globals.push(t);
                    m.global_inits.push(const_expr(&mut s)?);
                }
            }
            7 => {
                let n = s.len(3)?;
                for _ in 0..n {
                    let name = s.name()?;
                    let kind = match s.u8()? {
                        0 => ExternKind::Func,
                        1 => ExternKind::Table,
                        2 => ExternKind::Memory,
                        3 => ExternKind::Global,
                        4 => ExternKind::Tag,
                        _ => return err(s.offset() - 1, "malformed export kind"),
                    };
                    let index = s.u32()?;
                    m.exports.push(Export { name, kind, index });
                }
            }
            8 => {
                m.start = Some(s.u32()?);
            }
            9 => {
                let n = s.len(1)?;
                for _ in 0..n {
                    m.elems.push(elem_segment(&mut s)?);
                }
            }
            12 => {
                m.data_count = Some(s.u32()?);
            }
            10 => {
                let n = s.len(1)?;
                let declared = func_decls.as_ref().map_or(0, Vec::len);
                if n as usize != declared {
                    return err(start, "function and code section have inconsistent lengths");
                }
                for _ in 0..n {
                    let size = s.u32()? as usize;
                    let body_start = s.pos;
                    if s.data.len() - body_start < size {
                        return s.fail("unexpected end of section or function");
                    }
                    let mut b =
                        Reader::new(&s.data[body_start..body_start + size], s.base + body_start);
                    s.pos = body_start + size;
                    let groups = b.len(2)?;
                    let mut locals = Vec::new();
                    let mut total: u64 = 0;
                    for _ in 0..groups {
                        let count = b.u32()?;
                        total += u64::from(count);
                        if total > 50_000 {
                            return b.fail("too many locals");
                        }
                        let t = b.val_type()?;
                        locals.extend(std::iter::repeat_n(t, count as usize));
                    }
                    let code = b.data[b.pos..].to_vec();
                    m.bodies.push(Body {
                        locals,
                        code,
                        offset: b.offset(),
                    });
                }
            }
            11 => {
                let n = s.len(1)?;
                if let Some(c) = m.data_count
                    && c != n
                {
                    return err(
                        start,
                        "data count and data section have inconsistent lengths",
                    );
                }
                for _ in 0..n {
                    let flag = s.u32()?;
                    let active = match flag {
                        0 => Some((0, const_expr(&mut s)?)),
                        1 => None,
                        2 => {
                            let mem = s.u32()?;
                            Some((mem, const_expr(&mut s)?))
                        }
                        _ => return err(s.offset(), "malformed data segment kind"),
                    };
                    let len = s.u32()? as usize;
                    let bytes = s.bytes(len)?.to_vec();
                    m.datas.push(DataSegment { active, bytes });
                }
            }
            13 => {
                let n = s.len(2)?;
                for _ in 0..n {
                    m.tags.push(tag_type(&mut s)?);
                }
            }
            _ => return err(start - 1, "malformed section id"),
        }
        if s.pos != s.data.len() {
            return err(s.offset(), "section size mismatch");
        }
    }
    let decls = func_decls.unwrap_or_default();
    if decls.len() != m.bodies.len() {
        return err(
            bytes.len(),
            "function and code section have inconsistent lengths",
        );
    }
    if let Some(c) = m.data_count
        && m.datas.is_empty()
        && c != 0
    {
        return err(
            bytes.len(),
            "data count and data section have inconsistent lengths",
        );
    }
    m.funcs.extend(decls);
    Ok(m)
}

/// A subtype definition (`sub`, `sub final` or a plain composite type).
fn sub_type(s: &mut Reader<'_>) -> Result<SubType> {
    let (is_final, supertype) = match s.data.get(s.pos) {
        Some(&b @ (0x50 | 0x4F)) => {
            s.pos += 1;
            let n = s.len(1)?;
            let mut sup = None;
            for i in 0..n {
                let x = s.u32()?;
                if i > 0 {
                    return s.fail("multiple supertypes");
                }
                sup = Some(x);
            }
            (b == 0x4F, sup)
        }
        _ => (true, None),
    };
    let form = s.u8()?;
    let composite = match form {
        0x60 => {
            let np = s.len(1)?;
            let params = (0..np).map(|_| s.val_type()).collect::<Result<Vec<_>>>()?;
            let nr = s.len(1)?;
            let results = (0..nr).map(|_| s.val_type()).collect::<Result<Vec<_>>>()?;
            CompositeType::Func(FuncType {
                params: params.into(),
                results: results.into(),
            })
        }
        0x5F => {
            let n = s.len(2)?;
            let fields = (0..n).map(|_| field_type(s)).collect::<Result<Vec<_>>>()?;
            CompositeType::Struct(fields.into())
        }
        0x5E => CompositeType::Array(field_type(s)?),
        _ => return err(s.offset() - 1, "malformed function type"),
    };
    Ok(SubType {
        is_final,
        supertype,
        composite,
    })
}

fn field_type(s: &mut Reader<'_>) -> Result<FieldType> {
    let storage = s.storage_type()?;
    let mutable = match s.u8()? {
        0 => false,
        1 => true,
        _ => return err(s.offset() - 1, "malformed mutability"),
    };
    Ok(FieldType { storage, mutable })
}

/// A tag type: an attribute (0: exception) and a function type index.
fn tag_type(s: &mut Reader<'_>) -> Result<u32> {
    if s.u8()? != 0 {
        return err(s.offset() - 1, "malformed tag attribute");
    }
    s.u32()
}

fn elem_segment(s: &mut Reader<'_>) -> Result<ElemSegment> {
    let flag = s.u32()?;
    if flag > 7 {
        return s.fail("malformed elements segment kind");
    }
    let passive_or_decl = flag & 1 != 0;
    let explicit_table = flag & 2 != 0;
    let exprs = flag & 4 != 0;
    let mode = if passive_or_decl {
        if explicit_table {
            ElemMode::Declarative
        } else {
            ElemMode::Passive
        }
    } else {
        let table = if explicit_table { s.u32()? } else { 0 };
        let offset = const_expr(s)?;
        ElemMode::Active { table, offset }
    };
    // Flags 0 and 4 have no element kind / type (funcref).
    let has_kind = passive_or_decl || explicit_table;
    // Function indices are references of type `(ref func)`.
    let func = ValType::Ref(RefType::non_null(HeapType::Func));
    let ty = if !has_kind {
        if exprs { ValType::FuncRef } else { func }
    } else if exprs {
        s.ref_type()?
    } else {
        let k = s.u8()?;
        if k != 0 {
            return s.fail("malformed element kind");
        }
        func
    };
    let n = s.len(1)?;
    let mut items = Vec::with_capacity(n as usize);
    for _ in 0..n {
        if exprs {
            items.push(const_expr(s)?);
        } else {
            let offset = s.offset();
            let f = s.u32()?;
            items.push(ConstExpr {
                ops: vec![ConstOp::RefFunc(f)],
                offset,
            });
        }
    }
    Ok(ElemSegment { mode, ty, items })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leb_u32(b: &[u8]) -> Result<u32> {
        Reader::new(b, 0).u32()
    }

    fn leb_s32(b: &[u8]) -> Result<i32> {
        Reader::new(b, 0).s32()
    }

    fn leb_s64(b: &[u8]) -> Result<i64> {
        Reader::new(b, 0).s64()
    }

    #[test]
    fn leb128() {
        assert_eq!(leb_u32(&[0x00]), Ok(0));
        assert_eq!(leb_u32(&[0xE5, 0x8E, 0x26]), Ok(624_485));
        assert_eq!(leb_u32(&[0xFF, 0xFF, 0xFF, 0xFF, 0x0F]), Ok(u32::MAX));
        assert!(leb_u32(&[0xFF, 0xFF, 0xFF, 0xFF, 0x1F]).is_err());
        assert!(leb_u32(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x00]).is_err());
        assert_eq!(leb_u32(&[0x80, 0x80, 0x80, 0x80, 0x00]), Ok(0));
        assert_eq!(leb_s32(&[0x7F]), Ok(-1));
        assert_eq!(leb_s32(&[0xC0, 0xBB, 0x78]), Ok(-123_456));
        assert_eq!(leb_s32(&[0x80, 0x80, 0x80, 0x80, 0x78]), Ok(i32::MIN));
        assert!(leb_s32(&[0x80, 0x80, 0x80, 0x80, 0x70]).is_err());
        assert!(leb_s32(&[0xFF, 0xFF, 0xFF, 0xFF, 0x0F]).is_err());
        assert_eq!(leb_s32(&[0xFF, 0xFF, 0xFF, 0xFF, 0x7F]), Ok(-1));
        assert_eq!(leb_s32(&[0xFF, 0xFF, 0xFF, 0xFF, 0x07]), Ok(i32::MAX));
        assert_eq!(
            leb_s64(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x7F]),
            Ok(i64::MIN)
        );
        assert!(leb_s64(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x01]).is_err());
        assert_eq!(
            leb_s64(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]),
            Ok(i64::MAX)
        );
        assert_eq!(Reader::new(&[0x7F], 0).s33(), Ok(-1));
        assert_eq!(
            Reader::new(&[0xFF, 0xFF, 0xFF, 0xFF, 0x7F], 0).s33(),
            Ok(-1)
        );
        assert!(
            Reader::new(&[0xFF, 0xFF, 0xFF, 0xFF, 0x1F], 0)
                .s33()
                .is_err()
        );
        assert_eq!(
            Reader::new(&[0xFF, 0xFF, 0xFF, 0xFF, 0x0F], 0).s33(),
            Ok(0xFFFF_FFFF)
        );
    }

    #[test]
    fn header() {
        assert!(decode(b"\0asm\x01\0\0\0").is_ok());
        assert!(decode(b"\0asm\x02\0\0\0").is_err());
        assert!(decode(b"\0asn\x01\0\0\0").is_err());
        assert!(decode(b"\0asm\x01\0\0").is_err());
    }
}
