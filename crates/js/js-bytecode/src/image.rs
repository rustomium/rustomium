//! Code images: a classic script compiled ahead of time and serialized.
//!
//! An embedder that runs the same built-in scripts in every realm (a
//! browser's window preludes) can compile them once, when it is built, with
//! [`encode_script`], and embed the bytes. [`decode_script`] turns an image
//! back into the [`CodeBlock`] that [`crate::compile_script`] would have
//! produced for the same source, without parsing, scope analysis or code
//! generation. Only the top-level code is decoded at once: every nested
//! function is a stub (as with [`crate::compile_script_lazy`]) whose body is
//! decoded on its first call ([`crate::LazyCode`]), and strings are decoded
//! on first use; each string of the image is decoded once per image
//! (functions of one image share their name strings, as the functions of
//! one compiled script do).
//!
//! An image records the length and a hash of its source; decoding checks
//! them and returns `None` for another source (the caller then compiles the
//! source), so a stale image is never used. The format is private to this
//! crate version: images are made and read by the same build.
//!
//! # Format
//!
//! All integers are LEB128 varints unless noted.
//!
//! ```text
//! magic "OXJSIMG1", source length (u64 LE), source hash (u64 LE)
//! string count (u32 LE), function count (u32 LE)
//! string offsets (u32 LE each), function offsets (u32 LE each)
//! strings:   length, flag (0: one byte per unit, 1: two bytes LE), units
//! functions: name (string index + 1, 0: empty), kind, flags, length,
//!            span start, span end,   -- the header a stub needs
//!            registers, inline caches, instructions, constants,
//!            handlers, positions
//! ```
//!
//! Function 0 is the script's top-level code. The image of a module
//! ([`encode_module`]) starts with "OXJSMOD1" instead, function 0 is its
//! body, and the last function is not one: its bytes are the module's
//! [`ModuleInfo`].
//!
//! An embedder may also make images while it runs, for sources it expects
//! to run again in another VM (`js-vm`'s `imagestore`): their bytes are
//! shared ([`ImageBytes`]) and not static.

use std::cell::OnceCell;
use std::rc::Rc;
use std::sync::Arc;

use oxide_js_parser::ast::ImportPhase;

use crate::code::{
    BinOp, BindKind, CodeBlock, CodeKind, Constant, DisposeOp, ErrorKind, EvalInfo, GlobalDecls,
    Handler, InlineCache, Insn, JitInfo, KeyedCache, MethodKind, ScopeInfo, UnOp,
};
use crate::compiler::{ModuleExport, ModuleImport, ModuleInfo, ModuleRequest};
use crate::hash::FastHashMap;
use crate::string::JsStr;

const MAGIC: &[u8; 8] = b"OXJSIMG5";
const MODULE_MAGIC: &[u8; 8] = b"OXJSMOD1";

/// The bytes of an image.
#[derive(Debug, Clone)]
pub enum ImageBytes {
    /// Built into the program.
    Static(&'static [u8]),
    /// Made while it runs.
    Shared(Arc<[u8]>),
}

impl std::ops::Deref for ImageBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            ImageBytes::Static(b) => b,
            ImageBytes::Shared(b) => b,
        }
    }
}

impl From<&'static [u8]> for ImageBytes {
    fn from(b: &'static [u8]) -> Self {
        ImageBytes::Static(b)
    }
}

impl From<Arc<[u8]>> for ImageBytes {
    fn from(b: Arc<[u8]>) -> Self {
        ImageBytes::Shared(b)
    }
}

/// A deterministic hash of a source text (FNV-style over 8-byte words;
/// not the per-thread seeded [`crate::hash::FastHasher`]).
pub fn source_hash(source: &str) -> u64 {
    let (chunks, rest) = source.as_bytes().as_chunks::<8>();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for c in chunks {
        h = (h ^ u64::from_le_bytes(*c)).wrapping_mul(0x0000_0100_0000_01b3);
        h ^= h >> 29;
    }
    for &b in rest {
        h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h ^ source.len() as u64
}

// ------------------------------------------------------------------ tables

const BINOPS: [BinOp; 22] = [
    BinOp::Add,
    BinOp::Sub,
    BinOp::Mul,
    BinOp::Div,
    BinOp::Rem,
    BinOp::Exp,
    BinOp::BitAnd,
    BinOp::BitOr,
    BinOp::BitXor,
    BinOp::Shl,
    BinOp::Shr,
    BinOp::UShr,
    BinOp::Eq,
    BinOp::NotEq,
    BinOp::StrictEq,
    BinOp::StrictNotEq,
    BinOp::Lt,
    BinOp::Gt,
    BinOp::LtEq,
    BinOp::GtEq,
    BinOp::InstanceOf,
    BinOp::In,
];

const UNOPS: [UnOp; 11] = [
    UnOp::Neg,
    UnOp::Plus,
    UnOp::BitNot,
    UnOp::Not,
    UnOp::TypeOf,
    UnOp::ToNumeric,
    UnOp::Inc,
    UnOp::Dec,
    UnOp::ToString,
    UnOp::ToPropertyKey,
    UnOp::ToObject,
];

const ERROR_KINDS: [ErrorKind; 4] = [
    ErrorKind::Type,
    ErrorKind::Reference,
    ErrorKind::Syntax,
    ErrorKind::Range,
];

const METHOD_KINDS: [MethodKind; 3] = [MethodKind::Method, MethodKind::Getter, MethodKind::Setter];

const CODE_KINDS: [CodeKind; 11] = [
    CodeKind::Script,
    CodeKind::Module,
    CodeKind::Eval,
    CodeKind::Normal,
    CodeKind::Arrow,
    CodeKind::Method,
    CodeKind::Getter,
    CodeKind::Setter,
    CodeKind::ClassConstructor,
    CodeKind::DerivedConstructor,
    CodeKind::ClassInit,
];

const BIND_KINDS: [BindKind; 12] = [
    BindKind::Var,
    BindKind::Let,
    BindKind::Const,
    BindKind::Class,
    BindKind::ClassInner,
    BindKind::FuncName,
    BindKind::Special,
    BindKind::Private,
    BindKind::Hidden,
    BindKind::Function,
    BindKind::Catch,
    BindKind::Import,
];

// ---------------------------------------------------------------- encoding

struct Writer {
    out: Vec<u8>,
}

impl Writer {
    fn byte(&mut self, b: u8) {
        self.out.push(b);
    }

    fn u32(&mut self, mut v: u32) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                self.out.push(b);
                return;
            }
            self.out.push(b | 0x80);
        }
    }

    fn i32(&mut self, v: i32) {
        self.u32(((v << 1) ^ (v >> 31)) as u32);
    }

    fn len(&mut self, n: usize) {
        self.u32(u32::try_from(n).unwrap_or(u32::MAX));
    }
}

/// The encoder's state: strings and functions are numbered as they are
/// first met (functions depth first, the top level first).
struct Encoder {
    strs: Vec<JsStr>,
    str_ids: FastHashMap<JsStr, u32>,
    funcs: Vec<Rc<CodeBlock>>,
}

impl Encoder {
    fn str(&mut self, s: &JsStr) -> u32 {
        if let Some(&i) = self.str_ids.get(s) {
            return i;
        }
        let i = self.strs.len() as u32;
        self.strs.push(s.clone());
        self.str_ids.insert(s.clone(), i);
        i
    }

    fn strs(&mut self, w: &mut Writer, v: &[JsStr]) {
        w.len(v.len());
        for s in v {
            let i = self.str(s);
            w.u32(i);
        }
    }

    fn func(&mut self, f: &Rc<CodeBlock>) -> u32 {
        let i = self.funcs.len() as u32;
        self.funcs.push(f.clone());
        i
    }

    fn function(&mut self, w: &mut Writer, c: &CodeBlock) -> Result<(), String> {
        if c.lazy.is_some() {
            return Err("a lazily compiled function cannot be encoded".into());
        }
        let name = if c.name.is_empty() {
            0
        } else {
            self.str(&c.name) + 1
        };
        w.u32(name);
        w.byte(c.kind as u8);
        w.byte(
            u8::from(c.strict)
                | u8::from(c.is_async) << 1
                | u8::from(c.is_generator) << 2
                | u8::from(c.is_constructor) << 3
                | u8::from(c.has_fields) << 4,
        );
        w.u32(c.length);
        w.u32(c.span.0);
        w.u32(c.span.1);
        w.u32(c.num_regs);
        w.len(c.ics.len());
        w.len(c.keyed.len());
        w.len(c.alloc.len());
        w.len(c.insns.len());
        for insn in &c.insns {
            encode_insn(w, insn);
        }
        w.len(c.consts.len());
        for k in &c.consts {
            self.constant(w, k);
        }
        w.len(c.handlers.len());
        for h in &c.handlers {
            w.u32(h.start);
            w.u32(h.end);
            w.u32(h.target);
            w.u32(h.env_depth);
        }
        w.len(c.positions.len());
        let mut last = 0u32;
        for &(pc, off) in c.positions.iter() {
            w.u32(pc.wrapping_sub(last));
            w.u32(off);
            last = pc;
        }
        Ok(())
    }

    fn scope(&mut self, w: &mut Writer, s: &ScopeInfo) {
        self.strs(w, &s.names);
        w.len(s.kinds.len());
        for &k in &s.kinds {
            w.byte(k as u8);
        }
        w.byte(u8::from(s.is_var_scope) | u8::from(s.is_function_scope) << 1);
    }

    /// A string, or 0 for none.
    fn opt_str(&mut self, w: &mut Writer, s: Option<&JsStr>) {
        let i = s.map_or(0, |s| self.str(s) + 1);
        w.u32(i);
    }

    fn module_info(&mut self, w: &mut Writer, m: &ModuleInfo) {
        w.len(m.requests.len());
        for r in &m.requests {
            self.opt_str(w, Some(&r.specifier));
            w.len(r.attributes.len());
            for (k, v) in &r.attributes {
                self.opt_str(w, Some(k));
                self.opt_str(w, Some(v));
            }
            w.byte(match r.phase {
                ImportPhase::Evaluation => 0,
                ImportPhase::Source => 1,
                ImportPhase::Defer => 2,
            });
        }
        w.len(m.imports.len());
        for i in &m.imports {
            w.u32(i.request);
            self.opt_str(w, i.import_name.as_ref());
            w.u32(i.slot);
        }
        w.len(m.exports.len());
        for e in &m.exports {
            match e {
                ModuleExport::Local { name, slot } => {
                    w.byte(0);
                    self.opt_str(w, Some(name));
                    w.u32(*slot);
                }
                ModuleExport::Indirect {
                    name,
                    request,
                    import_name,
                } => {
                    w.byte(1);
                    self.opt_str(w, Some(name));
                    w.u32(*request);
                    self.opt_str(w, import_name.as_ref());
                }
                ModuleExport::Star { request } => {
                    w.byte(2);
                    w.u32(*request);
                }
            }
        }
        w.len(m.functions.len());
        for (slot, f) in &m.functions {
            w.u32(*slot);
            let i = self.func(f);
            w.u32(i);
        }
        self.scope(w, &m.env);
        w.byte(u8::from(m.has_tla));
    }

    fn constant(&mut self, w: &mut Writer, k: &Constant) {
        match k {
            Constant::Number(n) => {
                w.byte(0);
                w.out.extend_from_slice(&n.to_bits().to_le_bytes());
            }
            Constant::String(s) => {
                w.byte(1);
                let i = self.str(s);
                w.u32(i);
            }
            Constant::BigInt(b) => {
                w.byte(2);
                w.len(b.len());
                w.out.extend_from_slice(b.as_bytes());
            }
            Constant::Function(f) => {
                w.byte(3);
                let i = self.func(f);
                w.u32(i);
            }
            Constant::Scope(s) => {
                w.byte(4);
                self.scope(w, s);
            }
            Constant::Template { raw, cooked, .. } => {
                w.byte(5);
                self.strs(w, raw);
                w.len(cooked.len());
                for c in cooked {
                    let i = c.as_ref().map_or(0, |s| self.str(s) + 1);
                    w.u32(i);
                }
            }
            Constant::RegExp { pattern, flags } => {
                w.byte(6);
                let p = self.str(pattern);
                let f = self.str(flags);
                w.u32(p);
                w.u32(f);
            }
            Constant::GlobalDecls(g) => {
                w.byte(7);
                self.strs(w, &g.vars);
                self.strs(w, &g.functions);
                w.len(g.lexicals.len());
                for (s, c) in &g.lexicals {
                    let i = self.str(s);
                    w.u32(i);
                    w.byte(u8::from(*c));
                }
                self.strs(w, &g.annex_b_functions);
            }
            Constant::EvalInfo(e) => {
                w.byte(8);
                w.byte(
                    u8::from(e.strict)
                        | u8::from(e.new_target) << 1
                        | u8::from(e.super_prop) << 2
                        | u8::from(e.super_call) << 3
                        | u8::from(e.in_field_init) << 4,
                );
                self.strs(w, &e.private_names);
            }
            Constant::ArgMap(m) => {
                w.byte(9);
                w.len(m.len());
                for &s in m.iter() {
                    w.u32(s);
                }
            }
        }
    }
}

/// Parses and compiles classic script `source` (every function eagerly)
/// and serializes the code (see the module docs). Fails with the syntax or
/// compile error.
pub fn encode_script(source: &str) -> Result<Vec<u8>, String> {
    let program = oxide_js_parser::parse_script(source).map_err(|e| e.describe(source))?;
    let code = crate::compile_script(&program, Rc::from(source)).map_err(|e| e.message)?;
    encode_code(source, &code, None)
}

/// [`encode_script`] for a module.
pub fn encode_module(source: &str) -> Result<Vec<u8>, String> {
    let program = oxide_js_parser::parse_module(source).map_err(|e| e.describe(source))?;
    let (code, info) = crate::compile_module(&program, Rc::from(source)).map_err(|e| e.message)?;
    encode_code(source, &code, Some(&info))
}

/// Serializes eagerly compiled code `code` of `source` (`info`: of a
/// module).
fn encode_code(
    source: &str,
    code: &Rc<CodeBlock>,
    info: Option<&ModuleInfo>,
) -> Result<Vec<u8>, String> {
    let mut e = Encoder {
        strs: Vec::new(),
        str_ids: FastHashMap::default(),
        funcs: vec![code.clone()],
    };
    let mut bodies: Vec<Vec<u8>> = Vec::new();
    // (Numbers the hoisted functions; written after all functions.)
    let info = info.map(|m| {
        let mut w = Writer { out: Vec::new() };
        e.module_info(&mut w, m);
        w.out
    });
    let mut i = 0;
    while i < e.funcs.len() {
        let f = e.funcs[i].clone();
        let mut w = Writer { out: Vec::new() };
        e.function(&mut w, &f)?;
        bodies.push(w.out);
        i += 1;
    }
    let magic = if info.is_some() { MODULE_MAGIC } else { MAGIC };
    bodies.extend(info);
    let mut strs: Vec<Vec<u8>> = Vec::with_capacity(e.strs.len());
    for s in &e.strs {
        let mut w = Writer { out: Vec::new() };
        let u = s.units();
        w.len(u.len());
        if u.iter().all(|&c| c < 256) {
            w.byte(0);
            w.out.extend(u.iter().map(|&c| c as u8));
        } else {
            w.byte(1);
            for &c in u {
                w.out.extend_from_slice(&c.to_le_bytes());
            }
        }
        strs.push(w.out);
    }
    let mut out = Vec::new();
    out.extend_from_slice(magic);
    out.extend_from_slice(&(source.len() as u64).to_le_bytes());
    out.extend_from_slice(&source_hash(source).to_le_bytes());
    out.extend_from_slice(&(strs.len() as u32).to_le_bytes());
    out.extend_from_slice(&(bodies.len() as u32).to_le_bytes());
    let table = out.len() + 4 * (strs.len() + bodies.len());
    let mut at = table;
    let offset = |at: usize| u32::try_from(at).map_err(|_| "image too large".to_owned());
    for s in &strs {
        out.extend_from_slice(&offset(at)?.to_le_bytes());
        at += s.len();
    }
    for b in &bodies {
        out.extend_from_slice(&offset(at)?.to_le_bytes());
        at += b.len();
    }
    for s in &strs {
        out.extend_from_slice(s);
    }
    for b in &bodies {
        out.extend_from_slice(b);
    }
    Ok(out)
}

// ---------------------------------------------------------------- decoding

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn byte(&mut self) -> Option<u8> {
        let v = *self.b.get(self.at)?;
        self.at += 1;
        Some(v)
    }

    fn u32(&mut self) -> Option<u32> {
        let mut v: u32 = 0;
        let mut shift = 0;
        loop {
            let b = self.byte()?;
            v |= u32::from(b & 0x7f).checked_shl(shift)?;
            if b & 0x80 == 0 {
                return Some(v);
            }
            shift += 7;
            if shift > 28 {
                return None;
            }
        }
    }

    fn i32(&mut self) -> Option<i32> {
        let v = self.u32()?;
        Some((v >> 1) as i32 ^ -((v & 1) as i32))
    }

    fn len(&mut self) -> Option<usize> {
        let n = self.u32()? as usize;
        // Every element takes at least one byte: a corrupt count cannot
        // reserve more than the image holds.
        (n <= self.b.len() - self.at.min(self.b.len())).then_some(n)
    }

    fn bytes(&mut self, n: usize) -> Option<&[u8]> {
        let s = self.b.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(s)
    }

    fn u32_le(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes(4)?.try_into().ok()?))
    }

    fn u64_le(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.bytes(8)?.try_into().ok()?))
    }
}

/// A decoded image header: the bytes, the strings decoded so far, and the
/// source the functions point into. Shared by the stubs of its functions.
pub(crate) struct Image {
    bytes: ImageBytes,
    str_offsets: Box<[u32]>,
    func_offsets: Box<[u32]>,
    strs: Box<[OnceCell<JsStr>]>,
    source: Rc<str>,
}

impl Image {
    fn str(&self, i: u32) -> Option<JsStr> {
        let cell = self.strs.get(i as usize)?;
        if let Some(s) = cell.get() {
            return Some(s.clone());
        }
        let mut r = Reader {
            b: &self.bytes,
            at: *self.str_offsets.get(i as usize)? as usize,
        };
        let n = r.len()?;
        let s = match r.byte()? {
            0 => {
                let b = r.bytes(n)?;
                let units: Vec<u16> = b.iter().map(|&c| u16::from(c)).collect();
                JsStr::from_units(&units)
            }
            1 => {
                let b = r.bytes(n.checked_mul(2)?)?;
                let units: Vec<u16> = b
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
                JsStr::from_vec(units)
            }
            _ => return None,
        };
        Some(cell.get_or_init(|| s).clone())
    }

    fn strs(&self, r: &mut Reader<'_>) -> Option<Vec<JsStr>> {
        let n = r.len()?;
        let mut v = Vec::with_capacity(n);
        for _ in 0..n {
            v.push(self.str(r.u32()?)?);
        }
        Some(v)
    }

    fn reader(&self, func: u32) -> Option<Reader<'_>> {
        Some(Reader {
            b: &self.bytes,
            at: *self.func_offsets.get(func as usize)? as usize,
        })
    }

    /// Function `func`'s header fields, as a code block without code.
    fn header(&self, r: &mut Reader<'_>) -> Option<CodeBlock> {
        let name = match r.u32()? {
            0 => JsStr::empty(),
            i => self.str(i - 1)?,
        };
        let kind = *CODE_KINDS.get(usize::from(r.byte()?))?;
        let flags = r.byte()?;
        let length = r.u32()?;
        let span = (r.u32()?, r.u32()?);
        Some(CodeBlock {
            name,
            kind,
            strict: flags & 1 != 0,
            is_async: flags & 2 != 0,
            is_generator: flags & 4 != 0,
            length,
            insns: Vec::new(),
            consts: Vec::new(),
            handlers: Vec::new(),
            num_regs: 0,
            ics: Box::default(),
            keyed: Box::default(),
            alloc: Box::default(),
            source: self.source.clone(),
            span,
            positions: Box::default(),
            is_constructor: flags & 8 != 0,
            has_fields: flags & 16 != 0,
            jit: JitInfo::default(),
            lazy: None,
        })
    }

    /// A stub for function `func` (its body is decoded on the first call).
    fn stub(self: &Rc<Image>, func: u32) -> Option<Rc<CodeBlock>> {
        let mut r = self.reader(func)?;
        let mut c = self.header(&mut r)?;
        c.jit.state.set(JitInfo::FAILED);
        c.lazy = Some(Box::new(crate::compiler::LazyCode::image(
            self.clone(),
            func,
        )));
        Some(Rc::new(c))
    }

    /// Decodes function `func` whole.
    pub(crate) fn function(self: &Rc<Image>, func: u32) -> Option<Rc<CodeBlock>> {
        let mut r = self.reader(func)?;
        let mut c = self.header(&mut r)?;
        c.num_regs = r.u32()?;
        let ics = r.u32()? as usize;
        // Inline caches take no image bytes; bound them by the code size.
        if ics > 16 * self.bytes.len() {
            return None;
        }
        c.ics = (0..ics).map(|_| InlineCache::default()).collect();
        let keyed = r.u32()? as usize;
        if keyed > 16 * self.bytes.len() {
            return None;
        }
        c.keyed = (0..keyed).map(|_| KeyedCache::default()).collect();
        let alloc = r.u32()? as usize;
        if alloc > 16 * self.bytes.len() {
            return None;
        }
        c.alloc = (0..alloc)
            .map(|_| crate::code::AllocSite::default())
            .collect();
        let n = r.len()?;
        let mut insns = Vec::with_capacity(n);
        for _ in 0..n {
            insns.push(decode_insn(&mut r)?);
        }
        c.insns = insns;
        let n = r.len()?;
        let mut consts = Vec::with_capacity(n);
        for _ in 0..n {
            consts.push(self.constant(&mut r)?);
        }
        c.consts = consts;
        let n = r.len()?;
        let mut handlers = Vec::with_capacity(n);
        for _ in 0..n {
            handlers.push(Handler {
                start: r.u32()?,
                end: r.u32()?,
                target: r.u32()?,
                env_depth: r.u32()?,
            });
        }
        c.handlers = handlers;
        let n = r.len()?;
        let mut positions = Vec::with_capacity(n);
        let mut pc = 0u32;
        for _ in 0..n {
            pc = pc.wrapping_add(r.u32()?);
            positions.push((pc, r.u32()?));
        }
        c.positions = positions.into_boxed_slice();
        Some(Rc::new(c))
    }

    fn scope(&self, r: &mut Reader<'_>) -> Option<ScopeInfo> {
        let names = self.strs(r)?;
        let n = r.len()?;
        let mut kinds = Vec::with_capacity(n);
        for _ in 0..n {
            kinds.push(*BIND_KINDS.get(usize::from(r.byte()?))?);
        }
        let f = r.byte()?;
        Some(ScopeInfo {
            names,
            kinds,
            is_var_scope: f & 1 != 0,
            is_function_scope: f & 2 != 0,
        })
    }

    /// A string written by [`Encoder::opt_str`].
    fn opt_str(&self, r: &mut Reader<'_>) -> Option<Option<JsStr>> {
        Some(match r.u32()? {
            0 => None,
            i => Some(self.str(i - 1)?),
        })
    }

    fn module_info(self: &Rc<Image>, r: &mut Reader<'_>) -> Option<ModuleInfo> {
        let n = r.len()?;
        let mut requests = Vec::with_capacity(n);
        for _ in 0..n {
            let specifier = self.opt_str(r)??;
            let n = r.len()?;
            let mut attributes = Vec::with_capacity(n);
            for _ in 0..n {
                attributes.push((self.opt_str(r)??, self.opt_str(r)??));
            }
            requests.push(ModuleRequest {
                specifier,
                attributes,
                phase: match r.byte()? {
                    0 => ImportPhase::Evaluation,
                    1 => ImportPhase::Source,
                    2 => ImportPhase::Defer,
                    _ => return None,
                },
            });
        }
        let n = r.len()?;
        let mut imports = Vec::with_capacity(n);
        for _ in 0..n {
            imports.push(ModuleImport {
                request: r.u32()?,
                import_name: self.opt_str(r)?,
                slot: r.u32()?,
            });
        }
        let n = r.len()?;
        let mut exports = Vec::with_capacity(n);
        for _ in 0..n {
            exports.push(match r.byte()? {
                0 => ModuleExport::Local {
                    name: self.opt_str(r)??,
                    slot: r.u32()?,
                },
                1 => ModuleExport::Indirect {
                    name: self.opt_str(r)??,
                    request: r.u32()?,
                    import_name: self.opt_str(r)?,
                },
                2 => ModuleExport::Star { request: r.u32()? },
                _ => return None,
            });
        }
        let n = r.len()?;
        let mut functions = Vec::with_capacity(n);
        for _ in 0..n {
            functions.push((r.u32()?, self.stub(r.u32()?)?));
        }
        Some(ModuleInfo {
            requests,
            imports,
            exports,
            functions,
            env: Rc::new(self.scope(r)?),
            has_tla: r.byte()? != 0,
        })
    }

    fn constant(self: &Rc<Image>, r: &mut Reader<'_>) -> Option<Constant> {
        Some(match r.byte()? {
            0 => Constant::Number(f64::from_bits(r.u64_le()?)),
            1 => Constant::String(self.str(r.u32()?)?),
            2 => {
                let n = r.len()?;
                let s = std::str::from_utf8(r.bytes(n)?).ok()?;
                Constant::BigInt(s.into())
            }
            3 => Constant::Function(self.stub(r.u32()?)?),
            4 => Constant::Scope(Rc::new(self.scope(r)?)),
            5 => {
                let raw = self.strs(r)?;
                let n = r.len()?;
                let mut cooked = Vec::with_capacity(n);
                for _ in 0..n {
                    cooked.push(match r.u32()? {
                        0 => None,
                        i => Some(self.str(i - 1)?),
                    });
                }
                // Template objects are per site: each decoded site is a
                // new one, as each parse of the source makes new sites.
                Constant::Template {
                    site: crate::compiler::next_template_site(),
                    raw,
                    cooked,
                }
            }
            6 => Constant::RegExp {
                pattern: self.str(r.u32()?)?,
                flags: self.str(r.u32()?)?,
            },
            7 => {
                let vars = self.strs(r)?;
                let functions = self.strs(r)?;
                let n = r.len()?;
                let mut lexicals = Vec::with_capacity(n);
                for _ in 0..n {
                    lexicals.push((self.str(r.u32()?)?, r.byte()? != 0));
                }
                let annex_b_functions = self.strs(r)?;
                Constant::GlobalDecls(Rc::new(GlobalDecls {
                    vars,
                    functions,
                    lexicals,
                    annex_b_functions,
                }))
            }
            8 => {
                let f = r.byte()?;
                Constant::EvalInfo(Rc::new(EvalInfo {
                    strict: f & 1 != 0,
                    new_target: f & 2 != 0,
                    super_prop: f & 4 != 0,
                    super_call: f & 8 != 0,
                    in_field_init: f & 16 != 0,
                    private_names: self.strs(r)?,
                }))
            }
            9 => {
                let n = r.len()?;
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    v.push(r.u32()?);
                }
                Constant::ArgMap(v.into())
            }
            _ => return None,
        })
    }
}

/// The top-level code of `source` from its image `bytes` (made by
/// [`encode_script`] for the same source): nested functions are decoded on
/// their first call. `None` if the image was made for another source or is
/// malformed.
pub fn decode_script(bytes: impl Into<ImageBytes>, source: &str) -> Option<Rc<CodeBlock>> {
    open(bytes.into(), Rc::from(source), MAGIC)?.function(0)
}

/// The body and the static information of module `source` from its image
/// `bytes` (made by [`encode_module`]), as [`decode_script`].
pub fn decode_module(
    bytes: impl Into<ImageBytes>,
    source: &str,
) -> Option<(Rc<CodeBlock>, ModuleInfo)> {
    let image = open(bytes.into(), Rc::from(source), MODULE_MAGIC)?;
    let last = u32::try_from(image.func_offsets.len())
        .ok()?
        .checked_sub(1)?;
    let info = image.module_info(&mut image.reader(last)?)?;
    Some((image.function(0)?, info))
}

/// Reads the header of an image that starts with `magic`.
fn open(bytes: ImageBytes, source: Rc<str>, magic: &[u8; 8]) -> Option<Rc<Image>> {
    let mut r = Reader { b: &bytes, at: 0 };
    if r.bytes(8)? != magic
        || r.u64_le()? != source.len() as u64
        || r.u64_le()? != source_hash(&source)
    {
        return None;
    }
    let nstrs = r.u32_le()? as usize;
    let nfuncs = r.u32_le()? as usize;
    if nfuncs == 0 || (nstrs + nfuncs).checked_mul(4)? > bytes.len() {
        return None;
    }
    let mut str_offsets = Vec::with_capacity(nstrs);
    for _ in 0..nstrs {
        str_offsets.push(r.u32_le()?);
    }
    let mut func_offsets = Vec::with_capacity(nfuncs);
    for _ in 0..nfuncs {
        func_offsets.push(r.u32_le()?);
    }
    Some(Rc::new(Image {
        bytes,
        str_offsets: str_offsets.into(),
        func_offsets: func_offsets.into(),
        strs: (0..nstrs).map(|_| OnceCell::new()).collect(),
        source,
    }))
}

// ------------------------------------------------------------ instructions

// The arms below were generated from the `Insn` definition; `encode_insn`'s
// match is exhaustive, so a new instruction does not compile until it has an
// encoding (give it the next free tag in both functions).

#[rustfmt::skip]
fn encode_insn(w: &mut Writer, insn: &Insn) {
    match insn {
        Insn::LdaUndefined => w.byte(0),
        Insn::LdaNull => w.byte(1),
        Insn::LdaTrue => w.byte(2),
        Insn::LdaFalse => w.byte(3),
        Insn::LdaHole => w.byte(4),
        Insn::LdaInt(a0) => { w.byte(5); w.i32(*a0); }
        Insn::LdaConst(a0) => { w.byte(6); w.u32(*a0); }
        Insn::Ldar(a0) => { w.byte(7); w.u32(*a0); }
        Insn::Star(a0) => { w.byte(8); w.u32(*a0); }
        Insn::Mov { src, dst } => { w.byte(9); w.u32(*src); w.u32(*dst); }
        Insn::LdaThisArg => w.byte(10),
        Insn::LdaNewTarget => w.byte(11),
        Insn::LdaFunc => w.byte(12),
        Insn::LdaArg(a0) => { w.byte(13); w.u32(*a0); }
        Insn::LdaGlobalThis => w.byte(14),
        Insn::CreateUnmappedArguments => w.byte(15),
        Insn::CreateMappedArguments(a0) => { w.byte(16); w.u32(*a0); }
        Insn::CreateRest(a0) => { w.byte(17); w.u32(*a0); }
        Insn::LdaEnv { depth, slot } => { w.byte(18); w.u32(*depth); w.u32(*slot); }
        Insn::StaEnv { depth, slot } => { w.byte(19); w.u32(*depth); w.u32(*slot); }
        Insn::PushEnv(a0) => { w.byte(20); w.u32(*a0); }
        Insn::PopEnv => w.byte(21),
        Insn::CopyEnv => w.byte(22),
        Insn::PushWith => w.byte(23),
        Insn::LdaGlobal { name, ic } => { w.byte(24); w.u32(*name); w.u32(*ic); }
        Insn::LdaGlobalOrUndef { name } => { w.byte(25); w.u32(*name); }
        Insn::StaGlobal { name, ic } => { w.byte(26); w.u32(*name); w.u32(*ic); }
        Insn::InitGlobalLex { name } => { w.byte(27); w.u32(*name); }
        Insn::DeclareGlobals(a0) => { w.byte(28); w.u32(*a0); }
        Insn::DeclareGlobalFunc { name } => { w.byte(29); w.u32(*name); }
        Insn::DeclareEvalVars(a0) => { w.byte(30); w.u32(*a0); }
        Insn::StaEvalVar { name } => { w.byte(31); w.u32(*name); }
        Insn::DeclareEvalFunc { name } => { w.byte(32); w.u32(*name); }
        Insn::LdaName { name } => { w.byte(33); w.u32(*name); }
        Insn::LdaNameOrUndef { name } => { w.byte(34); w.u32(*name); }
        Insn::StaName { name } => { w.byte(35); w.u32(*name); }
        Insn::LdaNameThis { name, this } => { w.byte(36); w.u32(*name); w.u32(*this); }
        Insn::DeleteName { name } => { w.byte(37); w.u32(*name); }
        Insn::ResolveName { name, dst } => { w.byte(38); w.u32(*name); w.u32(*dst); }
        Insn::LdaNameRef { name, base } => { w.byte(39); w.u32(*name); w.u32(*base); }
        Insn::StaNameRef { name, base } => { w.byte(40); w.u32(*name); w.u32(*base); }
        Insn::LdaDynSpecial { name } => { w.byte(41); w.u32(*name); }
        Insn::ThrowIfHole(a0) => { w.byte(42); w.u32(*a0); }
        Insn::ThrowIfNotHole => w.byte(43),
        Insn::ThrowConstAssign(a0) => { w.byte(44); w.u32(*a0); }
        Insn::CreateClosure(a0) => { w.byte(45); w.u32(*a0); }
        Insn::SetFunctionName { key, prefix } => { w.byte(46); w.u32(*key); w.byte(*prefix); }
        Insn::CreateObject { site, props } => { w.byte(47); w.u32(*site); w.u32(*props); }
        Insn::CreateArray => w.byte(48),
        Insn::ArrayPush(a0) => { w.byte(49); w.u32(*a0); }
        Insn::ArrayHole(a0) => { w.byte(50); w.u32(*a0); }
        Insn::ArraySpread(a0) => { w.byte(51); w.u32(*a0); }
        Insn::DefineOwn { obj, key } => { w.byte(52); w.u32(*obj); w.u32(*key); }
        Insn::DefineNamed { obj, name, ic } => { w.byte(53); w.u32(*obj); w.u32(*name); w.u32(*ic); }
        Insn::DefineMethod { obj, key, kind, enumerable } => { w.byte(54); w.u32(*obj); w.u32(*key); w.byte(*kind as u8); w.byte(u8::from(*enumerable)); }
        Insn::SetProtoLiteral { obj } => { w.byte(55); w.u32(*obj); }
        Insn::CopyDataProperties { target, excluded, count } => { w.byte(56); w.u32(*target); w.u32(*excluded); w.u32(*count); }
        Insn::GetTemplateObject(a0) => { w.byte(57); w.u32(*a0); }
        Insn::CreateRegExp(a0) => { w.byte(58); w.u32(*a0); }
        Insn::GetNamed { obj, name, ic } => { w.byte(59); w.u32(*obj); w.u32(*name); w.u32(*ic); }
        Insn::GetKeyed { obj, ic } => { w.byte(60); w.u32(*obj); w.u32(*ic); }
        Insn::SetNamed { obj, name, ic } => { w.byte(61); w.u32(*obj); w.u32(*name); w.u32(*ic); }
        Insn::SetKeyed { obj, key } => { w.byte(62); w.u32(*obj); w.u32(*key); }
        Insn::DeleteKeyed { obj } => { w.byte(63); w.u32(*obj); }
        Insn::GetMethod { obj, name } => { w.byte(64); w.u32(*obj); w.u32(*name); }
        Insn::GetSuper { home_fn, this } => { w.byte(65); w.u32(*home_fn); w.u32(*this); }
        Insn::SetSuper { home_fn, this, key } => { w.byte(66); w.u32(*home_fn); w.u32(*this); w.u32(*key); }
        Insn::CreatePrivateName(a0) => { w.byte(67); w.u32(*a0); }
        Insn::GetPrivate { obj } => { w.byte(68); w.u32(*obj); }
        Insn::SetPrivate { obj, name } => { w.byte(69); w.u32(*obj); w.u32(*name); }
        Insn::PrivateIn { name } => { w.byte(70); w.u32(*name); }
        Insn::CreateClass { ctor, heritage, name, proto_dst } => { w.byte(71); w.u32(*ctor); w.u32(*heritage); w.u32(*name); w.u32(*proto_dst); }
        Insn::DefinePrivateMethod { class, name, kind, is_static } => { w.byte(72); w.u32(*class); w.u32(*name); w.byte(*kind); w.byte(u8::from(*is_static)); }
        Insn::DefineField { obj, key } => { w.byte(73); w.u32(*obj); w.u32(*key); }
        Insn::SetClassFields { class } => { w.byte(74); w.u32(*class); }
        Insn::InitFields { func } => { w.byte(75); w.u32(*func); }
        Insn::RunStaticInit { class } => { w.byte(76); w.u32(*class); }
        Insn::FinishClass { class, proto } => { w.byte(121); w.u32(*class); w.u32(*proto); }
        Insn::GetSuperConstructor { func } => { w.byte(77); w.u32(*func); }
        Insn::Call { callee, this, args, argc } => { w.byte(78); w.u32(*callee); w.u32(*this); w.u32(*args); w.u32(*argc); }
        Insn::CallSpread { callee, this, args } => { w.byte(79); w.u32(*callee); w.u32(*this); w.u32(*args); }
        Insn::CallEval { callee, this, args, argc, info } => { w.byte(80); w.u32(*callee); w.u32(*this); w.u32(*args); w.u32(*argc); w.u32(*info); }
        Insn::New { callee, args, argc } => { w.byte(81); w.u32(*callee); w.u32(*args); w.u32(*argc); }
        Insn::NewSpread { callee, args } => { w.byte(82); w.u32(*callee); w.u32(*args); }
        Insn::SuperCall { ctor, new_target, args, argc } => { w.byte(83); w.u32(*ctor); w.u32(*new_target); w.u32(*args); w.u32(*argc); }
        Insn::SuperCallSpread { ctor, new_target, args } => { w.byte(84); w.u32(*ctor); w.u32(*new_target); w.u32(*args); }
        Insn::SuperCallForward { ctor, new_target } => { w.byte(85); w.u32(*ctor); w.u32(*new_target); }
        Insn::Binary { op, lhs } => { w.byte(86); w.byte(*op as u8); w.u32(*lhs); }
        Insn::BinaryReg { op, lhs, rhs } => { w.byte(87); w.byte(*op as u8); w.u32(*lhs); w.u32(*rhs); }
        Insn::BinaryInt { op, lhs, imm } => { w.byte(88); w.byte(*op as u8); w.u32(*lhs); w.i32(*imm); }
        Insn::Unary(a0) => { w.byte(89); w.byte(*a0 as u8); }
        Insn::Jump(a0) => { w.byte(90); w.u32(*a0); }
        Insn::JumpIfTrue(a0) => { w.byte(91); w.u32(*a0); }
        Insn::JumpIfFalse(a0) => { w.byte(92); w.u32(*a0); }
        Insn::JumpIfNullish(a0) => { w.byte(93); w.u32(*a0); }
        Insn::JumpIfNotNullish(a0) => { w.byte(94); w.u32(*a0); }
        Insn::JumpIfUndefined(a0) => { w.byte(95); w.u32(*a0); }
        Insn::JumpIfNotUndefined(a0) => { w.byte(96); w.u32(*a0); }
        Insn::JumpIfObject(a0) => { w.byte(97); w.u32(*a0); }
        Insn::JumpIfNotHole(a0) => { w.byte(98); w.u32(*a0); }
        Insn::JumpIfIntEq { reg, value, target } => { w.byte(99); w.u32(*reg); w.i32(*value); w.u32(*target); }
        Insn::Return => w.byte(100),
        Insn::Throw => w.byte(101),
        Insn::ThrowError { kind, msg } => { w.byte(102); w.byte(*kind as u8); w.u32(*msg); }
        Insn::ThrowIfNotObject(a0) => { w.byte(103); w.u32(*a0); }
        Insn::RequireObjectCoercible => w.byte(104),
        Insn::Debugger => w.byte(105),
        Insn::Nop => w.byte(106),
        Insn::GetIterator { dst, is_async, lazy } => { w.byte(107); w.u32(*dst); w.byte(u8::from(*is_async) | u8::from(*lazy) << 1); }
        Insn::IterStep { iter, done } => { w.byte(108); w.u32(*iter); w.u32(*done); }
        Insn::IterNext { iter } => { w.byte(109); w.u32(*iter); }
        Insn::IterClose { iter } => { w.byte(110); w.u32(*iter); }
        Insn::IterCloseQuiet { iter } => { w.byte(111); w.u32(*iter); }
        Insn::ForInPrepare { dst } => { w.byte(112); w.u32(*dst); }
        Insn::ForInNext { iter, done } => { w.byte(113); w.u32(*iter); w.u32(*done); }
        Insn::GeneratorStart => w.byte(114),
        Insn::Yield => w.byte(115),
        Insn::YieldRaw => w.byte(116),
        Insn::ResumeIsReturn(a0) => { w.byte(117); w.u32(*a0); }
        Insn::Await => w.byte(118),
        Insn::DynamicImport { options, phase } => { w.byte(119); w.u32(*options); w.byte(*phase); }
        Insn::ImportMeta => w.byte(120),
        Insn::LdaArgc => w.byte(122),
        Insn::GetArgKeyed { mapped } => { w.byte(123); w.byte(u8::from(*mapped)); }
        Insn::CallApplyArgs { callee, this, args, mapped } => { w.byte(124); w.u32(*callee); w.u32(*this); w.u32(*args); w.byte(u8::from(*mapped)); }
        Insn::Dispose { stack, op } => { w.byte(125); w.u32(*stack); w.byte(*op as u8); }
    }
}

fn dispose_op(b: u8) -> Option<DisposeOp> {
    Some(match b {
        0 => DisposeOp::Init,
        1 => DisposeOp::AddSync,
        2 => DisposeOp::AddAsync,
        3 => DisposeOp::Step,
        4 => DisposeOp::Error,
        5 => DisposeOp::Finish,
        _ => return None,
    })
}

#[rustfmt::skip]
fn decode_insn(r: &mut Reader<'_>) -> Option<Insn> {
    Some(match r.byte()? {
        0 => Insn::LdaUndefined,
        1 => Insn::LdaNull,
        2 => Insn::LdaTrue,
        3 => Insn::LdaFalse,
        4 => Insn::LdaHole,
        5 => Insn::LdaInt(r.i32()?),
        6 => Insn::LdaConst(r.u32()?),
        7 => Insn::Ldar(r.u32()?),
        8 => Insn::Star(r.u32()?),
        9 => Insn::Mov { src: r.u32()?, dst: r.u32()? },
        10 => Insn::LdaThisArg,
        11 => Insn::LdaNewTarget,
        12 => Insn::LdaFunc,
        13 => Insn::LdaArg(r.u32()?),
        14 => Insn::LdaGlobalThis,
        15 => Insn::CreateUnmappedArguments,
        16 => Insn::CreateMappedArguments(r.u32()?),
        17 => Insn::CreateRest(r.u32()?),
        18 => Insn::LdaEnv { depth: r.u32()?, slot: r.u32()? },
        19 => Insn::StaEnv { depth: r.u32()?, slot: r.u32()? },
        20 => Insn::PushEnv(r.u32()?),
        21 => Insn::PopEnv,
        22 => Insn::CopyEnv,
        23 => Insn::PushWith,
        24 => Insn::LdaGlobal { name: r.u32()?, ic: r.u32()? },
        25 => Insn::LdaGlobalOrUndef { name: r.u32()? },
        26 => Insn::StaGlobal { name: r.u32()?, ic: r.u32()? },
        27 => Insn::InitGlobalLex { name: r.u32()? },
        28 => Insn::DeclareGlobals(r.u32()?),
        29 => Insn::DeclareGlobalFunc { name: r.u32()? },
        30 => Insn::DeclareEvalVars(r.u32()?),
        31 => Insn::StaEvalVar { name: r.u32()? },
        32 => Insn::DeclareEvalFunc { name: r.u32()? },
        33 => Insn::LdaName { name: r.u32()? },
        34 => Insn::LdaNameOrUndef { name: r.u32()? },
        35 => Insn::StaName { name: r.u32()? },
        36 => Insn::LdaNameThis { name: r.u32()?, this: r.u32()? },
        37 => Insn::DeleteName { name: r.u32()? },
        38 => Insn::ResolveName { name: r.u32()?, dst: r.u32()? },
        39 => Insn::LdaNameRef { name: r.u32()?, base: r.u32()? },
        40 => Insn::StaNameRef { name: r.u32()?, base: r.u32()? },
        41 => Insn::LdaDynSpecial { name: r.u32()? },
        42 => Insn::ThrowIfHole(r.u32()?),
        43 => Insn::ThrowIfNotHole,
        44 => Insn::ThrowConstAssign(r.u32()?),
        45 => Insn::CreateClosure(r.u32()?),
        46 => Insn::SetFunctionName { key: r.u32()?, prefix: r.byte()? },
        47 => Insn::CreateObject { site: r.u32()?, props: r.u32()? },
        48 => Insn::CreateArray,
        49 => Insn::ArrayPush(r.u32()?),
        50 => Insn::ArrayHole(r.u32()?),
        51 => Insn::ArraySpread(r.u32()?),
        52 => Insn::DefineOwn { obj: r.u32()?, key: r.u32()? },
        53 => Insn::DefineNamed { obj: r.u32()?, name: r.u32()?, ic: r.u32()? },
        54 => Insn::DefineMethod { obj: r.u32()?, key: r.u32()?, kind: *METHOD_KINDS.get(usize::from(r.byte()?))?, enumerable: r.byte()? != 0 },
        55 => Insn::SetProtoLiteral { obj: r.u32()? },
        56 => Insn::CopyDataProperties { target: r.u32()?, excluded: r.u32()?, count: r.u32()? },
        57 => Insn::GetTemplateObject(r.u32()?),
        58 => Insn::CreateRegExp(r.u32()?),
        59 => Insn::GetNamed { obj: r.u32()?, name: r.u32()?, ic: r.u32()? },
        60 => Insn::GetKeyed { obj: r.u32()?, ic: r.u32()? },
        61 => Insn::SetNamed { obj: r.u32()?, name: r.u32()?, ic: r.u32()? },
        62 => Insn::SetKeyed { obj: r.u32()?, key: r.u32()? },
        63 => Insn::DeleteKeyed { obj: r.u32()? },
        64 => Insn::GetMethod { obj: r.u32()?, name: r.u32()? },
        65 => Insn::GetSuper { home_fn: r.u32()?, this: r.u32()? },
        66 => Insn::SetSuper { home_fn: r.u32()?, this: r.u32()?, key: r.u32()? },
        67 => Insn::CreatePrivateName(r.u32()?),
        68 => Insn::GetPrivate { obj: r.u32()? },
        69 => Insn::SetPrivate { obj: r.u32()?, name: r.u32()? },
        70 => Insn::PrivateIn { name: r.u32()? },
        71 => Insn::CreateClass { ctor: r.u32()?, heritage: r.u32()?, name: r.u32()?, proto_dst: r.u32()? },
        72 => Insn::DefinePrivateMethod { class: r.u32()?, name: r.u32()?, kind: r.byte()?, is_static: r.byte()? != 0 },
        73 => Insn::DefineField { obj: r.u32()?, key: r.u32()? },
        74 => Insn::SetClassFields { class: r.u32()? },
        75 => Insn::InitFields { func: r.u32()? },
        76 => Insn::RunStaticInit { class: r.u32()? },
        77 => Insn::GetSuperConstructor { func: r.u32()? },
        78 => Insn::Call { callee: r.u32()?, this: r.u32()?, args: r.u32()?, argc: r.u32()? },
        79 => Insn::CallSpread { callee: r.u32()?, this: r.u32()?, args: r.u32()? },
        80 => Insn::CallEval { callee: r.u32()?, this: r.u32()?, args: r.u32()?, argc: r.u32()?, info: r.u32()? },
        81 => Insn::New { callee: r.u32()?, args: r.u32()?, argc: r.u32()? },
        82 => Insn::NewSpread { callee: r.u32()?, args: r.u32()? },
        83 => Insn::SuperCall { ctor: r.u32()?, new_target: r.u32()?, args: r.u32()?, argc: r.u32()? },
        84 => Insn::SuperCallSpread { ctor: r.u32()?, new_target: r.u32()?, args: r.u32()? },
        85 => Insn::SuperCallForward { ctor: r.u32()?, new_target: r.u32()? },
        86 => Insn::Binary { op: *BINOPS.get(usize::from(r.byte()?))?, lhs: r.u32()? },
        87 => Insn::BinaryReg { op: *BINOPS.get(usize::from(r.byte()?))?, lhs: r.u32()?, rhs: r.u32()? },
        88 => Insn::BinaryInt { op: *BINOPS.get(usize::from(r.byte()?))?, lhs: r.u32()?, imm: r.i32()? },
        89 => Insn::Unary(*UNOPS.get(usize::from(r.byte()?))?),
        90 => Insn::Jump(r.u32()?),
        91 => Insn::JumpIfTrue(r.u32()?),
        92 => Insn::JumpIfFalse(r.u32()?),
        93 => Insn::JumpIfNullish(r.u32()?),
        94 => Insn::JumpIfNotNullish(r.u32()?),
        95 => Insn::JumpIfUndefined(r.u32()?),
        96 => Insn::JumpIfNotUndefined(r.u32()?),
        97 => Insn::JumpIfObject(r.u32()?),
        98 => Insn::JumpIfNotHole(r.u32()?),
        99 => Insn::JumpIfIntEq { reg: r.u32()?, value: r.i32()?, target: r.u32()? },
        100 => Insn::Return,
        101 => Insn::Throw,
        102 => Insn::ThrowError { kind: *ERROR_KINDS.get(usize::from(r.byte()?))?, msg: r.u32()? },
        103 => Insn::ThrowIfNotObject(r.u32()?),
        104 => Insn::RequireObjectCoercible,
        105 => Insn::Debugger,
        106 => Insn::Nop,
        107 => { let dst = r.u32()?; let f = r.byte()?; Insn::GetIterator { dst, is_async: f & 1 != 0, lazy: f & 2 != 0 } }
        108 => Insn::IterStep { iter: r.u32()?, done: r.u32()? },
        109 => Insn::IterNext { iter: r.u32()? },
        110 => Insn::IterClose { iter: r.u32()? },
        111 => Insn::IterCloseQuiet { iter: r.u32()? },
        112 => Insn::ForInPrepare { dst: r.u32()? },
        113 => Insn::ForInNext { iter: r.u32()?, done: r.u32()? },
        114 => Insn::GeneratorStart,
        115 => Insn::Yield,
        116 => Insn::YieldRaw,
        117 => Insn::ResumeIsReturn(r.u32()?),
        118 => Insn::Await,
        119 => Insn::DynamicImport { options: r.u32()?, phase: r.byte()? },
        120 => Insn::ImportMeta,
        121 => Insn::FinishClass { class: r.u32()?, proto: r.u32()? },
        122 => Insn::LdaArgc,
        123 => Insn::GetArgKeyed { mapped: r.byte()? != 0 },
        124 => Insn::CallApplyArgs { callee: r.u32()?, this: r.u32()?, args: r.u32()?, mapped: r.byte()? != 0 },
        125 => Insn::Dispose { stack: r.u32()?, op: dispose_op(r.byte()?)? },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fails to compile when one of the enums gets a variant: add it to
    /// its table.
    #[allow(clippy::match_same_arms)]
    fn listed() -> usize {
        let b = |k: BinOp| match k {
            BinOp::Add
            | BinOp::Sub
            | BinOp::Mul
            | BinOp::Div
            | BinOp::Rem
            | BinOp::Exp
            | BinOp::BitAnd
            | BinOp::BitOr
            | BinOp::BitXor
            | BinOp::Shl
            | BinOp::Shr
            | BinOp::UShr
            | BinOp::Eq
            | BinOp::NotEq
            | BinOp::StrictEq
            | BinOp::StrictNotEq
            | BinOp::Lt
            | BinOp::Gt
            | BinOp::LtEq
            | BinOp::GtEq
            | BinOp::InstanceOf
            | BinOp::In => 1,
        };
        let u = |k: UnOp| match k {
            UnOp::Neg
            | UnOp::Plus
            | UnOp::BitNot
            | UnOp::Not
            | UnOp::TypeOf
            | UnOp::ToNumeric
            | UnOp::Inc
            | UnOp::Dec
            | UnOp::ToString
            | UnOp::ToPropertyKey
            | UnOp::ToObject => 1,
        };
        let e = |k: ErrorKind| match k {
            ErrorKind::Type | ErrorKind::Reference | ErrorKind::Syntax | ErrorKind::Range => 1,
        };
        let m = |k: MethodKind| match k {
            MethodKind::Method | MethodKind::Getter | MethodKind::Setter => 1,
        };
        let c = |k: CodeKind| match k {
            CodeKind::Script
            | CodeKind::Module
            | CodeKind::Eval
            | CodeKind::Normal
            | CodeKind::Arrow
            | CodeKind::Method
            | CodeKind::Getter
            | CodeKind::Setter
            | CodeKind::ClassConstructor
            | CodeKind::DerivedConstructor
            | CodeKind::ClassInit => 1,
        };
        let k = |k: BindKind| match k {
            BindKind::Var
            | BindKind::Let
            | BindKind::Const
            | BindKind::Class
            | BindKind::ClassInner
            | BindKind::FuncName
            | BindKind::Special
            | BindKind::Private
            | BindKind::Hidden
            | BindKind::Function
            | BindKind::Catch
            | BindKind::Import => 1,
        };
        BINOPS.iter().map(|&x| b(x)).sum::<usize>()
            + UNOPS.iter().map(|&x| u(x)).sum::<usize>()
            + ERROR_KINDS.iter().map(|&x| e(x)).sum::<usize>()
            + METHOD_KINDS.iter().map(|&x| m(x)).sum::<usize>()
            + CODE_KINDS.iter().map(|&x| c(x)).sum::<usize>()
            + BIND_KINDS.iter().map(|&x| k(x)).sum::<usize>()
    }

    #[test]
    fn tables_follow_the_declaration_order() {
        assert_eq!(listed(), 22 + 11 + 4 + 3 + 11 + 12);
        for (i, k) in BINOPS.iter().enumerate() {
            assert_eq!(*k as usize, i);
        }
        for (i, k) in UNOPS.iter().enumerate() {
            assert_eq!(*k as usize, i);
        }
        for (i, k) in ERROR_KINDS.iter().enumerate() {
            assert_eq!(*k as usize, i);
        }
        for (i, k) in METHOD_KINDS.iter().enumerate() {
            assert_eq!(*k as usize, i);
        }
        for (i, k) in CODE_KINDS.iter().enumerate() {
            assert_eq!(*k as usize, i);
        }
        for (i, k) in BIND_KINDS.iter().enumerate() {
            assert_eq!(*k as usize, i);
        }
    }

    /// Every function of `code`, depth first, stubs compiled or decoded.
    fn all(code: &Rc<CodeBlock>, out: &mut Vec<Rc<CodeBlock>>) {
        let code = match &code.lazy {
            Some(l) => l.compile().expect("compiles"),
            None => code.clone(),
        };
        out.push(code.clone());
        for c in &code.consts {
            if let Constant::Function(f) = c {
                all(f, out);
            }
        }
    }

    fn leak(v: Vec<u8>) -> &'static [u8] {
        Box::leak(v.into_boxed_slice())
    }

    fn same(a: &CodeBlock, b: &CodeBlock) {
        assert_eq!(a.name, b.name);
        assert_eq!(a.kind, b.kind);
        assert_eq!(
            (
                a.strict,
                a.is_async,
                a.is_generator,
                a.is_constructor,
                a.has_fields
            ),
            (
                b.strict,
                b.is_async,
                b.is_generator,
                b.is_constructor,
                b.has_fields
            )
        );
        assert_eq!(
            (a.length, a.span, a.num_regs),
            (b.length, b.span, b.num_regs)
        );
        assert_eq!(a.insns, b.insns, "{}", a.name);
        assert_eq!(a.ics.len(), b.ics.len());
        assert_eq!(a.keyed.len(), b.keyed.len());
        assert_eq!(a.alloc.len(), b.alloc.len());
        assert_eq!(a.handlers, b.handlers);
        assert_eq!(a.positions, b.positions);
        assert_eq!(&*a.source, &*b.source);
        assert_eq!(a.consts.len(), b.consts.len());
        for (x, y) in a.consts.iter().zip(&b.consts) {
            match (x, y) {
                (Constant::Number(p), Constant::Number(q)) => assert_eq!(p.to_bits(), q.to_bits()),
                (Constant::String(p), Constant::String(q)) => assert_eq!(p, q),
                (Constant::BigInt(p), Constant::BigInt(q)) => assert_eq!(p, q),
                (Constant::Function(p), Constant::Function(q)) => {
                    assert_eq!(p.name, q.name);
                    assert_eq!(p.span, q.span);
                    assert!(q.lazy.is_some());
                }
                (Constant::Scope(p), Constant::Scope(q)) => {
                    assert_eq!(p.names, q.names);
                    assert_eq!(p.kinds, q.kinds);
                    assert_eq!(
                        (p.is_var_scope, p.is_function_scope),
                        (q.is_var_scope, q.is_function_scope)
                    );
                }
                (
                    Constant::Template {
                        site: s1,
                        raw: r1,
                        cooked: c1,
                    },
                    Constant::Template {
                        site: s2,
                        raw: r2,
                        cooked: c2,
                    },
                ) => {
                    assert_ne!(s1, s2);
                    assert_eq!((r1, c1), (r2, c2));
                }
                (
                    Constant::RegExp {
                        pattern: p1,
                        flags: f1,
                    },
                    Constant::RegExp {
                        pattern: p2,
                        flags: f2,
                    },
                ) => assert_eq!((p1, f1), (p2, f2)),
                (Constant::GlobalDecls(p), Constant::GlobalDecls(q)) => {
                    assert_eq!(p.vars, q.vars);
                    assert_eq!(p.functions, q.functions);
                    assert_eq!(p.lexicals, q.lexicals);
                    assert_eq!(p.annex_b_functions, q.annex_b_functions);
                }
                (Constant::EvalInfo(p), Constant::EvalInfo(q)) => {
                    assert_eq!(
                        (
                            p.strict,
                            p.new_target,
                            p.super_prop,
                            p.super_call,
                            p.in_field_init
                        ),
                        (
                            q.strict,
                            q.new_target,
                            q.super_prop,
                            q.super_call,
                            q.in_field_init
                        )
                    );
                    assert_eq!(p.private_names, q.private_names);
                }
                (Constant::ArgMap(p), Constant::ArgMap(q)) => assert_eq!(p, q),
                _ => panic!("constant kinds differ: {x:?} / {y:?}"),
            }
        }
    }

    #[test]
    fn decoded_code_equals_compiled_code() {
        let src = r#"'use strict';
            var g = 1, big = 12345678901234567890n, re = /a(b)+/giu, neg = -0.5;
            let l = 'é😀'; const c = `t${g}x`;
            function f(a, b = 2, ...rest) { arguments; return a + b + rest.length; }
            function sloppy() { }
            class A extends Object { #p = 1; static s = 2; m() { return this.#p; } get x() { return 1; } set x(v) {} static { g++; } }
            async function* ag(x) { for await (const y of x) yield y; }
            const arrow = (p) => { try { throw p; } catch (e) { return e; } finally { g--; } };
            function tag(s) { return s; } tag`a${1}b\u{1F600}`;
            label: for (const k in { a: 1 }) { if (k) continue label; }
            (function () { eval('1'); })();
            switch (g) { case 1: break; default: }
        "#;
        let program = oxide_js_parser::parse_script(src).expect("parses");
        let eager = crate::compile_script(&program, Rc::from(src)).expect("compiles");
        let image = leak(encode_script(src).expect("encodes"));
        let decoded = decode_script(image, src).expect("decodes");
        let (mut a, mut b) = (Vec::new(), Vec::new());
        all(&eager, &mut a);
        all(&decoded, &mut b);
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(&b) {
            same(x, y);
        }
        // Stubs decode once; names are shared across functions.
        let f = decoded
            .consts
            .iter()
            .find_map(|c| match c {
                Constant::Function(f) if f.name.to_rust_string() == "f" => Some(f.clone()),
                _ => None,
            })
            .expect("f");
        let lazy = f.lazy.as_ref().expect("stub");
        assert!(Rc::ptr_eq(
            &lazy.compile().unwrap(),
            &lazy.compile().unwrap()
        ));
        assert_eq!(f.jit.state.get(), JitInfo::FAILED);
        assert_eq!(
            f.source_text(),
            "function f(a, b = 2, ...rest) { arguments; return a + b + rest.length; }"
        );
    }

    #[test]
    fn a_decoded_module_equals_the_compiled_one() {
        let src = r#"import d, { a as b, "x y" as c } from './a.js';
            import * as ns from './b.js'; import json from './c.json' with { type: 'json' };
            export { b as again } from './a.js'; export * from './d.js'; export * as e from './e.js';
            export let n = 1; export default function () { return n + d + b + c; }
            export async function f() { return await ns.g(json); } class K { static #q = 1; }
            await f(); export { K as Kay };
        "#;
        let program = oxide_js_parser::parse_module(src).expect("parses");
        let (eager, info) = crate::compile_module(&program, Rc::from(src)).expect("compiles");
        let image: Arc<[u8]> = encode_module(src).expect("encodes").into();
        assert!(decode_script(image.clone(), src).is_none(), "not a script");
        let (decoded, got) = decode_module(image.clone(), src).expect("decodes");
        let (mut a, mut b) = (Vec::new(), Vec::new());
        all(&eager, &mut a);
        all(&decoded, &mut b);
        for (_, f) in &info.functions {
            all(f, &mut a);
        }
        for (_, f) in &got.functions {
            all(f, &mut b);
        }
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(&b) {
            same(x, y);
        }
        assert_eq!(info.requests, got.requests);
        assert_eq!(
            format!("{:?}{:?}", info.imports, info.exports),
            format!("{:?}{:?}", got.imports, got.exports)
        );
        let slots = |m: &ModuleInfo| m.functions.iter().map(|f| f.0).collect::<Vec<_>>();
        assert_eq!(slots(&info), slots(&got));
        assert_eq!(info.env.names, got.env.names);
        assert_eq!(info.env.kinds, got.env.kinds);
        assert!(info.has_tla && got.has_tla);
        for n in 0..image.len() {
            let _ = decode_module(Arc::<[u8]>::from(&image[..n]), src);
        }
    }

    #[test]
    fn another_source_or_a_damaged_image_is_refused() {
        let src = "var a = [1, 2, 3].map((x) => x * 2);";
        let image = encode_script(src).expect("encodes");
        assert!(
            decode_script(leak(image.clone()), "var a = [1, 2, 3].map((x) => x * 3);").is_none()
        );
        assert!(decode_script(leak(image.clone()), "var b = 1;").is_none());
        assert!(decode_script(leak(image.clone()), src).is_some());
        // Truncated anywhere: never a panic, `None` or valid code.
        for n in 0..image.len() {
            let _ = decode_script(leak(image[..n].to_vec()), src).map(|c| {
                let mut v = Vec::new();
                for k in &c.consts {
                    if let Constant::Function(f) = k {
                        v.push(f.lazy.as_ref().map(|l| l.compile()));
                    }
                }
                v.len()
            });
        }
        assert!(encode_script("var = ;").is_err());
    }
}
