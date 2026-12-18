//! The runtime structure of WebAssembly ([§4.2](https://webassembly.github.io/spec/core/exec/runtime.html)):
//! modules, function, table, memory and global instances, module
//! instances; instantiation; calls across the JS boundary and between the
//! tiers; value conversions (`ToJSValue` / `ToWebAssemblyValue`).
//!
//! # Values
//!
//! Values are 64-bit slots (`v128`: two). A reference is `0` for null,
//! an `i31` ([`crate::gc::I31_TAG`] plus the value), otherwise
//! [`ObjRef::to_bits`] + 1 of a JS object: a function reference is the
//! function's *Exported Function* object (created on demand and cached, so
//! identity is preserved), a struct or array its GC object
//! ([`crate::gc`]), an `externref` (or a host reference in `anyref`) the
//! JS object itself, an `i31` for numbers in its range, or an internal box
//! object for other non-object JS values. `any.convert_extern` and
//! `extern.convert_any` keep the bits.
//!
//! The types of runtime objects (function, table, global and tag
//! instances) are canonical ([`crate::canon`]).
//!
//! # Garbage collection
//!
//! Every runtime object that holds references has a JS *anchor* object
//! whose host payload traces it: instances (a hidden `InstanceData`
//! object), memories, tables and globals (their `WebAssembly.Memory`,
//! `Table` and `Global` objects, created eagerly) and functions (their
//! Exported Function objects). Collections only happen while JS code
//! runs, i.e. during calls out of WebAssembly; before such a call the
//! interpreter roots the references in its frames (see
//! [`crate::ir::Op::Call`]'s reference maps), compiled code never holds
//! references.
//!
//! # Memory
//!
//! Linear memory is the byte vector of an `ArrayBuffer` (the memory's
//! `buffer`), marked non-detachable for scripts. Growing moves the bytes
//! into a new buffer object and leaves the old one detached. The
//! interpreter takes the vector out of the buffer while it runs and puts
//! it back before anything else runs ([`crate::interp`]).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use oxide_js_vm::bigint::BigInt;
use oxide_js_vm::object::{ArrayBufferData, Bytes, HostClass, HostData, HostPayload, JsObject};
use oxide_js_vm::{ErrorType, Halt, JsResult, ObjRef, ObjectKind, Throw, Value, Vm};

use crate::backend::{CompiledInstance, CompiledModule};
use crate::decode::{self, CompileError, ConstExpr, ConstOp, ElemMode, ExternKind, Module};
use crate::ir::FuncCode;
use crate::types::{
    FuncType, GlobalType, HeapType, MemType, PAGE_SIZE, RUNTIME_MAX_PAGES, RUNTIME_MAX_TABLE,
    TableType, ValType,
};

/// A trap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trap {
    /// `unreachable`
    Unreachable,
    /// Out-of-bounds memory access.
    MemoryOutOfBounds,
    /// Out-of-bounds table access.
    TableOutOfBounds,
    /// `call_indirect` past the end of the table.
    UndefinedElement,
    /// `call_indirect` of a null entry.
    UninitializedElement,
    /// `call_indirect` signature mismatch.
    IndirectCallTypeMismatch,
    /// Integer division by zero.
    DivideByZero,
    /// Integer overflow.
    IntegerOverflow,
    /// Float-to-integer conversion of NaN.
    InvalidConversion,
    /// Call stack exhausted (a `RangeError` in JS).
    StackExhausted,
    /// `throw_ref` of a null reference.
    NullReference,
    /// `call_ref` of a null reference.
    NullFuncReference,
    /// Struct access through a null reference.
    NullStructReference,
    /// Array access through a null reference.
    NullArrayReference,
    /// `i31.get` of a null reference.
    NullI31Reference,
    /// `ref.as_non_null` of a null reference.
    NullRef,
    /// `ref.cast` failure.
    CastFailure,
    /// Out-of-bounds array access.
    ArrayOutOfBounds,
    /// An array too large to allocate.
    ArrayTooLarge,
}

impl Trap {
    /// The message (as in the specification's test suite).
    pub fn message(self) -> &'static str {
        match self {
            Trap::Unreachable => "unreachable",
            Trap::MemoryOutOfBounds => "out of bounds memory access",
            Trap::TableOutOfBounds => "out of bounds table access",
            Trap::UndefinedElement => "undefined element",
            Trap::UninitializedElement => "uninitialized element",
            Trap::IndirectCallTypeMismatch => "indirect call type mismatch",
            Trap::DivideByZero => "integer divide by zero",
            Trap::IntegerOverflow => "integer overflow",
            Trap::InvalidConversion => "invalid conversion to integer",
            Trap::StackExhausted => "call stack exhausted",
            Trap::NullReference => "null exception reference",
            Trap::NullFuncReference => "null function reference",
            Trap::NullStructReference => "null structure reference",
            Trap::NullArrayReference => "null array reference",
            Trap::NullI31Reference => "null i31 reference",
            Trap::NullRef => "null reference",
            Trap::CastFailure => "cast failure",
            Trap::ArrayOutOfBounds => "out of bounds array access",
            Trap::ArrayTooLarge => "array too large",
        }
    }

    /// The trap of a numeric code (compiled code reports traps as codes).
    pub fn from_code(code: u32) -> Option<Trap> {
        Some(match code {
            1 => Trap::Unreachable,
            2 => Trap::MemoryOutOfBounds,
            3 => Trap::TableOutOfBounds,
            4 => Trap::UndefinedElement,
            5 => Trap::UninitializedElement,
            6 => Trap::IndirectCallTypeMismatch,
            7 => Trap::DivideByZero,
            8 => Trap::IntegerOverflow,
            9 => Trap::InvalidConversion,
            10 => Trap::StackExhausted,
            11 => Trap::NullReference,
            12 => Trap::NullFuncReference,
            13 => Trap::NullStructReference,
            14 => Trap::NullArrayReference,
            15 => Trap::NullI31Reference,
            16 => Trap::NullRef,
            17 => Trap::CastFailure,
            18 => Trap::ArrayOutOfBounds,
            19 => Trap::ArrayTooLarge,
            _ => return None,
        })
    }

    /// The numeric code (see [`Trap::from_code`]).
    pub fn code(self) -> u32 {
        match self {
            Trap::Unreachable => 1,
            Trap::MemoryOutOfBounds => 2,
            Trap::TableOutOfBounds => 3,
            Trap::UndefinedElement => 4,
            Trap::UninitializedElement => 5,
            Trap::IndirectCallTypeMismatch => 6,
            Trap::DivideByZero => 7,
            Trap::IntegerOverflow => 8,
            Trap::InvalidConversion => 9,
            Trap::StackExhausted => 10,
            Trap::NullReference => 11,
            Trap::NullFuncReference => 12,
            Trap::NullStructReference => 13,
            Trap::NullArrayReference => 14,
            Trap::NullI31Reference => 15,
            Trap::NullRef => 16,
            Trap::CastFailure => 17,
            Trap::ArrayOutOfBounds => 18,
            Trap::ArrayTooLarge => 19,
        }
    }
}

/// How WebAssembly execution ended abruptly.
#[derive(Debug, Clone)]
pub enum Exit {
    /// A trap.
    Trap(Trap),
    /// A JS exception or a halt propagating through.
    Throw(Throw),
}

impl From<Throw> for Exit {
    fn from(t: Throw) -> Exit {
        Exit::Throw(t)
    }
}

impl From<Trap> for Exit {
    fn from(t: Trap) -> Exit {
        Exit::Trap(t)
    }
}

/// Converts an [`Exit`] into a JS throw completion: traps become
/// `WebAssembly.RuntimeError`s (stack exhaustion a `RangeError`).
pub fn exit_to_throw(vm: &mut Vm, e: Exit) -> Throw {
    match e {
        Exit::Throw(t) => t,
        Exit::Trap(Trap::StackExhausted) => {
            vm.throw_error(ErrorType::Range, "Maximum call stack size exceeded")
        }
        Exit::Trap(t) => crate::jsapi::runtime_error(vm, t.message()),
    }
}

// ----------------------------------------------------------- signatures

/// The canonical id ([`crate::canon`]) of a function type of no module
/// (canonical types, e.g. built by the JS API): a final type in a
/// recursion group of its own.
pub fn sig_id(t: &FuncType) -> u32 {
    let sub = crate::types::SubType {
        is_final: true,
        supertype: None,
        composite: crate::types::CompositeType::Func(t.clone()),
    };
    crate::canon::register_group(&[sub], u32::MAX, &[])
}

/// Whether a function of canonical type `actual` may be called as one of
/// canonical type `expected` (`call_indirect`): equal types or a declared
/// subtype.
#[inline]
pub fn sig_matches(actual: u32, expected: u32) -> bool {
    actual == expected || crate::canon::type_sub(actual, expected)
}

// --------------------------------------------------------------- module

/// A validated module, shared by its instances (and `WebAssembly.Module`
/// objects).
pub struct ModuleRt {
    /// The decoded module (function bodies dropped). Shared, like `code`,
    /// with a compiled tier's background compilation threads.
    pub module: Arc<Module>,
    /// Compiled function bodies (defined functions).
    pub code: Arc<[FuncCode]>,
    /// Canonical type id ([`crate::canon`]) of each type index (the
    /// signature of function types).
    pub sigs: Vec<u32>,
    /// Canonical function type of each type index (empty for others).
    pub canon_types: Vec<FuncType>,
    /// Object layout of each struct and array type index.
    pub layouts: Vec<Option<Rc<crate::canon::Layout>>>,
    /// Compiled code, if a backend compiled the module.
    pub compiled: Option<Rc<dyn CompiledModule>>,
    /// Whether each defined function is compiled.
    pub compiled_mask: Vec<bool>,
    /// The original bytes (for structured cloning).
    pub bytes: Rc<[u8]>,
}

impl std::fmt::Debug for ModuleRt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModuleRt")
            .field("functions", &self.code.len())
            .field("compiled", &self.compiled.is_some())
            .finish()
    }
}

impl ModuleRt {
    /// Decodes and validates `bytes` (no compiled code yet).
    pub fn new(bytes: &[u8]) -> Result<ModuleRt, CompileError> {
        let mut module = decode::decode(bytes)?;
        let code = crate::validate::validate(&mut module)?;
        for b in &mut module.bodies {
            b.code = Vec::new();
        }
        let sigs = module.canon.clone();
        let canon_types = module
            .types
            .iter()
            .map(|t| crate::canon::canon_func(t, &module.canon))
            .collect();
        let layouts = sigs.iter().map(|&id| crate::canon::layout(id)).collect();
        let n = code.len();
        Ok(ModuleRt {
            module: Arc::new(module),
            code: code.into(),
            sigs,
            canon_types,
            layouts,
            compiled: None,
            compiled_mask: vec![false; n],
            bytes: bytes.into(),
        })
    }

    /// Compiles the module with `backend` (keeps it interpreted if that
    /// fails).
    pub fn compile_with(&mut self, backend: &dyn crate::backend::Backend) {
        if let Some(c) = backend.compile(self) {
            self.compiled_mask = (0..self.code.len() as u32)
                .map(|i| c.is_compiled(i))
                .collect();
            self.compiled = Some(c);
        }
    }

    /// The type of function `f` (any index space position).
    pub fn func_type(&self, f: u32) -> &FuncType {
        &self.module.types[self.module.funcs[f as usize] as usize]
    }

    /// A value type of the module with its type indices made canonical.
    pub fn canon_val(&self, t: ValType) -> ValType {
        crate::canon::canon_val(t, &self.sigs)
    }

    /// A reference type of the module made canonical.
    pub fn canon_ref(&self, t: crate::types::RefType) -> crate::types::RefType {
        crate::types::RefType {
            nullable: t.nullable,
            heap: crate::canon::canon_heap(t.heap, &self.sigs),
        }
    }

    /// The layout of struct or array type index `ty`.
    pub fn layout(&self, ty: u32) -> &Rc<crate::canon::Layout> {
        self.layouts[ty as usize]
            .as_ref()
            .expect("struct or array type")
    }
}

// --------------------------------------------------------- instances

/// A function instance.
pub struct FuncInst {
    /// Type.
    pub ty: FuncType,
    /// Signature id ([`sig_id`]).
    pub sig: u32,
    /// What it runs.
    pub kind: FuncKind,
    /// The Exported Function object (created on demand).
    pub js: Cell<Option<ObjRef>>,
}

impl std::fmt::Debug for FuncInst {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FuncInst").field("ty", &self.ty).finish()
    }
}

/// Function instance kinds.
#[derive(Debug)]
pub enum FuncKind {
    /// A WebAssembly function: function index `index` of `inst`.
    Wasm {
        /// The instance.
        inst: Rc<InstanceRt>,
        /// Function index (in the instance's function index space; never an
        /// import).
        index: u32,
    },
    /// A host (JS) function.
    Host {
        /// The JS callable.
        callable: Value,
    },
}

impl FuncInst {
    pub(crate) fn trace(&self, mark: &mut dyn FnMut(&Value)) {
        if let Some(o) = self.js.get() {
            mark(&Value::Object(o));
        }
        match &self.kind {
            FuncKind::Wasm { inst, .. } => {
                if let Some(a) = inst.anchor.get() {
                    mark(&Value::Object(a));
                }
            }
            FuncKind::Host { callable } => mark(callable),
        }
    }
}

/// A table instance.
#[derive(Debug)]
pub struct TableInst {
    /// Element type.
    pub elem: ValType,
    /// Maximum size.
    pub max: Option<u64>,
    /// 64-bit (indexed with `i64` values).
    pub is64: bool,
    /// Elements (references).
    pub elems: RefCell<Vec<u64>>,
    /// The `WebAssembly.Table` object.
    pub obj: Cell<Option<ObjRef>>,
}

impl TableInst {
    /// A table of `ty` filled with `init`.
    pub fn new(ty: &TableType, init: u64) -> Option<TableInst> {
        if ty.limits.min > RUNTIME_MAX_TABLE {
            return None;
        }
        Some(TableInst {
            elem: ty.elem,
            max: ty.limits.max,
            is64: ty.limits.is64,
            elems: RefCell::new(vec![init; ty.limits.min as usize]),
            obj: Cell::new(None),
        })
    }

    /// Current size.
    pub fn size(&self) -> u32 {
        self.elems.borrow().len() as u32
    }

    /// The current type (for import matching).
    pub fn ty(&self) -> TableType {
        TableType {
            elem: self.elem,
            limits: crate::types::Limits {
                min: u64::from(self.size()),
                max: self.max,
                shared: false,
                is64: self.is64,
            },
        }
    }

    /// `table.grow`: the old size, or `None` (-1).
    pub fn grow(&self, delta: u64, init: u64) -> Option<u64> {
        let old = u64::from(self.size());
        let new = old.checked_add(delta)?;
        let limit = self.max.unwrap_or(u64::MAX).min(RUNTIME_MAX_TABLE);
        if new > limit {
            return None;
        }
        let mut e = self.elems.borrow_mut();
        if e.try_reserve(delta as usize).is_err() {
            return None;
        }
        e.resize(new as usize, init);
        Some(old)
    }

    pub(crate) fn trace(&self, mark: &mut dyn FnMut(&Value)) {
        for &bits in self.elems.borrow().iter() {
            if let Some(v) = ref_object(bits) {
                mark(&v);
            }
        }
    }
}

/// A memory instance.
#[derive(Debug)]
pub struct MemoryInst {
    /// The current `ArrayBuffer`.
    pub buffer: Cell<ObjRef>,
    /// Maximum size (pages).
    pub max: Option<u64>,
    /// 64-bit (addressed with `i64` values).
    pub is64: bool,
    /// The `WebAssembly.Memory` object.
    pub obj: Cell<Option<ObjRef>>,
    /// The bytes are the compiled tier's storage with guard pages
    /// ([`crate::Backend::new_memory`]) for the memory's whole life:
    /// compiled code may access them without bounds checks.
    pub guarded: bool,
    /// Changes whenever the bytes in the buffer may have moved, grown or
    /// left it (taken by the interpreter, put back, a new buffer): a view
    /// of the bytes read with the same epoch is still valid.
    pub epoch: Cell<u64>,
}

/// `[[ArrayBufferDetachKey]]` of memory buffers (scripts may not detach
/// them).
pub const MEMORY_DETACH_KEY: &str = "WebAssembly.Memory";

impl MemoryInst {
    /// A memory of type `ty`, zero-filled; `None` if it cannot be
    /// allocated. Its bytes are guard-page storage from the VM's compiled
    /// tier when that offers it, a heap vector otherwise.
    pub fn new(vm: &mut Vm, ty: &MemType) -> Option<MemoryInst> {
        if ty.limits.min > RUNTIME_MAX_PAGES {
            return None;
        }
        let len = ty.limits.min as usize * PAGE_SIZE;
        let max = ty.limits.max.unwrap_or(u64::MAX).min(RUNTIME_MAX_PAGES) as usize * PAGE_SIZE;
        let ext = crate::jsapi::backend(vm).and_then(|b| b.new_memory(len, max));
        let guarded = ext.is_some();
        let bytes = match ext {
            Some(e) => Bytes::from(e),
            None => {
                let mut bytes = Vec::new();
                bytes.try_reserve_exact(len).ok()?;
                bytes.resize(len, 0);
                Bytes::from(bytes)
            }
        };
        let buffer = new_buffer(vm, bytes);
        Some(MemoryInst {
            buffer: Cell::new(buffer),
            max: ty.limits.max,
            is64: ty.limits.is64,
            obj: Cell::new(None),
            guarded,
            epoch: Cell::new(0),
        })
    }

    /// The current size in bytes (the memory must not be taken by the
    /// interpreter).
    pub fn byte_len(&self, vm: &Vm) -> usize {
        match &vm.obj_for_kind(self.buffer.get()).kind {
            ObjectKind::ArrayBuffer(d) => d.bytes.len(),
            _ => 0,
        }
    }

    /// The current size in pages.
    pub fn pages(&self, vm: &Vm) -> u64 {
        (self.byte_len(vm) / PAGE_SIZE) as u64
    }

    /// The current type (for import matching).
    pub fn ty(&self, vm: &Vm) -> MemType {
        MemType {
            limits: crate::types::Limits {
                min: self.pages(vm),
                max: self.max,
                shared: false,
                is64: self.is64,
            },
        }
    }

    /// Starts a new [`MemoryInst::epoch`].
    fn bump_epoch(&self) {
        self.epoch.set(self.epoch.get().wrapping_add(1));
    }

    /// Takes the bytes out of the buffer (the interpreter's view).
    pub fn take_bytes(&self, vm: &mut Vm) -> Bytes {
        self.bump_epoch();
        match &mut vm.obj_mut(self.buffer.get()).kind {
            ObjectKind::ArrayBuffer(d) => d.bytes.take(),
            _ => Bytes::none(),
        }
    }

    /// Puts bytes taken with [`MemoryInst::take_bytes`] back.
    pub fn put_bytes(&self, vm: &mut Vm, bytes: Bytes) {
        self.bump_epoch();
        if let ObjectKind::ArrayBuffer(d) = &mut vm.obj_mut(self.buffer.get()).kind {
            d.bytes = bytes;
        }
    }

    /// Grows `bytes` (this memory's contents, taken out of its buffer or
    /// not) by `delta` pages; returns the old size in pages, or `None`.
    pub fn grow_bytes(&self, bytes: &mut Bytes, delta: u64) -> Option<u64> {
        let old = (bytes.len() / PAGE_SIZE) as u64;
        let new = old.checked_add(delta)?;
        let limit = self.max.unwrap_or(u64::MAX).min(RUNTIME_MAX_PAGES);
        if new > limit {
            return None;
        }
        if delta > 0 && !bytes.resize(new as usize * PAGE_SIZE) {
            return None;
        }
        Some(old)
    }

    /// Replaces the buffer by a new `ArrayBuffer` holding `bytes`; the old
    /// one is left detached.
    pub fn replace_buffer(&self, vm: &mut Vm, bytes: Bytes) {
        self.bump_epoch();
        let old = self.buffer.get();
        if let ObjectKind::ArrayBuffer(d) = &mut vm.obj_mut(old).kind {
            d.bytes = Bytes::none();
        }
        let b = new_buffer(vm, bytes);
        self.buffer.set(b);
    }

    /// `memory.grow` while the bytes are in the buffer (JS
    /// `Memory.prototype.grow`, compiled code). Returns the old size in
    /// pages. With `always_refresh`, the buffer is replaced even when
    /// growing by 0 (the JS API's behaviour).
    pub fn grow(&self, vm: &mut Vm, delta: u64, always_refresh: bool) -> Option<u64> {
        let mut bytes = self.take_bytes(vm);
        match self.grow_bytes(&mut bytes, delta) {
            Some(old) => {
                if delta > 0 || always_refresh {
                    self.replace_buffer(vm, bytes);
                } else {
                    self.put_bytes(vm, bytes);
                }
                Some(old)
            }
            None => {
                self.put_bytes(vm, bytes);
                None
            }
        }
    }
}

/// A new memory `ArrayBuffer` (non-detachable by scripts).
fn new_buffer(vm: &mut Vm, bytes: Bytes) -> ObjRef {
    let proto = vm.intrinsics().array_buffer_prototype;
    vm.alloc(JsObject::new(
        Some(proto),
        ObjectKind::ArrayBuffer(Box::new(ArrayBufferData {
            bytes,
            max_len: None,
            shared: false,
            detach_key: Value::str(MEMORY_DETACH_KEY),
        })),
    ))
}

/// Where compiled code finds the bytes of `mem`: (pointer, length). Valid
/// until anything else runs (any call into the VM).
pub fn memory_ptr(vm: &mut Vm, mem: &MemoryInst) -> (*mut u8, usize) {
    match &mut vm.obj_mut(mem.buffer.get()).kind {
        ObjectKind::ArrayBuffer(d) => match d.bytes.get_mut() {
            Some(b) => (b.as_mut_ptr(), b.len()),
            None => (std::ptr::null_mut(), 0),
        },
        _ => (std::ptr::null_mut(), 0),
    }
}

/// A global instance.
#[derive(Debug)]
pub struct GlobalInst {
    /// Type.
    pub ty: GlobalType,
    /// Value (low 64 bits).
    pub lo: Cell<u64>,
    /// High 64 bits (`v128`).
    pub hi: Cell<u64>,
    /// The `WebAssembly.Global` object.
    pub obj: Cell<Option<ObjRef>>,
}

impl GlobalInst {
    /// A global with value `v`.
    pub fn new(ty: GlobalType, v: [u64; 2]) -> GlobalInst {
        GlobalInst {
            ty,
            lo: Cell::new(v[0]),
            hi: Cell::new(v[1]),
            obj: Cell::new(None),
        }
    }

    pub(crate) fn trace(&self, mark: &mut dyn FnMut(&Value)) {
        if self.ty.ty.is_ref()
            && let Some(v) = ref_object(self.lo.get())
        {
            mark(&v);
        }
    }
}

/// An external value (import or export).
#[derive(Clone, Debug)]
pub enum ExternVal {
    /// A function.
    Func(Rc<FuncInst>),
    /// A table.
    Table(Rc<TableInst>),
    /// A memory.
    Memory(Rc<MemoryInst>),
    /// A global.
    Global(Rc<GlobalInst>),
    /// A tag.
    Tag(Rc<TagInst>),
}

/// A tag instance (exception handling): exceptions match a `catch` clause
/// by the identity of their tag.
#[derive(Debug)]
pub struct TagInst {
    /// The type (parameters: the exception's payload).
    pub ty: FuncType,
    /// Canonical id of the type.
    pub sig: u32,
    /// `WebAssembly.JSTag`: exceptions thrown with it are the JS value of
    /// their `externref`, and it catches every JS value that is not a
    /// `WebAssembly.Exception`.
    pub js: bool,
    /// The `WebAssembly.Tag` object.
    pub obj: Cell<Option<ObjRef>>,
}

impl TagInst {
    /// A new tag of type `ty` (a type of its own recursion group).
    pub fn new(ty: FuncType) -> TagInst {
        let sig = sig_id(&ty);
        TagInst::with_sig(ty, sig)
    }

    /// A new tag of type `ty` with canonical id `sig`.
    pub fn with_sig(ty: FuncType, sig: u32) -> TagInst {
        TagInst {
            ty,
            sig,
            js: false,
            obj: Cell::new(None),
        }
    }

    pub(crate) fn trace(&self, mark: &mut dyn FnMut(&Value)) {
        if let Some(o) = self.obj.get() {
            mark(&Value::Object(o));
        }
    }
}

/// A module instance.
pub struct InstanceRt {
    /// The module.
    pub module: Rc<ModuleRt>,
    /// Imported functions.
    pub imports: Vec<Rc<FuncInst>>,
    /// Exported Function objects of the defined functions (on demand).
    pub func_objs: RefCell<Vec<Option<ObjRef>>>,
    /// Tables.
    pub tables: Vec<Rc<TableInst>>,
    /// Memories.
    pub mems: Vec<Rc<MemoryInst>>,
    /// Globals.
    pub globals: Vec<Rc<GlobalInst>>,
    /// Tags.
    pub tags: Vec<Rc<TagInst>>,
    /// Element segments (dropped: empty).
    pub elems: RefCell<Vec<Rc<[u64]>>>,
    /// Data segments (dropped: empty).
    pub datas: RefCell<Vec<Rc<[u8]>>>,
    /// The hidden object tracing this instance.
    pub anchor: Cell<Option<ObjRef>>,
    /// The exports object.
    pub exports: Cell<Option<ObjRef>>,
    /// Compiled code bound to this instance.
    pub compiled: RefCell<Option<Rc<dyn CompiledInstance>>>,
}

impl std::fmt::Debug for InstanceRt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstanceRt").finish_non_exhaustive()
    }
}

impl InstanceRt {
    pub(crate) fn trace(&self, mark: &mut dyn FnMut(&Value)) {
        for o in self.func_objs.borrow().iter().flatten() {
            mark(&Value::Object(*o));
        }
        for f in &self.imports {
            f.trace(mark);
        }
        for t in &self.tables {
            match t.obj.get() {
                Some(o) => mark(&Value::Object(o)),
                None => t.trace(mark),
            }
        }
        for m in &self.mems {
            if let Some(o) = m.obj.get() {
                mark(&Value::Object(o));
            }
            mark(&Value::Object(m.buffer.get()));
        }
        for g in &self.globals {
            match g.obj.get() {
                Some(o) => mark(&Value::Object(o)),
                None => g.trace(mark),
            }
        }
        for t in &self.tags {
            t.trace(mark);
        }
        for s in self.elems.borrow().iter() {
            for &bits in s.iter() {
                if let Some(v) = ref_object(bits) {
                    mark(&v);
                }
            }
        }
        if let Some(e) = self.exports.get() {
            mark(&Value::Object(e));
        }
    }

    /// Number of imported functions.
    pub fn num_imported_funcs(&self) -> u32 {
        self.imports.len() as u32
    }

    /// The function reference of function `f` (creating its Exported
    /// Function object on first use).
    pub fn func_ref(self: &Rc<Self>, vm: &mut Vm, f: u32) -> u64 {
        let n = self.imports.len() as u32;
        if f < n {
            let fi = self.imports[f as usize].clone();
            return ref_bits(Some(crate::jsapi::exported_function(vm, &fi)));
        }
        let i = (f - n) as usize;
        if let Some(o) = self.func_objs.borrow()[i] {
            return ref_bits(Some(o));
        }
        let fi = Rc::new(self.func_inst(f));
        let o = crate::jsapi::exported_function(vm, &fi);
        self.func_objs.borrow_mut()[i] = Some(o);
        ref_bits(Some(o))
    }

    /// A function instance for function `f` (a new one for defined
    /// functions: use [`InstanceRt::func_ref`] for identity).
    pub fn func_inst(self: &Rc<Self>, f: u32) -> FuncInst {
        let ti = self.module.module.funcs[f as usize] as usize;
        FuncInst {
            sig: self.module.sigs[ti],
            ty: self.module.canon_types[ti].clone(),
            kind: FuncKind::Wasm {
                inst: self.clone(),
                index: f,
            },
            js: Cell::new(None),
        }
    }

    /// The function instance of function `f`.
    pub fn func(self: &Rc<Self>, vm: &mut Vm, f: u32) -> Rc<FuncInst> {
        let n = self.imports.len() as u32;
        if f < n {
            return self.imports[f as usize].clone();
        }
        let bits = self.func_ref(vm, f);
        func_from_ref(vm, bits).expect("exported function")
    }
}

/// The JS object of reference `bits` (`None` for null and `i31`).
#[inline]
pub fn ref_object(bits: u64) -> Option<Value> {
    if bits == 0 || crate::gc::is_i31(bits) {
        None
    } else {
        Some(Value::Object(ObjRef::from_bits(bits - 1)))
    }
}

/// The reference bits of an object (`None`: null).
pub fn ref_bits(o: Option<ObjRef>) -> u64 {
    o.map_or(0, |o| o.to_bits().wrapping_add(1))
}

/// The function instance behind a function reference.
pub fn func_from_ref(vm: &Vm, bits: u64) -> Option<Rc<FuncInst>> {
    let Value::Object(o) = ref_object(bits)? else {
        return None;
    };
    crate::jsapi::func_of_exported(vm, o)
}

// ------------------------------------------------------- conversions

static EXTERN_BOX: HostClass = HostClass {
    name: "WebAssembly.externref",
    parent: None,
    exotic: None,
};

/// `ToJSValue` of the value in `slots` (one or two slots) of type `t`
/// (canonical).
pub fn to_js(vm: &mut Vm, t: ValType, slots: &[u64]) -> JsResult<Value> {
    let x = slots[0];
    Ok(match t {
        ValType::I32 => Value::Number(f64::from(x as u32 as i32)),
        ValType::I64 => Value::BigInt(Rc::new(BigInt::from_i64(x as i64))),
        ValType::F32 => Value::Number(f64::from(f32::from_bits(x as u32))),
        ValType::F64 => Value::Number(f64::from_bits(x)),
        ValType::V128 => return Err(vm.type_error("v128 values cannot be passed to JavaScript")),
        ValType::Ref(r) => {
            if crate::canon::top(r.heap) == HeapType::Exn {
                return Err(vm.type_error("exnref values cannot be passed to JavaScript"));
            }
            ref_to_js(vm, x)
        }
    })
}

/// The JS value of a reference (not an `exnref`).
pub fn ref_to_js(vm: &Vm, bits: u64) -> Value {
    if crate::gc::is_i31(bits) {
        return Value::Number(f64::from(crate::gc::i31_get_s(bits)));
    }
    match ref_object(bits) {
        None => Value::Null,
        Some(Value::Object(o)) => match vm.host_data(o) {
            Some(h) if std::ptr::eq(h.class, &EXTERN_BOX) => {
                h.slots.first().cloned().unwrap_or(Value::Undefined)
            }
            _ => Value::Object(o),
        },
        Some(v) => v,
    }
}

/// `ToWebAssemblyValue` of `v` as type `t` (canonical), into `out` (one or
/// two slots).
pub fn from_js(vm: &mut Vm, t: ValType, v: &Value, out: &mut [u64]) -> JsResult<()> {
    out[0] = match t {
        ValType::I32 => u64::from(vm.to_int32(v)? as u32),
        ValType::I64 => vm.to_bigint(v)?.to_i64_wrapping() as u64,
        ValType::F32 => u64::from((vm.to_number(v)? as f32).to_bits()),
        ValType::F64 => vm.to_number(v)?.to_bits(),
        ValType::V128 => return Err(vm.type_error("v128 values cannot be passed from JavaScript")),
        ValType::Ref(r) => ref_from_js(vm, r, v)?,
    };
    Ok(())
}

/// `ToWebAssemblyValue` of `v` as reference type `r` (canonical).
pub fn ref_from_js(vm: &mut Vm, r: crate::types::RefType, v: &Value) -> JsResult<u64> {
    if matches!(v, Value::Null) {
        if r.nullable {
            return Ok(0);
        }
        return Err(vm.type_error("null is not a valid value of a non-nullable reference type"));
    }
    let bits = match crate::canon::top(r.heap) {
        HeapType::Exn => {
            return Err(vm.type_error("exnref values cannot be passed from JavaScript"));
        }
        HeapType::Func => match v {
            Value::Object(o) if crate::jsapi::func_of_exported(vm, *o).is_some() => {
                ref_bits(Some(*o))
            }
            _ => return Err(vm.type_error("value is not an exported WebAssembly function")),
        },
        _ => extern_bits(vm, v),
    };
    if !crate::gc::ref_matches(vm, bits, r) {
        return Err(vm.type_error("value does not match the WebAssembly reference type"));
    }
    Ok(bits)
}

/// The `externref` (or `anyref`) of a JS value: numbers in the `i31`
/// range are `i31` references, objects themselves, other values boxed.
pub fn extern_bits(vm: &mut Vm, v: &Value) -> u64 {
    match v {
        Value::Null => 0,
        Value::Object(o) => ref_bits(Some(*o)),
        Value::Number(n) if crate::gc::i31_of_number(*n).is_some() => {
            crate::gc::i31_of_number(*n).unwrap_or(0)
        }
        _ => {
            let mut h = HostData::new(&EXTERN_BOX);
            h.slots.push(v.clone());
            let o = vm.alloc(JsObject::new(None, ObjectKind::Host(Box::new(h))));
            ref_bits(Some(o))
        }
    }
}

/// The default value of a type (`undefined` for `externref` when given by
/// JS is handled by the caller).
pub fn default_value(t: ValType) -> [u64; 2] {
    let _ = t;
    [0, 0]
}

// ------------------------------------------------------- instantiation

/// Most slots of an array this implementation allocates (1 GiB).
pub const MAX_ARRAY_SLOTS: u64 = 1 << 27;

/// Evaluates a constant expression of a module of `inst` (whose globals
/// before those the expression may read are initialized).
pub(crate) fn eval_const(
    vm: &mut Vm,
    inst: &Rc<InstanceRt>,
    e: &ConstExpr,
) -> Result<[u64; 2], Trap> {
    let m = &inst.module;
    let mut stack: Vec<[u64; 2]> = Vec::new();
    let pop = |stack: &mut Vec<[u64; 2]>| stack.pop().unwrap_or_default();
    for op in &e.ops {
        let v = match *op {
            ConstOp::I32(x) => [u64::from(x as u32), 0],
            ConstOp::I64(x) => [x as u64, 0],
            ConstOp::F32(x) => [u64::from(x), 0],
            ConstOp::F64(x) => [x, 0],
            ConstOp::V128(x) => [x as u64, (x >> 64) as u64],
            ConstOp::RefNull(_) => [0, 0],
            ConstOp::RefFunc(f) => [inst.func_ref(vm, f), 0],
            ConstOp::GlobalGet(g) => {
                let g = &inst.globals[g as usize];
                [g.lo.get(), g.hi.get()]
            }
            ConstOp::I32Add | ConstOp::I32Sub | ConstOp::I32Mul => {
                let b = pop(&mut stack)[0] as u32;
                let a = pop(&mut stack)[0] as u32;
                let r = match *op {
                    ConstOp::I32Add => a.wrapping_add(b),
                    ConstOp::I32Sub => a.wrapping_sub(b),
                    _ => a.wrapping_mul(b),
                };
                [u64::from(r), 0]
            }
            ConstOp::I64Add | ConstOp::I64Sub | ConstOp::I64Mul => {
                let b = pop(&mut stack)[0];
                let a = pop(&mut stack)[0];
                let r = match *op {
                    ConstOp::I64Add => a.wrapping_add(b),
                    ConstOp::I64Sub => a.wrapping_sub(b),
                    _ => a.wrapping_mul(b),
                };
                [r, 0]
            }
            ConstOp::StructNew(x) | ConstOp::StructNewDefault(x) => {
                let layout = m.layout(x).clone();
                let mut data = vec![0u64; layout.slots as usize];
                if matches!(op, ConstOp::StructNew(_)) {
                    let n = layout.fields.len();
                    let vals = stack.split_off(stack.len().saturating_sub(n));
                    for (i, v) in vals.iter().enumerate() {
                        crate::gc::store(
                            &mut data,
                            layout.offsets[i] as usize,
                            layout.fields[i].storage,
                            v,
                        );
                    }
                }
                [crate::gc::alloc(vm, layout, data), 0]
            }
            ConstOp::ArrayNew(x) | ConstOp::ArrayNewDefault(x) => {
                let layout = m.layout(x).clone();
                let n = u64::from(pop(&mut stack)[0] as u32);
                let v = if matches!(op, ConstOp::ArrayNew(_)) {
                    pop(&mut stack)
                } else {
                    [0, 0]
                };
                let data = crate::gc::filled(&layout, v, n)?;
                [crate::gc::alloc(vm, layout, data), 0]
            }
            ConstOp::ArrayNewFixed(x, n) => {
                let layout = m.layout(x).clone();
                let vals = stack.split_off(stack.len().saturating_sub(n as usize));
                let es = layout.slots as usize;
                let mut data = vec![0u64; vals.len() * es];
                for (i, v) in vals.iter().enumerate() {
                    crate::gc::store(&mut data, i * es, layout.fields[0].storage, v);
                }
                [crate::gc::alloc(vm, layout, data), 0]
            }
            ConstOp::RefI31 => [crate::gc::i31_bits(pop(&mut stack)[0] as u32), 0],
            ConstOp::AnyConvertExtern | ConstOp::ExternConvertAny => pop(&mut stack),
        };
        stack.push(v);
    }
    Ok(stack.pop().unwrap_or_default())
}

/// A failure of instantiation.
#[derive(Debug, Clone)]
pub enum InstantiateError {
    /// A resource could not be allocated (`RangeError`).
    Resource(&'static str),
    /// Execution trapped or threw (element/data initialization, start).
    Exit(Exit),
}

impl From<Exit> for InstantiateError {
    fn from(e: Exit) -> Self {
        InstantiateError::Exit(e)
    }
}

/// Instantiates `module` with resolved, type-checked `imports` (in import
/// order). Creates the instance's anchor and the JS objects of its
/// memories, tables and globals, initializes tables and memories and runs
/// the start function.
pub fn instantiate(
    vm: &mut Vm,
    module: &Rc<ModuleRt>,
    imports: Vec<ExternVal>,
) -> Result<Rc<InstanceRt>, InstantiateError> {
    let m = &module.module;
    let mut funcs = Vec::new();
    let mut tables = Vec::new();
    let mut mems = Vec::new();
    let mut globals = Vec::new();
    let mut tags = Vec::new();
    for v in imports {
        match v {
            ExternVal::Func(f) => funcs.push(f),
            ExternVal::Table(t) => tables.push(t),
            ExternVal::Memory(x) => mems.push(x),
            ExternVal::Global(g) => globals.push(g),
            ExternVal::Tag(t) => tags.push(t),
        }
    }
    for &t in &m.tags[m.imported_tags as usize..] {
        tags.push(Rc::new(TagInst::with_sig(
            module.canon_types[t as usize].clone(),
            module.sigs[t as usize],
        )));
    }
    let mut defined_tables = Vec::new();
    for (i, t) in m.tables[m.imported_tables as usize..].iter().enumerate() {
        let ty = TableType {
            elem: module.canon_val(t.elem),
            limits: t.limits,
        };
        let ti = TableInst::new(&ty, 0).ok_or(InstantiateError::Resource("table too large"))?;
        let ti = Rc::new(ti);
        crate::jsapi::table_object(vm, &ti, None);
        tables.push(ti.clone());
        defined_tables.push((ti, m.table_inits.get(i).cloned().flatten()));
    }
    for t in &m.mems[m.imported_mems as usize..] {
        let mi = MemoryInst::new(vm, t)
            .ok_or(InstantiateError::Resource("could not allocate memory"))?;
        let mi = Rc::new(mi);
        crate::jsapi::memory_object(vm, &mi, None);
        mems.push(mi);
    }
    // Globals: created here, initialized (in order) once the instance
    // exists (their initializers may create function references).
    let ndefined_globals = m.globals.len() - m.imported_globals as usize;
    let mut defined_globals = Vec::with_capacity(ndefined_globals);
    for gt in &m.globals[m.imported_globals as usize..] {
        let ty = GlobalType {
            ty: module.canon_val(gt.ty),
            mutable: gt.mutable,
        };
        let g = Rc::new(GlobalInst::new(ty, [0, 0]));
        globals.push(g.clone());
        defined_globals.push(g);
    }
    let ndefined = module.code.len();
    let inst = Rc::new(InstanceRt {
        module: module.clone(),
        imports: funcs,
        func_objs: RefCell::new(vec![None; ndefined]),
        tables,
        mems,
        globals,
        tags,
        elems: RefCell::new(Vec::new()),
        datas: RefCell::new(Vec::new()),
        anchor: Cell::new(None),
        exports: Cell::new(None),
        compiled: RefCell::new(None),
    });
    crate::jsapi::instance_anchor(vm, &inst);
    for (i, g) in defined_globals.iter().enumerate() {
        let v = eval_const(vm, &inst, &m.global_inits[i])?;
        g.lo.set(v[0]);
        g.hi.set(v[1]);
        crate::jsapi::global_object(vm, g, None);
    }
    for (t, init) in &defined_tables {
        if let Some(e) = init {
            let v = eval_const(vm, &inst, e)?[0];
            t.elems.borrow_mut().fill(v);
        }
    }
    // Evaluate element segments.
    let mut elems = Vec::with_capacity(m.elems.len());
    for s in &m.elems {
        let mut items = Vec::with_capacity(s.items.len());
        for e in &s.items {
            items.push(eval_const(vm, &inst, e)?[0]);
        }
        elems.push(Rc::<[u64]>::from(items));
    }
    *inst.elems.borrow_mut() = elems;
    *inst.datas.borrow_mut() = m
        .datas
        .iter()
        .map(|d| Rc::<[u8]>::from(d.bytes.as_slice()))
        .collect();
    if let Some(c) = &module.compiled {
        *inst.compiled.borrow_mut() = Some(Rc::from(c.instantiate(&inst)));
    }
    // Active element segments, then data segments, in order; each is
    // dropped after use.
    for (i, s) in m.elems.iter().enumerate() {
        match &s.mode {
            ElemMode::Active { table, offset } => {
                let off = eval_const(vm, &inst, offset)?[0];
                let off = if m.tables[*table as usize].limits.is64 {
                    off
                } else {
                    off & 0xFFFF_FFFF
                };
                let n = inst.elems.borrow()[i].len() as u32;
                table_init(&inst, *table, i as u32, off, 0, n)?;
                inst.elems.borrow_mut()[i] = Rc::from([]);
            }
            ElemMode::Declarative => {
                inst.elems.borrow_mut()[i] = Rc::from([]);
            }
            ElemMode::Passive => {}
        }
    }
    for (i, d) in m.datas.iter().enumerate() {
        if let Some((mem, offset)) = &d.active {
            let off = eval_const(vm, &inst, offset)?[0];
            let off = if m.mems[*mem as usize].limits.is64 {
                off
            } else {
                off & 0xFFFF_FFFF
            };
            let mem = inst.mems[*mem as usize].clone();
            let mut bytes = mem.take_bytes(vm);
            let r = memory_init(
                &bytes_of(&inst, i),
                bytes.get_mut().unwrap_or_default(),
                off,
                0,
                d.bytes.len() as u32,
            );
            mem.put_bytes(vm, bytes);
            r?;
            inst.datas.borrow_mut()[i] = Rc::from([]);
        }
    }
    if let Some(s) = m.start {
        let f = inst.func(vm, s);
        call_func(vm, &f, &mut [])?;
    }
    Ok(inst)
}

fn bytes_of(inst: &InstanceRt, seg: usize) -> Rc<[u8]> {
    inst.datas.borrow()[seg].clone()
}

/// `table.init`: copies `n` elements of segment `seg` from `src` to table
/// `tab` at `dst`.
pub fn table_init(
    inst: &InstanceRt,
    tab: u32,
    seg: u32,
    dst: u64,
    src: u32,
    n: u32,
) -> Result<(), Trap> {
    let seg = inst.elems.borrow()[seg as usize].clone();
    let t = &inst.tables[tab as usize];
    let mut e = t.elems.borrow_mut();
    let (Some(src), Some(dst)) = (
        crate::interp::span(u64::from(src), u64::from(n), seg.len()),
        crate::interp::span(dst, u64::from(n), e.len()),
    ) else {
        return Err(Trap::TableOutOfBounds);
    };
    let n = n as usize;
    e[dst..dst + n].copy_from_slice(&seg[src..src + n]);
    Ok(())
}

/// `table.copy`: copies `n` elements of table `st` from `src` to table `dt`
/// at `dst`.
pub fn table_copy(
    inst: &InstanceRt,
    dt: u32,
    st: u32,
    dst: u64,
    src: u64,
    n: u64,
) -> Result<(), Trap> {
    let (td, ts) = (&inst.tables[dt as usize], &inst.tables[st as usize]);
    let span = crate::interp::span;
    if Rc::ptr_eq(td, ts) {
        let mut e = td.elems.borrow_mut();
        let (Some(d), Some(s)) = (span(dst, n, e.len()), span(src, n, e.len())) else {
            return Err(Trap::TableOutOfBounds);
        };
        e.copy_within(s..s + n as usize, d);
    } else {
        let mut e = td.elems.borrow_mut();
        let f = ts.elems.borrow();
        let (Some(d), Some(s)) = (span(dst, n, e.len()), span(src, n, f.len())) else {
            return Err(Trap::TableOutOfBounds);
        };
        e[d..d + n as usize].copy_from_slice(&f[s..s + n as usize]);
    }
    Ok(())
}

/// `memory.init` into `mem` (the memory's bytes).
pub fn memory_init(seg: &[u8], mem: &mut [u8], dst: u64, src: u32, n: u32) -> Result<(), Trap> {
    let (Some(src), Some(dst)) = (
        crate::interp::span(u64::from(src), u64::from(n), seg.len()),
        crate::interp::span(dst, u64::from(n), mem.len()),
    ) else {
        return Err(Trap::MemoryOutOfBounds);
    };
    let n = n as usize;
    mem[dst..dst + n].copy_from_slice(&seg[src..src + n]);
    Ok(())
}

// ----------------------------------------------------------------- calls

/// Instructions between two charges of the VM's step budget.
pub const FUEL: i32 = 10_000;

/// Charges `n` steps and checks for interrupts (slow-script stop).
pub fn safepoint(vm: &mut Vm, n: u64) -> Result<(), Exit> {
    vm.tick(n).map_err(Exit::Throw)
}

/// Runs defined function `index` of `inst` in the interpreter (for a
/// compiled tier that has no code for it after all).
pub fn run_interpreted(
    vm: &mut Vm,
    inst: &Rc<InstanceRt>,
    index: u32,
    slots: &mut [u64],
) -> Result<(), Exit> {
    crate::interp::run(vm, inst, index, slots)
}

/// Calls function `f` with arguments in `slots` (which must have room for
/// the results; they replace the arguments).
pub fn call_func(vm: &mut Vm, f: &Rc<FuncInst>, slots: &mut [u64]) -> Result<(), Exit> {
    match &f.kind {
        FuncKind::Host { callable } => {
            let callable = callable.clone();
            call_host(vm, &callable, &f.ty, slots)
        }
        FuncKind::Wasm { inst, index } => {
            let defined = index - inst.num_imported_funcs();
            if inst.module.compiled_mask[defined as usize] {
                let c = inst.compiled.borrow().clone();
                if let Some(c) = c {
                    return c.call(vm, inst, defined, slots);
                }
            }
            crate::interp::run(vm, inst, defined, slots)
        }
    }
}

/// [`call_func`] by a caller that has just checked the VM's stack
/// (`Vm::check_stack`): compiled JavaScript calling an export directly.
pub fn call_func_checked(vm: &mut Vm, f: &Rc<FuncInst>, slots: &mut [u64]) -> Result<(), Exit> {
    if let FuncKind::Wasm { inst, index } = &f.kind {
        let defined = index - inst.num_imported_funcs();
        if inst.module.compiled_mask[defined as usize] {
            let c = inst.compiled.borrow().clone();
            if let Some(c) = c {
                return c.call_checked(vm, inst, defined, slots);
            }
        }
    }
    call_func(vm, f, slots)
}

/// Calls a JS function with WebAssembly arguments of type `ty` in `slots`,
/// converting the results back into `slots`.
pub fn call_host(
    vm: &mut Vm,
    callable: &Value,
    ty: &FuncType,
    slots: &mut [u64],
) -> Result<(), Exit> {
    let mut args = Vec::with_capacity(ty.params.len());
    let mut i = 0;
    for &t in ty.params.iter() {
        args.push(to_js(vm, t, &slots[i..])?);
        i += t.slots() as usize;
    }
    let r = vm.call(callable, Value::Undefined, &args)?;
    vm.root(&r);
    match ty.results.len() {
        0 => {}
        1 => from_js(vm, ty.results[0], &r, slots)?,
        n => {
            let list = vm.iterate_to_list(&r)?;
            for v in &list {
                vm.root(v);
            }
            if list.len() != n {
                return Err(Exit::Throw(
                    vm.type_error("the function returned the wrong number of results"),
                ));
            }
            let mut out = vec![0u64; ty.result_slots() as usize];
            let mut j = 0;
            for (k, &t) in ty.results.iter().enumerate() {
                from_js(vm, t, &list[k], &mut out[j..])?;
                j += t.slots() as usize;
            }
            slots[..out.len()].copy_from_slice(&out);
        }
    }
    Ok(())
}

/// Whether a throw is a halt (not catchable).
pub fn is_halt(t: &Throw) -> Option<Halt> {
    match t {
        Throw::Halt(h) => Some(*h),
        Throw::Value(_) => None,
    }
}

/// Builds the exported name list used by `Module.exports`.
pub fn export_kinds(m: &Module) -> Vec<(String, ExternKind)> {
    m.exports.iter().map(|e| (e.name.clone(), e.kind)).collect()
}

/// A payload tracing a shared runtime object.
pub(crate) type TraceFn<T> = fn(&T, &mut dyn FnMut(&Value));

/// A payload tracing a shared runtime object.
pub(crate) struct Traced<T>(pub(crate) Rc<T>, pub(crate) TraceFn<T>);

impl<T> std::fmt::Debug for Traced<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Traced")
    }
}

impl<T: 'static> HostPayload for Traced<T> {
    fn trace(&self, mark: &mut dyn FnMut(&Value)) {
        (self.1)(&self.0, mark);
    }

    // Tables, globals, instances and function instances are shared `Rc`s
    // whose references change through `Cell`/`RefCell` (from JS, the
    // interpreter and compiled code), out of the write barrier's sight.
    fn rescan_always(&self) -> bool {
        true
    }
}

impl From<Trap> for InstantiateError {
    fn from(t: Trap) -> Self {
        InstantiateError::Exit(Exit::Trap(t))
    }
}

/// Import subtyping of limits: `actual` matches `expected`.
pub fn limits_match(actual: &crate::types::Limits, expected: &crate::types::Limits) -> bool {
    if actual.min < expected.min {
        return false;
    }
    match (expected.max, actual.max) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(e), Some(a)) => a <= e,
    }
}

/// Import subtyping of global types: `actual` (canonical) matches
/// `expected` (of a module with canonical ids `canon`).
pub fn global_matches(actual: &GlobalType, expected: &GlobalType, canon: &[u32]) -> bool {
    let e = crate::canon::canon_val(expected.ty, canon);
    actual.mutable == expected.mutable
        && if actual.mutable {
            actual.ty == e
        } else {
            crate::canon::val_sub(actual.ty, e)
        }
}

/// Whether external value `v` matches import `desc` of `m` (`Err` with the
/// reason if not).
pub fn extern_matches(
    vm: &Vm,
    m: &Module,
    desc: &crate::decode::ImportDesc,
    v: &ExternVal,
) -> Result<(), &'static str> {
    use crate::decode::ImportDesc;
    match (desc, v) {
        (ImportDesc::Func(t), ExternVal::Func(f)) => {
            if sig_matches(f.sig, m.canon[*t as usize]) {
                Ok(())
            } else {
                Err("function signature mismatch")
            }
        }
        (ImportDesc::Table(tt), ExternVal::Table(t)) => {
            let a = t.ty();
            if a.elem == crate::canon::canon_val(tt.elem, &m.canon)
                && a.limits.is64 == tt.limits.is64
                && limits_match(&a.limits, &tt.limits)
            {
                Ok(())
            } else {
                Err("table type mismatch")
            }
        }
        (ImportDesc::Memory(mt), ExternVal::Memory(x)) => {
            if x.is64 == mt.limits.is64 && limits_match(&x.ty(vm).limits, &mt.limits) {
                Ok(())
            } else {
                Err("memory size mismatch")
            }
        }
        (ImportDesc::Global(gt), ExternVal::Global(g)) => {
            if global_matches(&g.ty, gt, &m.canon) {
                Ok(())
            } else {
                Err("global type mismatch")
            }
        }
        (ImportDesc::Tag(t), ExternVal::Tag(x)) => {
            if x.sig == m.canon[*t as usize] {
                Ok(())
            } else {
                Err("incompatible import type")
            }
        }
        _ => Err("incompatible import type"),
    }
}
