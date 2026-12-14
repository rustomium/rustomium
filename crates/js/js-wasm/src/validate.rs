//! Validation ([§3](https://webassembly.github.io/spec/core/valid/index.html))
//! of a decoded module, compiling each function body to the internal code
//! of [`crate::ir`] on the way.
//!
//! Function bodies are checked with the algorithm of the specification's
//! appendix (an operand stack of types, a control stack of frames, an
//! "unreachable" flag making the stack polymorphic). While checking, every
//! operand gets a fixed frame slot (its stack height) and the instruction
//! is emitted as an operation on slots. `local.get` is folded into its
//! consumer (the operand refers to the local's slot directly until the
//! local is written or control flow merges), and an operation followed by
//! `local.set` / `local.tee` writes the local directly.

use std::collections::HashSet;

use crate::canon;
use crate::decode::{
    CompileError, ConstExpr, ConstOp, ElemMode, ExternKind, ImportDesc, Module, Reader, Result, err,
};
use crate::ir::{
    BinOp, Catch, Ext, FuncCode, Handler, IndirectSite, LoadKind, Op, RETURN, StoreKind, UnOp,
};
use crate::types::{
    CompositeType, FieldType, FuncType, HeapType, Limits, MAX_PAGES, MAX_PAGES64, RefType,
    StorageType, ValType,
};

/// Validates the type section and registers its types ([`canon`]),
/// setting [`Module::canon`].
fn types(m: &mut Module) -> Result<()> {
    let mut ids: Vec<u32> = Vec::with_capacity(m.sub_types.len());
    for &(start, len) in &m.rec_groups {
        let end = start + len;
        for i in start..end {
            let mut st = m.sub_types[i as usize].clone();
            let mut bad = false;
            st.for_each_type(&mut |t| {
                if let ValType::Ref(RefType {
                    heap: HeapType::Concrete(x),
                    ..
                }) = *t
                    && x.get() >= end
                {
                    bad = true;
                }
            });
            if bad || st.supertype.is_some_and(|s| s >= i) {
                return err(0, "unknown type");
            }
        }
        let base = canon::register_group(&m.sub_types[start as usize..end as usize], start, &ids);
        if base + len > canon::MAX_ID {
            return err(0, "too many types");
        }
        ids.extend(base..base + len);
        for id in base..base + len {
            let sub = canon::sub_type(id);
            if let Some(sup) = sub.supertype {
                let sd = canon::sub_type(sup);
                if sd.is_final || !canon::composite_sub(&sub.composite, &sd.composite) {
                    return err(0, "sub type does not match super type");
                }
            }
        }
    }
    m.canon = ids;
    Ok(())
}

/// Checks that the type indices in `t` exist.
fn val_type_ok(m: &Module, t: ValType) -> Result<()> {
    match t {
        ValType::Ref(RefType {
            heap: HeapType::Concrete(x),
            ..
        }) if x.get() as usize >= m.sub_types.len() => err(0, "unknown type"),
        _ => Ok(()),
    }
}

/// Whether type index `t` is a function type.
fn is_func_type(m: &Module, t: u32) -> bool {
    m.sub_types
        .get(t as usize)
        .is_some_and(|s| s.func().is_some())
}

/// Value subtyping in module `m`.
pub(crate) fn matches(m: &Module, a: ValType, b: ValType) -> bool {
    a == b || canon::val_sub(canon::canon_val(a, &m.canon), canon::canon_val(b, &m.canon))
}

/// Validates `m` and compiles its function bodies.
pub fn validate(m: &mut Module) -> Result<Vec<FuncCode>> {
    types(m)?;
    let m: &Module = m;
    for imp in &m.imports {
        match &imp.desc {
            ImportDesc::Func(t) if !is_func_type(m, *t) => return err(0, "unknown type"),
            ImportDesc::Table(t) => {
                val_type_ok(m, t.elem)?;
                table_limits(&t.limits)?;
            }
            ImportDesc::Memory(t) => mem_limits(&t.limits)?,
            ImportDesc::Global(g) => val_type_ok(m, g.ty)?,
            ImportDesc::Tag(t) => tag_type(m, *t)?,
            _ => {}
        }
    }
    for &t in &m.tags[m.imported_tags as usize..] {
        tag_type(m, t)?;
    }
    for &t in &m.funcs[m.imported_funcs as usize..] {
        if !is_func_type(m, t) {
            return err(0, "unknown type");
        }
    }
    for g in &m.globals[m.imported_globals as usize..] {
        val_type_ok(m, g.ty)?;
    }
    for s in &m.elems {
        val_type_ok(m, s.ty)?;
    }
    for b in &m.bodies {
        for t in &b.locals {
            val_type_ok(m, *t)?;
        }
    }
    for (i, t) in m.tables[m.imported_tables as usize..].iter().enumerate() {
        val_type_ok(m, t.elem)?;
        table_limits(&t.limits)?;
        match m.table_inits.get(i).and_then(Option::as_ref) {
            Some(e) => const_expr(m, e, t.elem, m.imported_globals)?,
            None => {
                if !t.elem.defaultable() {
                    return err(0, "type mismatch");
                }
            }
        }
    }
    for t in &m.mems[m.imported_mems as usize..] {
        mem_limits(&t.limits)?;
    }
    // C.refs: functions referenced outside function bodies.
    let mut refs: HashSet<u32> = HashSet::new();
    let mut note_refs = |e: &ConstExpr| {
        for op in &e.ops {
            if let ConstOp::RefFunc(f) = op {
                refs.insert(*f);
            }
        }
    };
    for e in &m.global_inits {
        note_refs(e);
    }
    for e in m.table_inits.iter().flatten() {
        note_refs(e);
    }
    for s in &m.elems {
        for e in &s.items {
            note_refs(e);
        }
    }
    for e in &m.exports {
        if e.kind == ExternKind::Func {
            refs.insert(e.index);
        }
    }
    let nfuncs = m.funcs.len() as u32;
    let nglobals = m.globals.len() as u32;
    for (i, init) in m.global_inits.iter().enumerate() {
        let gi = m.imported_globals + i as u32;
        let ty = m.globals[gi as usize].ty;
        const_expr(m, init, ty, gi)?;
    }
    let mut names = HashSet::new();
    for e in &m.exports {
        let ok = match e.kind {
            ExternKind::Func => e.index < nfuncs,
            ExternKind::Table => (e.index as usize) < m.tables.len(),
            ExternKind::Memory => (e.index as usize) < m.mems.len(),
            ExternKind::Global => e.index < nglobals,
            ExternKind::Tag => (e.index as usize) < m.tags.len(),
        };
        if !ok {
            return err(
                0,
                match e.kind {
                    ExternKind::Func => "unknown function",
                    ExternKind::Table => "unknown table",
                    ExternKind::Memory => "unknown memory",
                    ExternKind::Global => "unknown global",
                    ExternKind::Tag => "unknown tag",
                },
            );
        }
        if !names.insert(e.name.as_str()) {
            return err(0, "duplicate export name");
        }
    }
    if let Some(s) = m.start {
        match m.func_type(s) {
            None => return err(0, "unknown function"),
            Some(t) if !t.params.is_empty() || !t.results.is_empty() => {
                return err(0, "start function");
            }
            _ => {}
        }
    }
    for s in &m.elems {
        for e in &s.items {
            const_expr(m, e, s.ty, nglobals)?;
        }
        if let ElemMode::Active { table, offset } = &s.mode {
            let Some(t) = m.tables.get(*table as usize) else {
                return err(offset.offset, "unknown table");
            };
            if !matches(m, s.ty, t.elem) {
                return err(offset.offset, "type mismatch");
            }
            const_expr(m, offset, t.limits.addr_type(), nglobals)?;
        }
    }
    for d in &m.datas {
        if let Some((mem, offset)) = &d.active {
            let Some(mt) = m.mems.get(*mem as usize) else {
                return err(offset.offset, "unknown memory");
            };
            const_expr(m, offset, mt.limits.addr_type(), nglobals)?;
        }
    }
    let mut out = Vec::with_capacity(m.bodies.len());
    for (i, body) in m.bodies.iter().enumerate() {
        let f = m.imported_funcs + i as u32;
        let ty = m.funcs[f as usize];
        let mut c = FuncCompiler::new(m, &refs, ty, &body.locals);
        let mut r = Reader::new(&body.code, body.offset);
        c.run(&mut r)?;
        out.push(c.finish());
    }
    Ok(out)
}

/// Checks a tag's type index: a function type without results.
fn tag_type(m: &Module, t: u32) -> Result<()> {
    if !is_func_type(m, t) {
        return err(0, "unknown type");
    }
    match m.types.get(t as usize) {
        None => err(0, "unknown type"),
        Some(ft) if !ft.results.is_empty() => err(0, "non-empty tag result type"),
        Some(_) => Ok(()),
    }
}

fn table_limits(l: &Limits) -> Result<()> {
    if l.shared {
        return err(0, "tables cannot be shared");
    }
    if let Some(max) = l.max
        && l.min > max
    {
        return err(0, "size minimum must not be greater than maximum");
    }
    Ok(())
}

fn mem_limits(l: &Limits) -> Result<()> {
    let most = if l.is64 { MAX_PAGES64 } else { MAX_PAGES };
    if l.min > most || l.max.is_some_and(|m| m > most) {
        return err(
            0,
            if l.is64 {
                "memory size must be at most 2^48 pages"
            } else {
                "memory size must be at most 65536 pages (4GiB)"
            },
        );
    }
    if let Some(max) = l.max
        && l.min > max
    {
        return err(0, "size minimum must not be greater than maximum");
    }
    if l.shared {
        return err(0, "shared memories are not supported");
    }
    Ok(())
}

/// Validates a constant expression of type `ty` that may read the globals
/// `0..globals` (immutable ones only).
pub(crate) fn const_expr(m: &Module, e: &ConstExpr, ty: ValType, globals: u32) -> Result<()> {
    let mut stack: Vec<ValType> = Vec::new();
    let at = e.offset;
    let pop = |stack: &mut Vec<ValType>, t: ValType| -> Result<()> {
        match stack.pop() {
            Some(x) if matches(m, x, t) => Ok(()),
            _ => err(at, "type mismatch"),
        }
    };
    let i32 = ValType::I32;
    for op in &e.ops {
        match *op {
            ConstOp::I32(_) => stack.push(ValType::I32),
            ConstOp::I64(_) => stack.push(ValType::I64),
            ConstOp::F32(_) => stack.push(ValType::F32),
            ConstOp::F64(_) => stack.push(ValType::F64),
            ConstOp::V128(_) => stack.push(ValType::V128),
            ConstOp::RefNull(h) => {
                let t = ValType::Ref(RefType::null(h));
                val_type_ok(m, t)?;
                stack.push(t);
            }
            ConstOp::RefFunc(f) => {
                let Some(&ti) = m.funcs.get(f as usize) else {
                    return err(at, "unknown function");
                };
                stack.push(ValType::Ref(RefType::non_null(HeapType::concrete(ti))));
            }
            ConstOp::GlobalGet(g) => {
                let Some(gt) = m.globals.get(g as usize) else {
                    return err(at, "unknown global");
                };
                if g >= globals {
                    return err(at, "unknown global");
                }
                if gt.mutable {
                    return err(at, "constant expression required");
                }
                stack.push(gt.ty);
            }
            ConstOp::I32Add | ConstOp::I32Sub | ConstOp::I32Mul => {
                for _ in 0..2 {
                    if stack.pop() != Some(ValType::I32) {
                        return err(at, "type mismatch");
                    }
                }
                stack.push(ValType::I32);
            }
            ConstOp::I64Add | ConstOp::I64Sub | ConstOp::I64Mul => {
                for _ in 0..2 {
                    if stack.pop() != Some(ValType::I64) {
                        return err(at, "type mismatch");
                    }
                }
                stack.push(ValType::I64);
            }
            ConstOp::StructNew(x) | ConstOp::StructNewDefault(x) => {
                let Some(CompositeType::Struct(fields)) =
                    m.sub_types.get(x as usize).map(|s| &s.composite)
                else {
                    return err(at, "unknown type");
                };
                if matches!(op, ConstOp::StructNew(_)) {
                    for f in fields.iter().rev() {
                        pop(&mut stack, f.storage.unpacked())?;
                    }
                } else if fields.iter().any(|f| !f.storage.unpacked().defaultable()) {
                    return err(at, "type mismatch");
                }
                stack.push(ValType::Ref(RefType::non_null(HeapType::concrete(x))));
            }
            ConstOp::ArrayNew(x) | ConstOp::ArrayNewDefault(x) | ConstOp::ArrayNewFixed(x, _) => {
                let Some(CompositeType::Array(f)) =
                    m.sub_types.get(x as usize).map(|s| &s.composite)
                else {
                    return err(at, "unknown type");
                };
                let et = f.storage.unpacked();
                match *op {
                    ConstOp::ArrayNew(_) => {
                        pop(&mut stack, i32)?;
                        pop(&mut stack, et)?;
                    }
                    ConstOp::ArrayNewDefault(_) => {
                        pop(&mut stack, i32)?;
                        if !et.defaultable() {
                            return err(at, "type mismatch");
                        }
                    }
                    ConstOp::ArrayNewFixed(_, n) => {
                        for _ in 0..n {
                            pop(&mut stack, et)?;
                        }
                    }
                    _ => {}
                }
                stack.push(ValType::Ref(RefType::non_null(HeapType::concrete(x))));
            }
            ConstOp::RefI31 => {
                pop(&mut stack, i32)?;
                stack.push(ValType::Ref(RefType::non_null(HeapType::I31)));
            }
            ConstOp::AnyConvertExtern | ConstOp::ExternConvertAny => {
                let (from, to) = if matches!(op, ConstOp::AnyConvertExtern) {
                    (HeapType::Extern, HeapType::Any)
                } else {
                    (HeapType::Any, HeapType::Extern)
                };
                let nullable = match stack.pop() {
                    Some(t @ ValType::Ref(r))
                        if matches(m, t, ValType::Ref(RefType::null(from))) =>
                    {
                        r.nullable
                    }
                    _ => return err(at, "type mismatch"),
                };
                stack.push(ValType::Ref(RefType { nullable, heap: to }));
            }
        }
    }
    if stack.len() != 1 || !matches(m, stack[0], ty) {
        return err(at, "type mismatch");
    }
    Ok(())
}

// ------------------------------------------------------------- functions

/// An operand: its type (`None`: unknown, in unreachable code), its fixed
/// slot and where its value currently is (`src`: the slot, or the slot of
/// a local it was read from and not yet copied).
#[derive(Debug, Clone, Copy)]
struct Opnd {
    ty: Option<ValType>,
    slot: u32,
    src: u32,
}

impl Opnd {
    fn width(&self) -> u32 {
        self.ty.map_or(1, ValType::slots)
    }
}

/// Operands popped for a label, with the label's types (what a branch
/// that may not be taken leaves: the operands as the label's types, not
/// their own subtypes).
fn retyped(vals: &[Opnd], types: &[ValType]) -> Vec<Opnd> {
    vals.iter()
        .zip(types)
        .map(|(o, &t)| Opnd { ty: Some(t), ..*o })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Func,
    Block,
    Loop,
    If,
    Else,
    /// `try_table`.
    TryTable,
    /// Legacy `try`, in its body.
    Try,
    /// Legacy `try`, in a `catch` / `catch_all` body.
    Catch,
    CatchAll,
}

#[derive(Debug, Clone, Copy)]
enum Fixup {
    /// The `to` of a jump op.
    Op(usize),
    /// An entry of a jump table.
    Table(u32, u32),
    /// The `to` of a `catch` clause (handler, clause).
    Catch(u32, u32),
}

/// Marks a slot of its own of a legacy `catch` (holding the caught
/// exception for `rethrow`), numbered from 0: these slots are placed after
/// the operand stack once its size is known ([`FuncCompiler::finish`]).
const HIDDEN: u32 = 0x4000_0000;

#[derive(Debug)]
struct Ctrl {
    kind: Kind,
    params: Box<[ValType]>,
    results: Box<[ValType]>,
    /// Operand stack length at entry (below the parameters).
    height: usize,
    /// Slot of the first parameter / result.
    base: u32,
    unreachable: bool,
    /// Code of the frame is never executed (nothing is emitted).
    dead: bool,
    /// Loops: the op index of the loop header.
    start: u32,
    fixups: Vec<Fixup>,
    /// `if`: the jump to the `else` arm.
    else_fixup: Option<usize>,
    /// `try_table`, legacy `try`: the handler (index in
    /// [`FuncCode::handlers`]) if the code is live.
    handler: Option<u32>,
    /// Legacy `catch` bodies: the slot of the caught exception
    /// ([`HIDDEN`]).
    exn: Option<u32>,
    /// Length of [`FuncCompiler::init_stack`] at entry.
    init_height: usize,
}

impl Ctrl {
    fn label_types(&self) -> &[ValType] {
        if self.kind == Kind::Loop {
            &self.params
        } else {
            &self.results
        }
    }
}

struct FuncCompiler<'a> {
    m: &'a Module,
    refs: &'a HashSet<u32>,
    code: FuncCode,
    local_off: Vec<u32>,
    vals: Vec<Opnd>,
    ctrls: Vec<Ctrl>,
    /// The last op, if it writes exactly one value to this slot.
    last_def: Option<(usize, u32)>,
    /// Op index that is a jump target (no peephole across it).
    label_at: usize,
    /// Reference maps already created.
    refmap_index: std::collections::HashMap<Box<[u32]>, u32>,
    ref_locals: Vec<u32>,
    offset: usize,
    /// Slots of legacy `catch` bodies allocated (see [`HIDDEN`]).
    hidden: u32,
    /// Whether each local is initialized (non-defaultable locals must be
    /// set before they are read).
    local_init: Vec<bool>,
    /// Non-defaultable locals set in the open blocks, in order (a block's
    /// end forgets those it set).
    init_stack: Vec<u32>,
}

type BlockTy = (Box<[ValType]>, Box<[ValType]>);

impl<'a> FuncCompiler<'a> {
    fn new(m: &'a Module, refs: &'a HashSet<u32>, ty: u32, locals: &[ValType]) -> Self {
        let ft = &m.types[ty as usize];
        let mut all: Vec<ValType> = ft.params.to_vec();
        all.extend_from_slice(locals);
        let mut code = FuncCode {
            ty,
            locals: all,
            ..FuncCode::default()
        };
        code.refmaps.push(Box::new([]));
        let local_off = code.local_offsets();
        code.param_slots = ft.param_slots();
        code.local_slots = code.locals.iter().map(|t| t.slots()).sum();
        code.frame_slots = code.local_slots.max(ft.result_slots());
        code.uses_refs = ft
            .params
            .iter()
            .chain(ft.results.iter())
            .any(|t| t.is_ref())
            || locals.iter().any(|t| t.is_ref());
        code.uses_simd = ft
            .params
            .iter()
            .chain(ft.results.iter())
            .chain(locals.iter())
            .any(|t| *t == ValType::V128);
        let ref_locals = code
            .locals
            .iter()
            .zip(&local_off)
            .filter(|(t, _)| t.is_ref())
            .map(|(_, o)| *o)
            .collect();
        let base = code.local_slots;
        let np = ft.params.len();
        let local_init = code
            .locals
            .iter()
            .enumerate()
            .map(|(i, t)| i < np || t.defaultable())
            .collect();
        let mut c = FuncCompiler {
            m,
            refs,
            code,
            local_off,
            vals: Vec::new(),
            ctrls: Vec::new(),
            last_def: None,
            label_at: usize::MAX,
            refmap_index: Default::default(),
            ref_locals,
            offset: 0,
            hidden: 0,
            local_init,
            init_stack: Vec::new(),
        };
        c.ctrls.push(Ctrl {
            kind: Kind::Func,
            params: Box::new([]),
            results: ft.results.clone(),
            height: 0,
            base,
            unreachable: false,
            dead: false,
            start: 0,
            fixups: Vec::new(),
            else_fixup: None,
            handler: None,
            exn: None,
            init_height: 0,
        });
        c
    }

    fn finish(mut self) -> FuncCode {
        if self.hidden > 0 {
            // The slots of legacy catches go after the operand stack.
            let first = self.code.frame_slots;
            let fix = |s: &mut u32| {
                if *s & HIDDEN != 0 {
                    *s = first + (*s & !HIDDEN);
                }
            };
            for h in &mut self.code.handlers {
                for c in &mut h.catches {
                    if let Some(e) = &mut c.exn {
                        fix(e);
                    }
                }
            }
            for op in &mut self.code.ops {
                if let Op::ThrowRef { a } = op {
                    fix(a);
                }
            }
            for m in &mut self.code.refmaps {
                for s in m.iter_mut() {
                    fix(s);
                }
            }
            self.code.frame_slots += self.hidden;
        }
        self.code
    }

    fn fail<T>(&self, msg: &str) -> Result<T> {
        err(self.offset, msg)
    }

    // ------------------------------------------------ operand stack

    fn live(&self) -> bool {
        let c = self.ctrls.last().expect("control frame");
        !c.dead && !c.unreachable
    }

    fn next_slot(&self) -> u32 {
        self.vals
            .last()
            .map_or(self.code.local_slots, |o| o.slot + o.width())
    }

    fn push(&mut self, ty: ValType) -> Opnd {
        let slot = self.next_slot();
        let o = Opnd {
            ty: Some(ty),
            slot,
            src: slot,
        };
        self.vals.push(o);
        let top = slot + ty.slots();
        if top > self.code.frame_slots {
            self.code.frame_slots = top;
        }
        o
    }

    fn push_unknown(&mut self) {
        let slot = self.next_slot();
        self.vals.push(Opnd {
            ty: None,
            slot,
            src: slot,
        });
    }

    fn pop(&mut self) -> Result<Opnd> {
        let c = self.ctrls.last().expect("control frame");
        if self.vals.len() == c.height {
            if c.unreachable {
                let slot = self.next_slot();
                return Ok(Opnd {
                    ty: None,
                    slot,
                    src: slot,
                });
            }
            return self.fail("type mismatch");
        }
        Ok(self.vals.pop().expect("operand"))
    }

    /// Value subtyping.
    fn sub(&self, a: ValType, b: ValType) -> bool {
        matches(self.m, a, b)
    }

    fn pop_t(&mut self, ty: ValType) -> Result<Opnd> {
        let o = self.pop()?;
        match o.ty {
            Some(t) if !self.sub(t, ty) => self.fail("type mismatch"),
            // An unknown operand stays unknown (it matches any later
            // expectation, e.g. of another `br_table` label).
            _ => Ok(o),
        }
    }

    fn pop_types(&mut self, types: &[ValType]) -> Result<Vec<Opnd>> {
        let mut out = vec![
            Opnd {
                ty: None,
                slot: 0,
                src: 0
            };
            types.len()
        ];
        for (i, &t) in types.iter().enumerate().rev() {
            out[i] = self.pop_t(t)?;
        }
        Ok(out)
    }

    /// Pushes operands back (keeping where their values are).
    fn repush(&mut self, ops: &[Opnd]) {
        for o in ops {
            let slot = self.next_slot();
            let Some(ty) = o.ty else {
                self.push_unknown();
                continue;
            };
            let src = if o.src == o.slot { slot } else { o.src };
            self.vals.push(Opnd {
                ty: Some(ty),
                slot,
                src,
            });
            if slot + ty.slots() > self.code.frame_slots {
                self.code.frame_slots = slot + ty.slots();
            }
        }
    }

    /// Pops a reference operand (`ty` is `None` for an unknown one).
    fn pop_ref(&mut self) -> Result<Opnd> {
        let o = self.pop()?;
        match o.ty {
            Some(t) if !t.is_ref() => self.fail("type mismatch"),
            _ => Ok(o),
        }
    }

    /// Forgets the initialization of locals set since the frame on top
    /// began.
    fn reset_inits(&mut self) {
        let h = self.ctrls.last().expect("frame").init_height;
        while self.init_stack.len() > h {
            let x = self.init_stack.pop().expect("local");
            self.local_init[x as usize] = false;
        }
    }

    /// Checks that `t`'s type indices exist.
    fn vt(&self, t: ValType) -> Result<()> {
        match val_type_ok(self.m, t) {
            Ok(()) => Ok(()),
            Err(_) => self.fail("unknown type"),
        }
    }

    fn set_unreachable(&mut self) {
        let c = self.ctrls.last_mut().expect("control frame");
        self.vals.truncate(c.height);
        c.unreachable = true;
    }

    // ------------------------------------------------ emission

    fn emit(&mut self, op: Op) {
        if self.live() {
            self.code.ops.push(op);
            self.last_def = None;
        }
    }

    /// Emits an op writing one value to its `d` slot.
    fn emit_def(&mut self, op: Op, d: u32) {
        if self.live() {
            self.code.ops.push(op);
            self.last_def = Some((self.code.ops.len() - 1, d));
        }
    }

    fn pc(&self) -> u32 {
        self.code.ops.len() as u32
    }

    fn label(&mut self) {
        self.label_at = self.code.ops.len();
    }

    /// Copies a lazily read local into the operand's own slot.
    fn materialize_at(&mut self, i: usize) {
        let o = self.vals[i];
        if o.src != o.slot {
            if let Some(t) = o.ty
                && self.live()
            {
                self.code.ops.push(Op::Copy {
                    d: o.slot,
                    s: o.src,
                    t,
                });
                self.last_def = None;
            }
            self.vals[i].src = o.slot;
        }
    }

    fn materialize_all(&mut self) {
        for i in 0..self.vals.len() {
            self.materialize_at(i);
        }
    }

    fn materialize_local(&mut self, slot: u32) {
        for i in 0..self.vals.len() {
            if self.vals[i].src == slot && self.vals[i].slot != slot {
                self.materialize_at(i);
            }
        }
    }

    fn materialize_ops(&mut self, ops: &mut [Opnd]) {
        for o in ops.iter_mut() {
            if o.src != o.slot {
                if let Some(t) = o.ty
                    && self.live()
                {
                    self.code.ops.push(Op::Copy {
                        d: o.slot,
                        s: o.src,
                        t,
                    });
                    self.last_def = None;
                }
                o.src = o.slot;
            }
        }
    }

    /// The reference map for a call whose frame starts at `base`.
    fn refmap(&mut self, base: u32) -> u32 {
        if !self.code.uses_refs {
            return 0;
        }
        let mut slots: Vec<u32> = self.ref_locals.clone();
        for o in &self.vals {
            if o.slot < base && o.ty.is_some_and(ValType::is_ref) && o.src == o.slot {
                slots.push(o.slot);
            }
        }
        slots.extend(self.ctrls.iter().filter_map(|c| c.exn));
        if slots.is_empty() {
            return 0;
        }
        let key: Box<[u32]> = slots.into();
        if let Some(&i) = self.refmap_index.get(&key) {
            return i;
        }
        let i = self.code.refmaps.len() as u32;
        self.code.refmaps.push(key.clone());
        self.refmap_index.insert(key, i);
        i
    }

    /// Emits the copies for a branch to frame `depth` carrying `vals`
    /// (without changing the compile-time stack), then the jump.
    fn emit_branch(&mut self, depth: usize, vals: &[Opnd]) {
        if !self.live() {
            return;
        }
        let idx = self.ctrls.len() - 1 - depth;
        if self.ctrls[idx].kind == Kind::Func {
            // Into canonical slots first, then down to slot 0.
            for o in vals {
                if o.src != o.slot {
                    self.code.ops.push(Op::Copy {
                        d: o.slot,
                        s: o.src,
                        t: o.ty.expect("typed"),
                    });
                }
            }
            let mut d = 0;
            for o in vals {
                let t = o.ty.expect("typed");
                if o.slot != d {
                    self.code.ops.push(Op::Copy { d, s: o.slot, t });
                }
                d += t.slots();
            }
            self.code.ops.push(Op::Return);
        } else {
            let mut d = self.ctrls[idx].base;
            for o in vals {
                let t = o.ty.expect("typed");
                if o.src != d {
                    self.code.ops.push(Op::Copy { d, s: o.src, t });
                }
                d += t.slots();
            }
            self.jump_to(idx);
        }
        self.last_def = None;
    }

    /// Emits `Br` to the label of frame `idx`.
    fn jump_to(&mut self, idx: usize) {
        if self.ctrls[idx].kind == Kind::Loop {
            let to = self.ctrls[idx].start;
            self.code.ops.push(Op::Br { to });
        } else {
            self.code.ops.push(Op::Br { to: u32::MAX });
            let at = self.code.ops.len() - 1;
            self.ctrls[idx].fixups.push(Fixup::Op(at));
        }
    }

    /// Whether a branch to frame `depth` with `vals` needs no copies.
    fn branch_in_place(&self, depth: usize, vals: &[Opnd]) -> bool {
        let idx = self.ctrls.len() - 1 - depth;
        if self.ctrls[idx].kind == Kind::Func {
            return false;
        }
        let mut d = self.ctrls[idx].base;
        for o in vals {
            if o.src != d {
                return false;
            }
            d += o.ty.map_or(1, ValType::slots);
        }
        true
    }

    fn patch(&mut self, f: Fixup, to: u32) {
        match f {
            Fixup::Op(i) => match &mut self.code.ops[i] {
                Op::Br { to: t }
                | Op::BrIf { to: t, .. }
                | Op::BrIfNot { to: t, .. }
                | Op::BrOnNull { to: t, .. }
                | Op::BrOnNonNull { to: t, .. }
                | Op::BrOnCast { to: t, .. } => *t = to,
                _ => unreachable!("fixup of a non-jump"),
            },
            Fixup::Table(t, e) => self.code.tables[t as usize][e as usize] = to,
            Fixup::Catch(h, c) => self.code.handlers[h as usize].catches[c as usize].to = to,
        }
    }

    // ------------------------------------------------ control

    fn block_type(&mut self, r: &mut Reader<'_>) -> Result<BlockTy> {
        let b = *r.data.get(r.pos).ok_or_else(|| CompileError {
            message: "unexpected end".into(),
            offset: r.offset(),
        })?;
        if b == 0x40 {
            r.pos += 1;
            return Ok((Box::new([]), Box::new([])));
        }
        if ValType::from_byte(b).is_some() || b == 0x63 || b == 0x64 {
            let t = r.val_type()?;
            self.vt(t)?;
            return Ok((Box::new([]), Box::new([t])));
        }
        let idx = r.s33()?;
        if idx < 0 {
            return self.fail("malformed value type");
        }
        if idx > i64::from(u32::MAX) || !is_func_type(self.m, idx as u32) {
            return self.fail("unknown type");
        }
        let ft = &self.m.types[idx as usize];
        Ok((ft.params.clone(), ft.results.clone()))
    }

    fn push_ctrl(&mut self, kind: Kind, bt: BlockTy) -> Result<()> {
        let (params, results) = bt;
        let mut ops = self.pop_types(&params)?;
        let dead = !self.live();
        // Locals read lazily may change inside the block.
        self.materialize_all();
        self.materialize_ops(&mut ops);
        let height = self.vals.len();
        let init_height = self.init_stack.len();
        let base = self.next_slot();
        self.repush(&ops);
        if kind == Kind::Loop {
            self.label();
        }
        let start = self.pc();
        self.ctrls.push(Ctrl {
            kind,
            params,
            results,
            height,
            base,
            unreachable: false,
            dead,
            start,
            fixups: Vec::new(),
            else_fixup: None,
            handler: None,
            exn: None,
            init_height,
        });
        Ok(())
    }

    /// The type of tag `t`'s payload.
    fn tag_params(&self, t: u32) -> Result<Box<[ValType]>> {
        match self.m.tags.get(t as usize) {
            Some(&ty) => Ok(self.m.types[ty as usize].params.clone()),
            None => self.fail(&format!("unknown tag {t}")),
        }
    }

    /// Opens a handler for the frame just pushed (if its code is live).
    fn open_handler(&mut self, catches: Vec<Catch>) -> Option<u32> {
        if !self.live() {
            return None;
        }
        self.code.uses_refs = true;
        let h = self.code.handlers.len() as u32;
        self.code.handlers.push(Handler {
            start: self.pc(),
            end: u32::MAX,
            catches,
            delegate: None,
        });
        self.ctrls.last_mut().expect("frame").handler = Some(h);
        Some(h)
    }

    /// `try_table bt catch*`.
    fn try_table(&mut self, r: &mut Reader<'_>) -> Result<()> {
        let bt = self.block_type(r)?;
        let n = r.u32()?;
        // Clauses: (tag, ref, label depth, payload types).
        let mut clauses = Vec::with_capacity(n.min(64) as usize);
        for _ in 0..n {
            let kind = r.u8()?;
            let (tag, is_ref) = match kind {
                0 => (Some(r.u32()?), false),
                1 => (Some(r.u32()?), true),
                2 => (None, false),
                3 => (None, true),
                _ => return self.fail("malformed catch clause"),
            };
            let l = r.u32()?;
            let mut types: Vec<ValType> = match tag {
                Some(t) => self.tag_params(t)?.to_vec(),
                None => Vec::new(),
            };
            if is_ref {
                types.push(ValType::Ref(RefType::non_null(HeapType::Exn)));
            }
            let depth = self.label_depth(l)?;
            let lt = self.label_types_at(depth);
            if lt.len() != types.len()
                || types.iter().zip(lt.iter()).any(|(a, b)| !self.sub(*a, *b))
            {
                return self.fail("type mismatch");
            }
            clauses.push((tag, is_ref, self.ctrls.len() - 1 - depth, types));
        }
        self.push_ctrl(Kind::TryTable, bt)?;
        let mut catches = Vec::with_capacity(clauses.len());
        for (tag, is_ref, idx, types) in &clauses {
            let t = &self.ctrls[*idx];
            let (dst, to) = match t.kind {
                Kind::Func => (0, RETURN),
                Kind::Loop => (t.base, t.start),
                _ => (t.base, u32::MAX),
            };
            let exn = is_ref.then(|| {
                dst + types[..types.len() - 1]
                    .iter()
                    .map(|t| t.slots())
                    .sum::<u32>()
            });
            catches.push(Catch {
                tag: *tag,
                dst,
                exn,
                to,
            });
        }
        if let Some(h) = self.open_handler(catches) {
            for (i, (_, _, idx, _)) in clauses.iter().enumerate() {
                if !matches!(self.ctrls[*idx].kind, Kind::Func | Kind::Loop) {
                    self.ctrls[*idx].fixups.push(Fixup::Catch(h, i as u32));
                }
            }
        }
        Ok(())
    }

    /// Legacy `catch x` / `catch_all`: ends the `try` body (or the previous
    /// catch body) and starts a catch body.
    fn legacy_catch(&mut self, tag: Option<u32>) -> Result<()> {
        let kind = self.ctrls.last().expect("frame").kind;
        match kind {
            Kind::Try | Kind::Catch => {}
            Kind::CatchAll => return self.fail("catch after catch_all"),
            _ => return self.fail("catch without try"),
        }
        let params = match tag {
            Some(t) => self.tag_params(t)?,
            None => Box::new([]),
        };
        self.end_results()?;
        let live = self.live();
        let at = if live {
            self.code.ops.push(Op::Br { to: u32::MAX });
            Some(self.code.ops.len() - 1)
        } else {
            None
        };
        self.label();
        let here = self.pc();
        let hidden = self.hidden;
        let c = self.ctrls.last_mut().expect("frame");
        if let Some(a) = at {
            c.fixups.push(Fixup::Op(a));
        }
        let exn = *c.exn.get_or_insert(HIDDEN | hidden);
        self.reset_inits();
        if exn == HIDDEN | hidden {
            self.hidden += 1;
        }
        let c = self.ctrls.last_mut().expect("frame");
        c.kind = if tag.is_some() {
            Kind::Catch
        } else {
            Kind::CatchAll
        };
        c.unreachable = false;
        let (height, base, handler) = (c.height, c.base, c.handler);
        if let Some(h) = handler {
            let h = &mut self.code.handlers[h as usize];
            if h.end == u32::MAX {
                h.end = here;
            }
            h.catches.push(Catch {
                tag,
                dst: base,
                exn: Some(exn),
                to: here,
            });
        }
        self.vals.truncate(height);
        for t in params.iter() {
            self.push(*t);
        }
        self.last_def = None;
        Ok(())
    }

    /// The handler an exception delegated to frame `idx` goes to: that of
    /// the nearest `try` body or `try_table` at or outside it (`u32::MAX`:
    /// the caller).
    fn delegate_target(&self, idx: usize) -> u32 {
        self.ctrls[..=idx]
            .iter()
            .rev()
            .find(|c| matches!(c.kind, Kind::Try | Kind::TryTable) && c.handler.is_some())
            .and_then(|c| c.handler)
            .unwrap_or(u32::MAX)
    }

    /// Checks the frame's results at its end and puts them in their slots.
    fn end_results(&mut self) -> Result<()> {
        let results = self.ctrls.last().expect("frame").results.clone();
        let mut ops = self.pop_types(&results)?;
        if self.vals.len() != self.ctrls.last().expect("frame").height {
            return self.fail("type mismatch");
        }
        self.materialize_ops(&mut ops);
        Ok(())
    }

    fn op_end(&mut self) -> Result<bool> {
        let here = self.pc();
        if let Some(c) = self.ctrls.last()
            && let (Kind::TryTable | Kind::Try, Some(h)) = (c.kind, c.handler)
        {
            let h = &mut self.code.handlers[h as usize];
            if h.end == u32::MAX {
                h.end = here;
            }
        }
        if self.ctrls.last().expect("frame").kind == Kind::If {
            // No `else`: the parameters pass through as the results.
            let c = self.ctrls.last().expect("frame");
            if c.params.len() != c.results.len()
                || c.params
                    .iter()
                    .zip(c.results.iter())
                    .any(|(a, b)| !self.sub(*a, *b))
            {
                return self.fail("type mismatch");
            }
        }
        self.end_results()?;
        self.reset_inits();
        let c = self.ctrls.pop().expect("frame");
        if c.kind == Kind::Func {
            // Function end: results to slots 0...
            if !c.dead && !c.unreachable {
                let mut d = 0;
                let mut s = c.base;
                for &t in c.results.iter() {
                    if s != d {
                        self.code.ops.push(Op::Copy { d, s, t });
                    }
                    d += t.slots();
                    s += t.slots();
                }
                self.code.ops.push(Op::Return);
            } else if !c.dead || self.code.ops.is_empty() {
                self.code.ops.push(Op::Unreachable);
            }
            if !c.fixups.is_empty() {
                unreachable!("branches to the function label are returns");
            }
            return Ok(true);
        }
        self.label();
        let here = self.pc();
        for f in &c.fixups {
            self.patch(*f, here);
        }
        if let Some(e) = c.else_fixup {
            self.patch(Fixup::Op(e), here);
        }
        self.vals.truncate(c.height);
        let parent_live = self.live();
        for &t in c.results.iter() {
            self.push(t);
        }
        let _ = parent_live;
        self.last_def = None;
        Ok(false)
    }

    fn label_depth(&self, l: u32) -> Result<usize> {
        if (l as usize) >= self.ctrls.len() {
            return self.fail("unknown label");
        }
        Ok(l as usize)
    }

    fn label_types_at(&self, depth: usize) -> Box<[ValType]> {
        self.ctrls[self.ctrls.len() - 1 - depth]
            .label_types()
            .to_vec()
            .into()
    }

    // ------------------------------------------------ helpers

    fn unop(&mut self, op: UnOp) -> Result<()> {
        let (t, rt) = op.types();
        let a = self.pop_t(t)?;
        let r = self.push(rt);
        self.emit_def(
            Op::Un {
                op,
                d: r.slot,
                a: a.src,
            },
            r.slot,
        );
        Ok(())
    }

    fn binop(&mut self, op: BinOp) -> Result<()> {
        let (t, rt) = op.types();
        let b = self.pop_t(t)?;
        let a = self.pop_t(t)?;
        let r = self.push(rt);
        self.emit_def(
            Op::Bin {
                op,
                d: r.slot,
                a: a.src,
                b: b.src,
            },
            r.slot,
        );
        Ok(())
    }

    /// Reads a memarg; checks the alignment against `natural` bytes.
    /// Returns the offset, the memory index and whether the memory is
    /// 64-bit. Offsets of 64-bit memories past `u32::MAX` become
    /// `u32::MAX`: accesses with them trap either way (no memory this
    /// implementation allocates reaches 4 GiB, see
    /// [`crate::types::RUNTIME_MAX_PAGES`]).
    fn memarg(&mut self, r: &mut Reader<'_>, natural: u32) -> Result<(u32, u32, bool)> {
        let mut align = r.u32()?;
        let mut mem = 0;
        if align >= 128 {
            return self.fail("malformed memop flags");
        }
        if align >= 64 {
            align -= 64;
            mem = r.u32()?;
        }
        let offset = r.u64()?;
        let is64 = self.mem64(mem)?;
        if 1u64 << align.min(63) > u64::from(natural) || align >= 32 {
            return self.fail("alignment must not be larger than natural");
        }
        if !is64 && offset > u64::from(u32::MAX) {
            return self.fail("offset out of range");
        }
        Ok((offset.min(u64::from(u32::MAX)) as u32, mem, is64))
    }

    /// Whether memory `idx` (which must exist) is 64-bit.
    fn mem64(&self, idx: u32) -> Result<bool> {
        match self.m.mems.get(idx as usize) {
            Some(t) => Ok(t.limits.is64),
            None => self.fail("unknown memory"),
        }
    }

    /// The address type of memory `idx`.
    fn mem_addr(&self, idx: u32) -> Result<ValType> {
        Ok(if self.mem64(idx)? {
            ValType::I64
        } else {
            ValType::I32
        })
    }

    /// The index type of table `idx`.
    fn table_addr(&self, idx: u32) -> Result<ValType> {
        match self.m.tables.get(idx as usize) {
            Some(t) => Ok(t.limits.addr_type()),
            None => self.fail("unknown table"),
        }
    }

    fn table(&self, idx: u32) -> Result<ValType> {
        match self.m.tables.get(idx as usize) {
            Some(t) => Ok(t.elem),
            None => self.fail("unknown table"),
        }
    }

    fn need_data(&self, idx: u32) -> Result<()> {
        match self.m.data_count {
            None => self.fail("data count section required"),
            Some(n) if idx >= n => self.fail("unknown data segment"),
            _ => Ok(()),
        }
    }

    fn elem(&self, idx: u32) -> Result<ValType> {
        match self.m.elems.get(idx as usize) {
            Some(s) => Ok(s.ty),
            None => self.fail("unknown elem segment"),
        }
    }

    /// Pops `n` operands of the given types, puts them in consecutive
    /// slots and returns the first slot.
    fn pop_contiguous(&mut self, types: &[ValType]) -> Result<u32> {
        let mut ops = self.pop_types(types)?;
        self.materialize_ops(&mut ops);
        Ok(ops.first().map_or(self.next_slot(), |o| o.slot))
    }

    fn do_call(&mut self, ft: &FuncType) -> Result<(u32, u32)> {
        let mut ops = self.pop_types(&ft.params)?;
        self.materialize_ops(&mut ops);
        let base = ops.first().map_or(self.next_slot(), |o| o.slot);
        let refs = self.refmap(base);
        Ok((base, refs))
    }

    /// Checks that a tail callee of type `ft` returns the function's
    /// results.
    fn tail_results(&mut self, ft: &FuncType) -> Result<()> {
        let own = &self.ctrls[0].results;
        if ft.results.len() != own.len()
            || ft
                .results
                .iter()
                .zip(own.iter())
                .any(|(a, b)| !self.sub(*a, *b))
        {
            return self.fail("type mismatch");
        }
        Ok(())
    }

    fn call_results(&mut self, ft: &FuncType, base: u32) {
        for &t in ft.results.iter() {
            self.push(t);
        }
        // The callee's frame is accounted for by the callee.
        let _ = base;
        self.last_def = None;
    }

    // ------------------------------------------------ the loop

    fn run(&mut self, r: &mut Reader<'_>) -> Result<()> {
        loop {
            self.offset = r.offset();
            if r.eof() {
                return self.fail("unexpected end of section or function");
            }
            let op = r.u8()?;
            match op {
                0x00 => {
                    self.emit(Op::Unreachable);
                    self.set_unreachable();
                }
                0x01 => {}
                0x02 => {
                    let bt = self.block_type(r)?;
                    self.push_ctrl(Kind::Block, bt)?;
                }
                0x03 => {
                    let bt = self.block_type(r)?;
                    self.push_ctrl(Kind::Loop, bt)?;
                }
                0x04 => {
                    let bt = self.block_type(r)?;
                    let c = self.pop_t(ValType::I32)?;
                    // The condition is read before the arms' copies.
                    self.push_ctrl(Kind::If, bt)?;
                    let parent_live = !self.ctrls.last().expect("frame").dead;
                    if parent_live {
                        // `push_ctrl` materialized; jump past the then arm.
                        self.code.ops.push(Op::BrIfNot {
                            c: c.src,
                            to: u32::MAX,
                        });
                        self.last_def = None;
                        let at = self.code.ops.len() - 1;
                        self.ctrls.last_mut().expect("frame").else_fixup = Some(at);
                    }
                }
                0x05 => {
                    if self.ctrls.last().expect("frame").kind != Kind::If {
                        return self.fail("else without if");
                    }
                    self.end_results()?;
                    self.reset_inits();
                    let live = self.live();
                    let at = if live {
                        self.code.ops.push(Op::Br { to: u32::MAX });
                        Some(self.code.ops.len() - 1)
                    } else {
                        None
                    };
                    self.label();
                    let here = self.pc();
                    let c = self.ctrls.last_mut().expect("frame");
                    if let Some(a) = at {
                        c.fixups.push(Fixup::Op(a));
                    }
                    let ef = c.else_fixup.take();
                    c.kind = Kind::Else;
                    c.unreachable = false;
                    let height = c.height;
                    let params = c.params.clone();
                    if let Some(e) = ef {
                        self.patch(Fixup::Op(e), here);
                    }
                    self.vals.truncate(height);
                    for t in params.iter() {
                        self.push(*t);
                    }
                    self.last_def = None;
                }
                0x06 => {
                    let bt = self.block_type(r)?;
                    self.push_ctrl(Kind::Try, bt)?;
                    self.open_handler(Vec::new());
                }
                0x07 => {
                    let t = r.u32()?;
                    self.legacy_catch(Some(t))?;
                }
                0x19 => self.legacy_catch(None)?,
                0x18 => {
                    let l = r.u32()?;
                    if self.ctrls.last().expect("frame").kind != Kind::Try {
                        return self.fail("delegate without try");
                    }
                    let h = self.ctrls.last().expect("frame").handler;
                    self.op_end()?;
                    let depth = self.label_depth(l)?;
                    let target = self.delegate_target(self.ctrls.len() - 1 - depth);
                    if let Some(h) = h {
                        self.code.handlers[h as usize].delegate = Some(target);
                    }
                }
                0x09 => {
                    let l = r.u32()?;
                    let depth = self.label_depth(l)?;
                    let c = &self.ctrls[self.ctrls.len() - 1 - depth];
                    if !matches!(c.kind, Kind::Catch | Kind::CatchAll) {
                        return self.fail("invalid rethrow label");
                    }
                    let a = c.exn.expect("catch slot");
                    self.emit(Op::ThrowRef { a });
                    self.set_unreachable();
                }
                0x08 => {
                    let tag = r.u32()?;
                    let params = self.tag_params(tag)?;
                    let mut ops = self.pop_types(&params)?;
                    self.materialize_ops(&mut ops);
                    let base = ops.first().map_or(self.next_slot(), |o| o.slot);
                    self.code.uses_refs = true;
                    self.emit(Op::Throw { tag, base });
                    self.set_unreachable();
                }
                0x0A => {
                    let a = self.pop_t(ValType::ExnRef)?;
                    self.code.uses_refs = true;
                    self.emit(Op::ThrowRef { a: a.src });
                    self.set_unreachable();
                }
                0x1F => self.try_table(r)?,
                0x0B => {
                    if self.op_end()? {
                        if !r.eof() {
                            return err(r.offset(), "operators remaining after end of function");
                        }
                        return Ok(());
                    }
                }
                0x0C => {
                    let l = r.u32()?;
                    let depth = self.label_depth(l)?;
                    let types = self.label_types_at(depth);
                    let vals = self.pop_types(&types)?;
                    self.emit_branch(depth, &vals);
                    self.set_unreachable();
                }
                0x0D => {
                    let l = r.u32()?;
                    let depth = self.label_depth(l)?;
                    let c = self.pop_t(ValType::I32)?;
                    let types = self.label_types_at(depth);
                    let vals = self.pop_types(&types)?;
                    if self.live() {
                        if self.branch_in_place(depth, &vals) {
                            let idx = self.ctrls.len() - 1 - depth;
                            if self.ctrls[idx].kind == Kind::Loop {
                                let to = self.ctrls[idx].start;
                                self.code.ops.push(Op::BrIf { c: c.src, to });
                            } else {
                                self.code.ops.push(Op::BrIf {
                                    c: c.src,
                                    to: u32::MAX,
                                });
                                let at = self.code.ops.len() - 1;
                                self.ctrls[idx].fixups.push(Fixup::Op(at));
                            }
                            self.last_def = None;
                        } else {
                            self.code.ops.push(Op::BrIfNot {
                                c: c.src,
                                to: u32::MAX,
                            });
                            let skip = self.code.ops.len() - 1;
                            self.emit_branch(depth, &vals);
                            self.label();
                            let here = self.pc();
                            self.patch(Fixup::Op(skip), here);
                        }
                    }
                    self.repush(&retyped(&vals, &types));
                }
                0x0E => {
                    let n = r.len(1)?;
                    let mut labels = Vec::with_capacity(n as usize + 1);
                    for _ in 0..=n {
                        let l = r.u32()?;
                        labels.push(self.label_depth(l)?);
                    }
                    let idx = self.pop_t(ValType::I32)?;
                    let default = *labels.last().expect("default label");
                    let arity = self.label_types_at(default).len();
                    for &d in &labels[..labels.len() - 1] {
                        let types = self.label_types_at(d);
                        if types.len() != arity {
                            return self.fail("type mismatch");
                        }
                        let vals = self.pop_types(&types)?;
                        self.repush(&vals);
                    }
                    let types = self.label_types_at(default);
                    let vals = self.pop_types(&types)?;
                    if self.live() {
                        let tab = self.code.tables.len() as u32;
                        self.code
                            .tables
                            .push(vec![u32::MAX; labels.len()].into_boxed_slice());
                        self.code.ops.push(Op::BrTable { i: idx.src, tab });
                        for (e, &d) in labels.iter().enumerate() {
                            let ti = self.ctrls.len() - 1 - d;
                            if self.branch_in_place(d, &vals) {
                                if self.ctrls[ti].kind == Kind::Loop {
                                    self.code.tables[tab as usize][e] = self.ctrls[ti].start;
                                } else {
                                    self.ctrls[ti].fixups.push(Fixup::Table(tab, e as u32));
                                }
                            } else {
                                let stub = self.pc();
                                self.code.tables[tab as usize][e] = stub;
                                self.emit_branch(d, &vals);
                            }
                        }
                        self.last_def = None;
                    }
                    self.set_unreachable();
                }
                0x0F => {
                    let depth = self.ctrls.len() - 1;
                    let types = self.label_types_at(depth);
                    let vals = self.pop_types(&types)?;
                    self.emit_branch(depth, &vals);
                    self.set_unreachable();
                }
                0x10 => {
                    let f = r.u32()?;
                    let Some(ft) = self.m.func_type(f).cloned() else {
                        return self.fail("unknown function");
                    };
                    if ft.has_ref_or_v128() {
                        self.code.uses_refs |= ft
                            .params
                            .iter()
                            .chain(ft.results.iter())
                            .any(|t| t.is_ref());
                    }
                    let (base, refs) = self.do_call(&ft)?;
                    self.emit(Op::Call { f, base, refs });
                    self.call_results(&ft, base);
                }
                0x11 => {
                    let ty = r.u32()?;
                    let table = r.u32()?;
                    let et = self.table(table)?;
                    if !is_func_type(self.m, ty) {
                        return self.fail("unknown type");
                    }
                    let ft = self.m.types[ty as usize].clone();
                    if !self.sub(et, ValType::FuncRef) {
                        return self.fail("type mismatch");
                    }
                    self.code.uses_refs |= ft
                        .params
                        .iter()
                        .chain(ft.results.iter())
                        .any(|t| t.is_ref());
                    let at = self.table_addr(table)?;
                    let i = self.pop_t(at)?;
                    let (base, refs) = self.do_call(&ft)?;
                    if self.live() {
                        let site = self.code.indirect.len() as u32;
                        self.code.indirect.push(IndirectSite {
                            table,
                            ty,
                            refs,
                            wide: at == ValType::I64,
                        });
                        self.emit(Op::CallIndirect {
                            site,
                            i: i.src,
                            base,
                        });
                    }
                    self.call_results(&ft, base);
                }
                0x12 => {
                    let f = r.u32()?;
                    let Some(ft) = self.m.func_type(f).cloned() else {
                        return self.fail("unknown function");
                    };
                    self.tail_results(&ft)?;
                    self.code.uses_refs |= ft
                        .params
                        .iter()
                        .chain(ft.results.iter())
                        .any(|t| t.is_ref());
                    let (base, _) = self.do_call(&ft)?;
                    if self.live() {
                        self.code.tail_calls = true;
                    }
                    self.emit(Op::ReturnCall { f, base });
                    self.set_unreachable();
                }
                0x13 => {
                    let ty = r.u32()?;
                    let table = r.u32()?;
                    let et = self.table(table)?;
                    if !is_func_type(self.m, ty) {
                        return self.fail("unknown type");
                    }
                    let ft = self.m.types[ty as usize].clone();
                    if !self.sub(et, ValType::FuncRef) {
                        return self.fail("type mismatch");
                    }
                    self.tail_results(&ft)?;
                    self.code.uses_refs |= ft
                        .params
                        .iter()
                        .chain(ft.results.iter())
                        .any(|t| t.is_ref());
                    let at = self.table_addr(table)?;
                    let i = self.pop_t(at)?;
                    let (base, _) = self.do_call(&ft)?;
                    if self.live() {
                        self.code.tail_calls = true;
                        let site = self.code.indirect.len() as u32;
                        self.code.indirect.push(IndirectSite {
                            table,
                            ty,
                            refs: 0,
                            wide: at == ValType::I64,
                        });
                        self.emit(Op::ReturnCallIndirect {
                            site,
                            i: i.src,
                            base,
                        });
                    }
                    self.set_unreachable();
                }
                0x1A => {
                    self.pop()?;
                }
                0x1B | 0x1C => {
                    let explicit = if op == 0x1C {
                        let n = r.u32()?;
                        if n != 1 {
                            return self.fail("invalid result arity");
                        }
                        let t = r.val_type()?;
                        self.vt(t)?;
                        Some(t)
                    } else {
                        None
                    };
                    let c = self.pop_t(ValType::I32)?;
                    let (b, a, t) = match explicit {
                        Some(t) => {
                            let b = self.pop_t(t)?;
                            let a = self.pop_t(t)?;
                            (b, a, Some(t))
                        }
                        None => {
                            let b = self.pop()?;
                            let a = self.pop()?;
                            for o in [&a, &b] {
                                if let Some(t) = o.ty
                                    && t.is_ref()
                                {
                                    return self.fail("type mismatch");
                                }
                            }
                            let t = match (a.ty, b.ty) {
                                (Some(x), Some(y)) if x != y => {
                                    return self.fail("type mismatch");
                                }
                                (Some(x), _) | (None, Some(x)) => Some(x),
                                (None, None) => None,
                            };
                            (b, a, t)
                        }
                    };
                    match t {
                        Some(t) => {
                            if t.is_ref() {
                                self.code.uses_refs = true;
                            }
                            let res = self.push(t);
                            self.emit_def(
                                Op::Select {
                                    d: res.slot,
                                    a: a.src,
                                    b: b.src,
                                    c: c.src,
                                    t,
                                },
                                res.slot,
                            );
                        }
                        None => self.push_unknown(),
                    }
                }
                0x20 => {
                    let x = r.u32()?;
                    let Some(&t) = self.code.locals.get(x as usize) else {
                        return self.fail("unknown local");
                    };
                    if !self.local_init[x as usize] {
                        return self.fail("uninitialized local");
                    }
                    let src = self.local_off[x as usize];
                    let slot = self.next_slot();
                    self.vals.push(Opnd {
                        ty: Some(t),
                        slot,
                        src,
                    });
                    if slot + t.slots() > self.code.frame_slots {
                        self.code.frame_slots = slot + t.slots();
                    }
                }
                0x21 | 0x22 => {
                    let x = r.u32()?;
                    let Some(&t) = self.code.locals.get(x as usize) else {
                        return self.fail("unknown local");
                    };
                    let loc = self.local_off[x as usize];
                    let v = self.pop_t(t)?;
                    if !self.local_init[x as usize] {
                        self.local_init[x as usize] = true;
                        self.init_stack.push(x);
                    }
                    if self.live() {
                        self.materialize_local(loc);
                        let n = self.code.ops.len();
                        let rewritten = v.src == v.slot
                            && n > 0
                            && self.last_def == Some((n - 1, v.slot))
                            && self.label_at != n;
                        if rewritten {
                            if let Some(d) = self.code.ops[n - 1].dst_mut() {
                                *d = loc;
                            }
                        } else if v.src != loc {
                            self.code.ops.push(Op::Copy {
                                d: loc,
                                s: v.src,
                                t,
                            });
                        }
                        self.last_def = None;
                        if op == 0x22 {
                            let slot = self.next_slot();
                            let src = if rewritten { loc } else { v.src };
                            let src = if src == v.slot { slot } else { src };
                            self.vals.push(Opnd {
                                ty: Some(t),
                                slot,
                                src,
                            });
                        }
                    } else if op == 0x22 {
                        self.push(t);
                    }
                }
                0x23 => {
                    let g = r.u32()?;
                    let Some(gt) = self.m.globals.get(g as usize).copied() else {
                        return self.fail("unknown global");
                    };
                    if gt.ty.is_ref() {
                        self.code.uses_refs = true;
                    }
                    let res = self.push(gt.ty);
                    self.emit_def(
                        Op::GlobalGet {
                            d: res.slot,
                            g,
                            t: gt.ty,
                        },
                        res.slot,
                    );
                }
                0x24 => {
                    let g = r.u32()?;
                    let Some(gt) = self.m.globals.get(g as usize).copied() else {
                        return self.fail("unknown global");
                    };
                    if !gt.mutable {
                        return self.fail("global is immutable");
                    }
                    if gt.ty.is_ref() {
                        self.code.uses_refs = true;
                    }
                    let v = self.pop_t(gt.ty)?;
                    self.emit(Op::GlobalSet {
                        s: v.src,
                        g,
                        t: gt.ty,
                    });
                }
                0x25 => {
                    let tab = r.u32()?;
                    let t = self.table(tab)?;
                    self.code.uses_refs = true;
                    let i = self.pop_t(self.table_addr(tab)?)?;
                    let res = self.push(t);
                    self.emit_def(
                        Op::TableGet {
                            d: res.slot,
                            tab,
                            i: i.src,
                        },
                        res.slot,
                    );
                }
                0x26 => {
                    let tab = r.u32()?;
                    let t = self.table(tab)?;
                    self.code.uses_refs = true;
                    let v = self.pop_t(t)?;
                    let i = self.pop_t(self.table_addr(tab)?)?;
                    self.emit(Op::TableSet {
                        tab,
                        i: i.src,
                        v: v.src,
                    });
                }
                0x28..=0x35 => {
                    let k = LoadKind::from_code(op).expect("load opcode");
                    let (off, m, is64) = self.memarg(r, k.size())?;
                    let a = self.pop_t(if is64 { ValType::I64 } else { ValType::I32 })?;
                    let res = self.push(k.ty());
                    let (d, a) = (res.slot, a.src);
                    let op = if is64 {
                        Op::Load64 { k, d, a, off, m }
                    } else {
                        Op::Load { k, d, a, off, m }
                    };
                    self.emit_def(op, res.slot);
                }
                0x36..=0x3E => {
                    let k = StoreKind::from_code(op).expect("store opcode");
                    let (off, m, is64) = self.memarg(r, k.size())?;
                    let v = self.pop_t(k.ty())?;
                    let a = self.pop_t(if is64 { ValType::I64 } else { ValType::I32 })?;
                    let (a, v) = (a.src, v.src);
                    self.emit(if is64 {
                        Op::Store64 { k, a, v, off, m }
                    } else {
                        Op::Store { k, a, v, off, m }
                    });
                }
                0x3F => {
                    let mem = r.u32()?;
                    let at = self.mem_addr(mem)?;
                    let res = self.push(at);
                    self.emit_def(
                        Op::MemorySize {
                            d: res.slot,
                            m: mem,
                        },
                        res.slot,
                    );
                }
                0x40 => {
                    let mem = r.u32()?;
                    let at = self.mem_addr(mem)?;
                    let n = self.pop_t(at)?;
                    let res = self.push(at);
                    self.emit_def(
                        Op::MemoryGrow {
                            d: res.slot,
                            n: n.src,
                            m: mem,
                        },
                        res.slot,
                    );
                }
                0x41 => {
                    let v = r.s32()?;
                    let res = self.push(ValType::I32);
                    self.emit_def(
                        Op::Const {
                            d: res.slot,
                            lo: v as u32,
                            hi: 0,
                            t: ValType::I32,
                        },
                        res.slot,
                    );
                }
                0x42 => {
                    let v = r.s64()? as u64;
                    let res = self.push(ValType::I64);
                    self.emit_def(
                        Op::Const {
                            d: res.slot,
                            lo: v as u32,
                            hi: (v >> 32) as u32,
                            t: ValType::I64,
                        },
                        res.slot,
                    );
                }
                0x43 => {
                    let v = r.f32_bits()?;
                    let res = self.push(ValType::F32);
                    self.emit_def(
                        Op::Const {
                            d: res.slot,
                            lo: v,
                            hi: 0,
                            t: ValType::F32,
                        },
                        res.slot,
                    );
                }
                0x44 => {
                    let v = r.f64_bits()?;
                    let res = self.push(ValType::F64);
                    self.emit_def(
                        Op::Const {
                            d: res.slot,
                            lo: v as u32,
                            hi: (v >> 32) as u32,
                            t: ValType::F64,
                        },
                        res.slot,
                    );
                }
                0x45..=0xC4 => {
                    if let Some(u) = UnOp::from_code(u32::from(op)) {
                        self.unop(u)?;
                    } else if let Some(b) = BinOp::from_code(u32::from(op)) {
                        self.binop(b)?;
                    } else {
                        return self.fail("illegal opcode");
                    }
                }
                0xD0 => {
                    let t = ValType::Ref(RefType::null(r.heap_type()?));
                    self.vt(t)?;
                    self.code.uses_refs = true;
                    let res = self.push(t);
                    self.emit_def(Op::RefNull { d: res.slot }, res.slot);
                }
                0xD1 => {
                    self.code.uses_refs = true;
                    let a = self.pop_ref()?;
                    let res = self.push(ValType::I32);
                    self.emit_def(
                        Op::RefIsNull {
                            d: res.slot,
                            a: a.src,
                        },
                        res.slot,
                    );
                }
                0xD2 => {
                    let f = r.u32()?;
                    if f as usize >= self.m.funcs.len() {
                        return self.fail("unknown function");
                    }
                    if !self.refs.contains(&f) {
                        return self.fail("undeclared function reference");
                    }
                    self.code.uses_refs = true;
                    let ft = self.m.funcs[f as usize];
                    let res = self.push(ValType::Ref(RefType::non_null(HeapType::concrete(ft))));
                    self.emit_def(Op::RefFunc { d: res.slot, f }, res.slot);
                }
                0xFC => {
                    let sub = r.u32()?;
                    self.op_fc(r, sub)?;
                }
                0xFB => {
                    let sub = r.u32()?;
                    self.code.uses_refs = true;
                    self.op_gc(r, sub)?;
                }
                0x14 | 0x15 => self.call_ref(r, op == 0x15)?,
                0xD3 => {
                    self.code.uses_refs = true;
                    let eq = ValType::Ref(RefType::null(HeapType::Eq));
                    let b = self.pop_t(eq)?;
                    let a = self.pop_t(eq)?;
                    let res = self.push(ValType::I32);
                    self.emit_def(
                        Op::RefEq {
                            d: res.slot,
                            a: a.src,
                            b: b.src,
                        },
                        res.slot,
                    );
                }
                0xD4 => {
                    self.code.uses_refs = true;
                    let a = self.pop_ref()?;
                    let t = non_null(a.ty);
                    let res = self.push(t);
                    self.emit_def(
                        Op::RefAsNonNull {
                            d: res.slot,
                            a: a.src,
                        },
                        res.slot,
                    );
                }
                0xD5 => self.br_on_null(r, false)?,
                0xD6 => self.br_on_null(r, true)?,
                0xFD => {
                    let sub = r.u32()?;
                    self.code.uses_simd = true;
                    crate::simd::compile(self, r, sub)?;
                }
                _ => return self.fail("illegal opcode"),
            }
        }
    }

    fn op_fc(&mut self, r: &mut Reader<'_>, sub: u32) -> Result<()> {
        use ValType::I32;
        match sub {
            0..=7 => {
                let u = UnOp::from_code(0xFC00 + sub).expect("trunc_sat");
                self.unop(u)?;
            }
            8 => {
                let seg = r.u32()?;
                let mem = r.u32()?;
                let at = self.mem_addr(mem)?;
                self.need_data(seg)?;
                let base = self.pop_contiguous(&[at, I32, I32])?;
                self.emit(Op::MemoryInit { seg, base, m: mem });
            }
            9 => {
                let seg = r.u32()?;
                self.need_data(seg)?;
                self.emit(Op::DataDrop { seg });
            }
            10 => {
                let d = r.u32()?;
                let s = r.u32()?;
                let (dt, st) = (self.mem_addr(d)?, self.mem_addr(s)?);
                let nt = if dt == I32 || st == I32 { I32 } else { dt };
                let base = self.pop_contiguous(&[dt, st, nt])?;
                self.emit(Op::MemoryCopy { base, dm: d, sm: s });
            }
            11 => {
                let mem = r.u32()?;
                let at = self.mem_addr(mem)?;
                let base = self.pop_contiguous(&[at, I32, at])?;
                self.emit(Op::MemoryFill { base, m: mem });
            }
            12 => {
                let seg = r.u32()?;
                let tab = r.u32()?;
                let tt = self.table(tab)?;
                let et = self.elem(seg)?;
                if !self.sub(et, tt) {
                    return self.fail("type mismatch");
                }
                let at = self.table_addr(tab)?;
                let base = self.pop_contiguous(&[at, I32, I32])?;
                self.emit(Op::TableInit { tab, seg, base });
            }
            13 => {
                let seg = r.u32()?;
                self.elem(seg)?;
                self.emit(Op::ElemDrop { seg });
            }
            14 => {
                let dt = r.u32()?;
                let st = r.u32()?;
                let t1 = self.table(dt)?;
                let t2 = self.table(st)?;
                if !self.sub(t2, t1) {
                    return self.fail("type mismatch");
                }
                let (da, sa) = (self.table_addr(dt)?, self.table_addr(st)?);
                let na = if da == I32 || sa == I32 { I32 } else { da };
                let base = self.pop_contiguous(&[da, sa, na])?;
                self.emit(Op::TableCopy { dt, st, base });
            }
            15 => {
                let tab = r.u32()?;
                let t = self.table(tab)?;
                let at = self.table_addr(tab)?;
                self.code.uses_refs = true;
                let n = self.pop_t(at)?;
                let v = self.pop_t(t)?;
                let res = self.push(at);
                self.emit_def(
                    Op::TableGrow {
                        d: res.slot,
                        tab,
                        v: v.src,
                        n: n.src,
                    },
                    res.slot,
                );
            }
            16 => {
                let tab = r.u32()?;
                let at = self.table_addr(tab)?;
                let res = self.push(at);
                self.emit_def(Op::TableSize { d: res.slot, tab }, res.slot);
            }
            17 => {
                let tab = r.u32()?;
                let t = self.table(tab)?;
                let at = self.table_addr(tab)?;
                self.code.uses_refs = true;
                let base = self.pop_contiguous(&[at, t, at])?;
                self.emit(Op::TableFill { tab, base });
            }
            _ => return self.fail("illegal opcode"),
        }
        Ok(())
    }
}

/// The non-null version of an operand's reference type (unknown operands:
/// the bottom reference type).
fn non_null(t: Option<ValType>) -> ValType {
    match t {
        Some(ValType::Ref(r)) => ValType::Ref(RefType::non_null(r.heap)),
        Some(t) => t,
        None => ValType::Ref(RefType::non_null(HeapType::Bot)),
    }
}

/// `(ref null ht)`
fn nullable(h: HeapType) -> ValType {
    ValType::Ref(RefType::null(h))
}

impl FuncCompiler<'_> {
    /// The top type of a (module) heap type's hierarchy.
    fn top_of(&self, h: HeapType) -> HeapType {
        match h {
            HeapType::Concrete(x) => match self.m.sub_types.get(x.get() as usize) {
                Some(s) if s.func().is_some() => HeapType::Func,
                _ => HeapType::Any,
            },
            HeapType::Func | HeapType::NoFunc => HeapType::Func,
            HeapType::Extern | HeapType::NoExtern => HeapType::Extern,
            HeapType::Exn | HeapType::NoExn => HeapType::Exn,
            HeapType::Bot => HeapType::Bot,
            _ => HeapType::Any,
        }
    }

    /// The fields of struct type `x`.
    fn struct_type(&self, x: u32) -> Result<Box<[FieldType]>> {
        match self.m.sub_types.get(x as usize).map(|s| &s.composite) {
            Some(CompositeType::Struct(f)) => Ok(f.clone()),
            _ => self.fail("unknown type"),
        }
    }

    /// The element type of array type `x`.
    fn array_type(&self, x: u32) -> Result<FieldType> {
        match self.m.sub_types.get(x as usize).map(|s| &s.composite) {
            Some(CompositeType::Array(f)) => Ok(*f),
            _ => self.fail("unknown type"),
        }
    }

    /// A mutable array type's element type.
    fn mut_array_type(&self, x: u32) -> Result<FieldType> {
        let f = self.array_type(x)?;
        if !f.mutable {
            return self.fail("array is immutable");
        }
        Ok(f)
    }

    fn add_cast(&mut self, t: RefType) -> u32 {
        self.code.casts.push(t);
        self.code.casts.len() as u32 - 1
    }

    /// Emits a conditional branch to frame `depth` carrying `vals`: `make`
    /// builds the jump op for a target (`true`: the jump that skips the
    /// branch, i.e. with the opposite condition).
    fn branch_if(&mut self, depth: usize, vals: &[Opnd], make: impl Fn(u32, bool) -> Op) {
        if !self.live() {
            return;
        }
        if self.branch_in_place(depth, vals) {
            let idx = self.ctrls.len() - 1 - depth;
            if self.ctrls[idx].kind == Kind::Loop {
                let to = self.ctrls[idx].start;
                self.code.ops.push(make(to, false));
            } else {
                self.code.ops.push(make(u32::MAX, false));
                let at = self.code.ops.len() - 1;
                self.ctrls[idx].fixups.push(Fixup::Op(at));
            }
            self.last_def = None;
        } else {
            self.code.ops.push(make(u32::MAX, true));
            let skip = self.code.ops.len() - 1;
            self.emit_branch(depth, vals);
            self.label();
            let here = self.pc();
            self.patch(Fixup::Op(skip), here);
        }
    }

    /// `call_ref x` / `return_call_ref x`.
    fn call_ref(&mut self, r: &mut Reader<'_>, tail: bool) -> Result<()> {
        let x = r.u32()?;
        if !is_func_type(self.m, x) {
            return self.fail("unknown type");
        }
        let ft = self.m.types[x as usize].clone();
        self.code.uses_refs = true;
        let f = self.pop_t(nullable(HeapType::concrete(x)))?;
        if tail {
            self.tail_results(&ft)?;
        }
        let (base, refs) = self.do_call(&ft)?;
        if tail {
            if self.live() {
                self.code.tail_calls = true;
            }
            self.emit(Op::ReturnCallRef { a: f.src, base });
            self.set_unreachable();
        } else {
            self.emit(Op::CallRef {
                a: f.src,
                base,
                refs,
            });
            self.call_results(&ft, base);
        }
        Ok(())
    }

    /// `br_on_null l` / `br_on_non_null l`.
    fn br_on_null(&mut self, r: &mut Reader<'_>, on_non_null: bool) -> Result<()> {
        let l = r.u32()?;
        let depth = self.label_depth(l)?;
        self.code.uses_refs = true;
        let rf = self.pop_ref()?;
        let lt = self.label_types_at(depth);
        let t = non_null(rf.ty);
        let a = rf.src;
        if on_non_null {
            let Some((&last, rest)) = lt.split_last() else {
                return self.fail("type mismatch");
            };
            if !self.sub(t, last) {
                return self.fail("type mismatch");
            }
            let vals = self.pop_types(rest)?;
            let mut carried = vals.clone();
            carried.push(Opnd { ty: Some(t), ..rf });
            self.branch_if(depth, &carried, |to, inv| {
                if inv {
                    Op::BrOnNull { a, to }
                } else {
                    Op::BrOnNonNull { a, to }
                }
            });
            self.repush(&retyped(&vals, rest));
        } else {
            let vals = self.pop_types(&lt)?;
            self.branch_if(depth, &vals, |to, inv| {
                if inv {
                    Op::BrOnNonNull { a, to }
                } else {
                    Op::BrOnNull { a, to }
                }
            });
            self.repush(&retyped(&vals, &lt));
            self.repush(&[Opnd { ty: Some(t), ..rf }]);
        }
        Ok(())
    }

    /// Instructions with the `0xFB` prefix (GC).
    fn op_gc(&mut self, r: &mut Reader<'_>, sub: u32) -> Result<()> {
        use ValType::I32;
        let ext_of = |sub: u32, base: u32| match sub - base {
            0 => Ext::No,
            1 => Ext::S,
            _ => Ext::U,
        };
        match sub {
            0 | 1 => {
                let x = r.u32()?;
                let fields = self.struct_type(x)?;
                let rt = ValType::Ref(RefType::non_null(HeapType::concrete(x)));
                if sub == 0 {
                    let types: Vec<ValType> = fields.iter().map(|f| f.storage.unpacked()).collect();
                    let base = self.pop_contiguous(&types)?;
                    let res = self.push(rt);
                    self.emit_def(
                        Op::StructNew {
                            d: res.slot,
                            ty: x,
                            base,
                        },
                        res.slot,
                    );
                } else {
                    if fields.iter().any(|f| !f.storage.unpacked().defaultable()) {
                        return self.fail("type mismatch");
                    }
                    let res = self.push(rt);
                    self.emit_def(Op::StructNewDefault { d: res.slot, ty: x }, res.slot);
                }
            }
            2..=4 => {
                let x = r.u32()?;
                let y = r.u32()?;
                let fields = self.struct_type(x)?;
                let Some(f) = fields.get(y as usize) else {
                    return self.fail("unknown field");
                };
                let ext = ext_of(sub, 2);
                if (ext == Ext::No) == f.storage.is_packed() {
                    return self.fail("type mismatch");
                }
                let a = self.pop_t(nullable(HeapType::concrete(x)))?;
                let res = self.push(f.storage.unpacked());
                self.emit_def(
                    Op::StructGet {
                        d: res.slot,
                        a: a.src,
                        ty: x,
                        field: y,
                        ext,
                    },
                    res.slot,
                );
            }
            5 => {
                let x = r.u32()?;
                let y = r.u32()?;
                let fields = self.struct_type(x)?;
                let Some(f) = fields.get(y as usize) else {
                    return self.fail("unknown field");
                };
                if !f.mutable {
                    return self.fail("field is immutable");
                }
                let v = self.pop_t(f.storage.unpacked())?;
                let a = self.pop_t(nullable(HeapType::concrete(x)))?;
                self.emit(Op::StructSet {
                    a: a.src,
                    v: v.src,
                    ty: x,
                    field: y,
                });
            }
            6..=8 => {
                let x = r.u32()?;
                let et = self.array_type(x)?.storage.unpacked();
                let rt = ValType::Ref(RefType::non_null(HeapType::concrete(x)));
                match sub {
                    6 => {
                        let base = self.pop_contiguous(&[et, I32])?;
                        let res = self.push(rt);
                        self.emit_def(
                            Op::ArrayNew {
                                d: res.slot,
                                ty: x,
                                base,
                            },
                            res.slot,
                        );
                    }
                    7 => {
                        if !et.defaultable() {
                            return self.fail("type mismatch");
                        }
                        let n = self.pop_t(I32)?;
                        let res = self.push(rt);
                        self.emit_def(
                            Op::ArrayNewDefault {
                                d: res.slot,
                                ty: x,
                                n: n.src,
                            },
                            res.slot,
                        );
                    }
                    _ => {
                        let n = r.u32()?;
                        if n as usize > self.vals.len() + 1 && n > 10_000 {
                            return self.fail("type mismatch");
                        }
                        let types = vec![et; n as usize];
                        let base = self.pop_contiguous(&types)?;
                        let res = self.push(rt);
                        self.emit_def(
                            Op::ArrayNewFixed {
                                d: res.slot,
                                ty: x,
                                base,
                                n,
                            },
                            res.slot,
                        );
                    }
                }
            }
            9 | 10 => {
                let x = r.u32()?;
                let seg = r.u32()?;
                let et = self.array_type(x)?.storage.unpacked();
                if sub == 9 {
                    if et.is_ref() {
                        return self.fail("array type is not numeric or vector");
                    }
                    self.need_data(seg)?;
                } else {
                    let st = self.elem(seg)?;
                    if !self.sub(st, et) {
                        return self.fail("type mismatch");
                    }
                }
                let base = self.pop_contiguous(&[I32, I32])?;
                let res = self.push(ValType::Ref(RefType::non_null(HeapType::concrete(x))));
                let d = res.slot;
                let op = if sub == 9 {
                    Op::ArrayNewData {
                        d,
                        ty: x,
                        seg,
                        base,
                    }
                } else {
                    Op::ArrayNewElem {
                        d,
                        ty: x,
                        seg,
                        base,
                    }
                };
                self.emit_def(op, d);
            }
            11..=13 => {
                let x = r.u32()?;
                let f = self.array_type(x)?;
                let ext = ext_of(sub, 11);
                if (ext == Ext::No) == f.storage.is_packed() {
                    return self.fail("type mismatch");
                }
                let i = self.pop_t(I32)?;
                let a = self.pop_t(nullable(HeapType::concrete(x)))?;
                let res = self.push(f.storage.unpacked());
                self.emit_def(
                    Op::ArrayGet {
                        d: res.slot,
                        a: a.src,
                        i: i.src,
                        ty: x,
                        ext,
                    },
                    res.slot,
                );
            }
            14 => {
                let x = r.u32()?;
                let et = self.mut_array_type(x)?.storage.unpacked();
                let base = self.pop_contiguous(&[nullable(HeapType::concrete(x)), I32, et])?;
                self.emit(Op::ArraySet { ty: x, base });
            }
            15 => {
                let a = self.pop_t(nullable(HeapType::Array))?;
                let res = self.push(I32);
                self.emit_def(
                    Op::ArrayLen {
                        d: res.slot,
                        a: a.src,
                    },
                    res.slot,
                );
            }
            16 => {
                let x = r.u32()?;
                let et = self.mut_array_type(x)?.storage.unpacked();
                let base = self.pop_contiguous(&[nullable(HeapType::concrete(x)), I32, et, I32])?;
                self.emit(Op::ArrayFill { ty: x, base });
            }
            17 => {
                let x = r.u32()?;
                let y = r.u32()?;
                let dt = self.mut_array_type(x)?.storage;
                let st = self.array_type(y)?.storage;
                let ok = match (st, dt) {
                    (StorageType::Val(a), StorageType::Val(b)) => self.sub(a, b),
                    (a, b) => a == b,
                };
                if !ok {
                    return self.fail("type mismatch");
                }
                let base = self.pop_contiguous(&[
                    nullable(HeapType::concrete(x)),
                    I32,
                    nullable(HeapType::concrete(y)),
                    I32,
                    I32,
                ])?;
                self.emit(Op::ArrayCopy { dt: x, st: y, base });
            }
            18 | 19 => {
                let x = r.u32()?;
                let seg = r.u32()?;
                let et = self.mut_array_type(x)?.storage.unpacked();
                if sub == 18 {
                    if et.is_ref() {
                        return self.fail("array type is not numeric or vector");
                    }
                    self.need_data(seg)?;
                } else {
                    let st = self.elem(seg)?;
                    if !self.sub(st, et) {
                        return self.fail("type mismatch");
                    }
                }
                let base =
                    self.pop_contiguous(&[nullable(HeapType::concrete(x)), I32, I32, I32])?;
                self.emit(if sub == 18 {
                    Op::ArrayInitData { ty: x, seg, base }
                } else {
                    Op::ArrayInitElem { ty: x, seg, base }
                });
            }
            20..=23 => {
                let h = r.heap_type()?;
                let rt = RefType {
                    nullable: sub & 1 != 0,
                    heap: h,
                };
                self.vt(ValType::Ref(rt))?;
                let top = self.top_of(h);
                let a = self.pop_t(nullable(top))?;
                let cast = self.add_cast(rt);
                let res = self.push(if sub < 22 { I32 } else { ValType::Ref(rt) });
                let (d, a) = (res.slot, a.src);
                self.emit_def(
                    if sub < 22 {
                        Op::RefTest { d, a, cast }
                    } else {
                        Op::RefCast { d, a, cast }
                    },
                    d,
                );
            }
            24 | 25 => {
                let flags = r.u8()?;
                if flags > 3 {
                    return self.fail("malformed br_on_cast flags");
                }
                let l = r.u32()?;
                let h1 = r.heap_type()?;
                let h2 = r.heap_type()?;
                let rt1 = RefType {
                    nullable: flags & 1 != 0,
                    heap: h1,
                };
                let rt2 = RefType {
                    nullable: flags & 2 != 0,
                    heap: h2,
                };
                self.vt(ValType::Ref(rt1))?;
                self.vt(ValType::Ref(rt2))?;
                if !self.sub(ValType::Ref(rt2), ValType::Ref(rt1)) {
                    return self.fail("type mismatch");
                }
                let depth = self.label_depth(l)?;
                let rf = self.pop_t(ValType::Ref(rt1))?;
                let lt = self.label_types_at(depth);
                let Some((&last, rest)) = lt.split_last() else {
                    return self.fail("type mismatch");
                };
                let diff = RefType {
                    nullable: rt1.nullable && !rt2.nullable,
                    heap: h1,
                };
                let (taken, fall) = if sub == 24 { (rt2, diff) } else { (diff, rt2) };
                if !self.sub(ValType::Ref(taken), last) {
                    return self.fail("type mismatch");
                }
                let vals = self.pop_types(rest)?;
                let cast = self.add_cast(rt2);
                let mut carried = vals.clone();
                carried.push(Opnd {
                    ty: Some(ValType::Ref(taken)),
                    ..rf
                });
                let on = sub == 24;
                let a = rf.src;
                self.branch_if(depth, &carried, |to, inv| Op::BrOnCast {
                    a,
                    cast,
                    to,
                    on: on != inv,
                });
                self.repush(&retyped(&vals, rest));
                self.repush(&[Opnd {
                    ty: Some(ValType::Ref(fall)),
                    ..rf
                }]);
            }
            26 | 27 => {
                let (from, to) = if sub == 26 {
                    (HeapType::Extern, HeapType::Any)
                } else {
                    (HeapType::Any, HeapType::Extern)
                };
                let a = self.pop_t(nullable(from))?;
                let nullable = match a.ty {
                    Some(ValType::Ref(r)) => r.nullable,
                    _ => false,
                };
                // The same bits: the operand is reused.
                self.repush(&[Opnd {
                    ty: Some(ValType::Ref(RefType { nullable, heap: to })),
                    ..a
                }]);
            }
            28 => {
                let a = self.pop_t(I32)?;
                let res = self.push(ValType::Ref(RefType::non_null(HeapType::I31)));
                self.emit_def(
                    Op::RefI31 {
                        d: res.slot,
                        a: a.src,
                    },
                    res.slot,
                );
            }
            29 | 30 => {
                let a = self.pop_t(nullable(HeapType::I31))?;
                let res = self.push(I32);
                self.emit_def(
                    Op::I31Get {
                        d: res.slot,
                        a: a.src,
                        signed: sub == 29,
                    },
                    res.slot,
                );
            }
            _ => return self.fail("illegal opcode"),
        }
        Ok(())
    }
}

/// The interface the SIMD compiler ([`crate::simd`]) uses.
pub(crate) trait SimdCx {
    fn fail_at<T>(&self, msg: &str) -> Result<T>;
    fn push_ty(&mut self, ty: ValType) -> u32;
    fn emit_op(&mut self, op: Op);
    fn memarg_for(&mut self, r: &mut Reader<'_>, natural: u32) -> Result<(u32, u32, bool)>;
    fn add_imm(&mut self, imm: crate::simd::SimdImm) -> u32;
    fn add_v128(&mut self, v: u128) -> u32;
    fn pop_contig(&mut self, types: &[ValType]) -> Result<u32>;
}

impl SimdCx for FuncCompiler<'_> {
    fn fail_at<T>(&self, msg: &str) -> Result<T> {
        self.fail(msg)
    }
    fn push_ty(&mut self, ty: ValType) -> u32 {
        let s = self.push(ty).slot;
        self.last_def = None;
        s
    }
    fn emit_op(&mut self, op: Op) {
        self.emit(op);
    }
    fn memarg_for(&mut self, r: &mut Reader<'_>, natural: u32) -> Result<(u32, u32, bool)> {
        self.memarg(r, natural)
    }
    fn add_imm(&mut self, imm: crate::simd::SimdImm) -> u32 {
        self.code.simd.push(imm);
        self.code.simd.len() as u32 - 1
    }
    fn add_v128(&mut self, v: u128) -> u32 {
        self.code.v128.push(v);
        self.code.v128.len() as u32 - 1
    }
    fn pop_contig(&mut self, types: &[ValType]) -> Result<u32> {
        self.pop_contiguous(types)
    }
}
