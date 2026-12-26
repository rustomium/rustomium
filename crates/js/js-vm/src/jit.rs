//! The hook interface between the interpreter and a baseline JIT (D-07).
//!
//! The VM itself contains no compiler and no `unsafe` code. A JIT (the
//! `oxide-js-jit` crate) implements [`JitBackend`] and is installed with
//! [`Vm::set_jit`]. The interpreter then counts calls and loop back-edges
//! per code block ([`oxide_js_bytecode::code::JitInfo`]); once a block is
//! hot it asks the backend to compile it and from then on enters the
//! compiled code whenever it (re)starts executing a frame of that block.
//!
//! # Contract
//!
//! Compiled code runs *one* frame: the top frame of the frame stack, from
//! a given pc. It keeps the interpreter's frame layout (see [`interp`]):
//! registers and arguments stay in the VM's value stack (so the garbage
//! collector sees them), the accumulator stays in the VM, and the code
//! holds no other state across instructions. Leaving compiled code is
//! therefore always possible at an instruction boundary. Compiled code
//! returns one of:
//!
//! * a pc `>= 0`: the interpreter continues the frame at that pc (an
//!   instruction the compiled code does not execute);
//! * [`RETURN_BIT`] `| pc`: the frame returns (it reached `Return` at `pc`,
//!   or its end), with the result in the accumulator; the frame is still
//!   on the stack (the interpreter, or the backend for a direct call, pops
//!   it);
//! * [`EXIT_FRAMES`]: the frame stack changed (a call pushed a frame), the
//!   interpreter continues with the new top frame;
//! * [`EXIT_THROW`]: an instruction threw; the interpreter unwinds from the
//!   frame's pc (stored by [`Vm::jit_exec`]).
//!
//! Helpers that may push a frame (calls, `new`, getters) can also return
//! [`ENTER_BASE`] minus a function index: the backend then runs that
//! callee's compiled code directly and finishes the call with
//! [`Vm::jit_return`].
//!
//! Compiled code charges the step budget ([`Vm::jit_budget`]) for every
//! instruction it runs; the budget is shared by all compiled activations
//! and charged to the VM's step limit at safepoints ([`Vm::jit_safepoint`]).
//! [`JitLayout`] tells a backend where objects live in the GC heap, so it
//! can read and write properties in place.
//!
//! The VM-side entry points a backend uses ([`Vm::jit_frame`],
//! [`Vm::jit_exec`], [`Vm::jit_safepoint`], [`Vm::jit_truthy_acc`] and the
//! other `jit_*` methods) are safe methods: everything that needs `unsafe`
//! (executable memory, raw pointers into the value stack and the heap)
//! lives in the backend crate.
//!
//! [`interp`]: crate::interp

use std::rc::Rc;

use oxide_js_bytecode::code::{CodeBlock, JitInfo};

use crate::value::{RawValue, Value};
use crate::vm::{JsResult, Throw, Vm};

/// Exit code: the frame stack changed; continue with the top frame.
pub const EXIT_FRAMES: i64 = -1;
/// Exit code: an exception is pending (see the module docs).
pub const EXIT_THROW: i64 = -2;
/// Helper results `r <= ENTER_BASE` (never returned to compiled code): an
/// instruction pushed a frame whose code the running backend compiled as
/// function `ENTER_BASE - r`; the backend runs it directly (nested) and
/// then calls [`Vm::jit_return`].
pub const ENTER_BASE: i64 = -(1 << 32);
/// Set in an exit code `>= 0` when the frame returns (see the module docs).
pub const RETURN_BIT: i64 = 1 << 40;
/// Result of [`Vm::jit_call_pure`] and [`Vm::jit_call_native`]: nothing
/// done, the callee is not a built-in (the generic path calls it).
pub const CALL_NOT_NATIVE: i64 = i64::MIN;
/// Result of [`Vm::jit_call_pure`]: nothing done, the callee is a
/// built-in ([`Vm::jit_call_native`] calls it).
pub const CALL_NATIVE: i64 = i64::MIN + 1;
/// The built-ins compiled code recognizes at a `Call` by their native
/// behaviour (a guard on the callee's `NativeData::f`, see
/// [`Vm::jit_builtin`]) and runs through [`Vm::jit_call_intrinsic`] instead
/// of the generic call path.
pub mod intrinsic {
    /// `Array.prototype.push` with one argument.
    pub const ARRAY_PUSH: u32 = 0;
    /// `Object.prototype.hasOwnProperty`.
    pub const HAS_OWN: u32 = 1;
    /// `Function.prototype.call` of `hasOwnProperty` (the target, in the
    /// `this` register, was checked too).
    pub const CALL_HAS_OWN: u32 = 2;
    /// `Map.prototype.get`.
    pub const MAP_GET: u32 = 3;
    /// `Object.is`.
    pub const OBJECT_IS: u32 = 4;
    /// `Array.isArray`.
    pub const ARRAY_IS_ARRAY: u32 = 5;
    /// `Math.imul`; this and the next two run without a helper of the VM,
    /// at sites known to call them (`js-jit`'s `rt::CallSite::native`).
    pub const MATH_IMUL: u32 = 6;
    /// `String.prototype.charCodeAt`.
    pub const CHAR_CODE_AT: u32 = 7;
    /// `String.fromCharCode`.
    pub const FROM_CHAR_CODE: u32 = 8;
    /// How many there are.
    pub const COUNT: usize = 9;
    /// Each one's holder (a path from the global object) and name.
    pub const BUILTINS: [(&str, &str); COUNT] = [
        ("Array.prototype", "push"),
        ("Object.prototype", "hasOwnProperty"),
        ("Function.prototype", "call"),
        ("Map.prototype", "get"),
        ("Object", "is"),
        ("Array", "isArray"),
        ("Math", "imul"),
        ("String.prototype", "charCodeAt"),
        ("String", "fromCharCode"),
    ];
    /// Names for statistics.
    pub const NAMES: [&str; COUNT] = [
        "push",
        "hasOwnProperty",
        "call hasOwnProperty",
        "Map get",
        "Object.is",
        "Array.isArray",
        "Math.imul",
        "charCodeAt",
        "fromCharCode",
    ];
}

/// The instructions compiled code runs through [`Vm::jit_light_op`]
/// instead of decoding them in [`Vm::jit_exec`]: allocations and frame
/// reads that never call into JavaScript, collect, push a frame or resize
/// the VM's stacks. Operands `x` and `y` as listed.
pub mod light_op {
    /// `CreateObject { site: x, props: y }`.
    pub const CREATE_OBJECT: u32 = 0;
    /// `CreateClosure(x)`.
    pub const CREATE_CLOSURE: u32 = 1;
    /// `CreateArray`.
    pub const CREATE_ARRAY: u32 = 2;
    /// `ArrayPush(x)`.
    pub const ARRAY_PUSH: u32 = 3;
    /// `PushEnv(x)`.
    pub const PUSH_ENV: u32 = 4;
    /// `PopEnv`.
    pub const POP_ENV: u32 = 5;
    /// `LdaFunc`.
    pub const LDA_FUNC: u32 = 6;
    /// `LdaArgc`.
    pub const LDA_ARGC: u32 = 7;
    /// `LdaNewTarget`.
    pub const LDA_NEW_TARGET: u32 = 8;
    /// Names for statistics.
    pub const NAMES: [&str; 9] = [
        "CreateObject",
        "CreateClosure",
        "CreateArray",
        "ArrayPush",
        "PushEnv",
        "PopEnv",
        "LdaFunc",
        "LdaArgc",
        "LdaNewTarget",
    ];

    /// The operation and operands of `insn`, if it is one of them.
    pub fn of(insn: &oxide_js_bytecode::code::Insn) -> Option<(u32, u32, u64)> {
        use oxide_js_bytecode::code::Insn;
        Some(match *insn {
            Insn::CreateObject { site, props } => (CREATE_OBJECT, site, u64::from(props)),
            Insn::CreateClosure(c) => (CREATE_CLOSURE, c, 0),
            Insn::CreateArray => (CREATE_ARRAY, 0, 0),
            Insn::ArrayPush(r) => (ARRAY_PUSH, r, 0),
            Insn::PushEnv(c) => (PUSH_ENV, c, 0),
            Insn::PopEnv => (POP_ENV, 0, 0),
            Insn::LdaFunc => (LDA_FUNC, 0, 0),
            Insn::LdaArgc => (LDA_ARGC, 0, 0),
            Insn::LdaNewTarget => (LDA_NEW_TARGET, 0, 0),
            _ => return None,
        })
    }
}

/// Result of [`Vm::jit_for_in_next_light`]: nothing done (the generic
/// bridge runs the instruction).
pub const EXEC_NOT_LIGHT: i64 = i64::MIN;

/// The operands of a `Call` instruction at `pc`, for [`Vm::jit_call_op`]
/// (the backend keeps one per call site, so the VM need not decode the
/// instruction).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct JitCallOp {
    pub pc: u32,
    pub callee: u32,
    pub this: u32,
    pub args: u32,
    pub argc: u32,
}

/// A baseline JIT backend (see the module docs).
pub trait JitBackend {
    /// A process-unique id of this backend instance (never 0 or
    /// `u32::MAX`); it tags the code blocks it compiled.
    fn id(&self) -> u32;

    /// Compiles `code`, returning the backend's function index, or `None`
    /// if the code cannot be compiled (it then stays interpreted). `vm` is
    /// the VM the backend is installed in (constants are pinned in its
    /// primitive table, [`Vm::jit_pin`]); a backend serves one VM.
    fn compile(&self, vm: &mut Vm, code: &CodeBlock) -> Option<u32>;

    /// Runs compiled function `func` for the VM's top frame (whose code is
    /// the block `func` was compiled from) from instruction `pc`. Returns
    /// an exit code (see the module docs).
    fn enter(&self, vm: &mut Vm, func: u32, pc: u32) -> i64;

    /// Whether compiled function `func` can run: `Some(true)` if it can,
    /// `Some(false)` while it is still being compiled (in the background;
    /// the interpreter keeps running the code meanwhile), `None` if its
    /// compilation failed (the code then stays interpreted).
    fn ready(&self, func: u32) -> Option<bool> {
        let _ = func;
        Some(true)
    }

    /// The calls plus loop iterations before a code block of `insns`
    /// instructions is compiled, given the VM's `threshold`: by default
    /// [`tier_up_threshold`] (scaled with the size for the compile cost);
    /// a backend whose compilation is cheap may ask for less.
    fn tier_up_threshold(&self, threshold: u32, insns: usize) -> u32 {
        tier_up_threshold(threshold, insns)
    }

    /// The virtual frames of descriptor `id` (see [`VirtualFrame`]), outermost
    /// first; `None` for an unknown id.
    fn virtual_frames(&self, id: u32) -> Option<Rc<[VirtualFrame]>> {
        let _ = id;
        None
    }
}

/// A frame that optimized code runs inline and has not pushed while it
/// calls a function out of inlined code (design-jsir.md §14.25, lazy
/// inlined frames): what a frame record would say about it. The frame
/// whose `virt` word names the descriptor holds the virtual frames'
/// function and argument values in its stack slots, from `at` (the
/// function) on, relative to the slot index of the word's high half.
#[derive(Debug, Clone)]
pub struct VirtualFrame {
    /// The callee's code.
    pub code: Rc<CodeBlock>,
    /// The instruction it runs (the call of the next frame): the next
    /// instruction, as frame records say (`ActiveFrame::pc`).
    pub pc: usize,
    /// Called by `new` (a constructor run inline).
    pub construct: bool,
    /// The number of arguments passed.
    pub argc: u32,
    /// The slot of the function value; the arguments follow it.
    pub at: u32,
}

/// A frame of the stack with the virtual frames of optimized code
/// interleaved (see [`Vm::frames_top_down`]).
#[derive(Debug, Clone)]
pub(crate) struct WalkFrame {
    pub(crate) func: Option<crate::value::ObjRef>,
    pub(crate) code: Rc<CodeBlock>,
    pub(crate) pc: usize,
    pub(crate) construct: bool,
    pub(crate) script_or_module: Option<u32>,
    /// A frame record (its index), or a virtual frame: the stack index of
    /// its first argument and their number.
    pub(crate) at: WalkAt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalkAt {
    Frame(usize),
    Virtual { args: usize, argc: usize },
}

impl Vm {
    /// The virtual frames above frame `fi` (outermost first) and the stack
    /// index their slots are relative to.
    fn virtual_above(&self, fi: usize) -> Option<(Rc<[VirtualFrame]>, usize)> {
        let fr = &self.frames[fi];
        if fr.virt == 0 {
            return None;
        }
        let levels = self.jit.as_ref()?.virtual_frames(fr.virt as u32)?;
        Some((levels, fr.regs + (fr.virt >> 32) as usize))
    }

    /// The frames of the stack, innermost first, with the virtual frames of
    /// optimized code calling out of inlined code where they belong
    /// (design-jsir.md §14.25): what stack traces, `f.caller` and
    /// `f.arguments` see.
    pub(crate) fn frames_top_down(&self) -> impl Iterator<Item = WalkFrame> + '_ {
        (0..self.frames.len()).rev().flat_map(move |fi| {
            let fr = &self.frames[fi];
            let real = WalkFrame {
                func: fr.func,
                code: fr.code.clone(),
                pc: fr.pc,
                construct: fr.construct,
                script_or_module: fr.script_or_module,
                at: WalkAt::Frame(fi),
            };
            let mut v = Vec::new();
            if let Some((levels, base)) = self.virtual_above(fi) {
                for l in levels.iter().rev() {
                    let at = base + l.at as usize;
                    let func = self.stack.get(at).and_then(RawValue::as_object);
                    let sm = func.and_then(|f| match &self.obj_for_kind(f).kind {
                        crate::object::ObjectKind::Function(fd) => fd.script_or_module,
                        _ => None,
                    });
                    v.push(WalkFrame {
                        func,
                        code: l.code.clone(),
                        pc: l.pc,
                        construct: l.construct,
                        script_or_module: sm,
                        at: WalkAt::Virtual {
                            args: at + 1,
                            argc: l.argc as usize,
                        },
                    });
                }
            }
            v.push(real);
            v
        })
    }

    /// `Call` through `op` of the top frame from inlined code with lazy
    /// inlined frames (design-jsir.md §14.25), when compiled code could not
    /// push the frame from its template: the frame's virtual-frames word is
    /// set to `virt` and the frame limit lowered by `levels` (undone by
    /// [`Vm::jit_lazy_done`]), then [`Vm::jit_call_op`] (a callee that is not
    /// callable gets the error text of the innermost virtual frame's call).
    pub fn jit_call_lazy(&mut self, op: &JitCallOp, virt: u64, levels: usize) -> i64 {
        self.jit_lazy_begin(virt, levels);
        self.jit_call_op(op)
    }

    /// The first half of [`Vm::jit_call_lazy`]: sets the top frame's
    /// virtual-frames word to `virt` and lowers the frame limit by
    /// `levels` (undone by [`Vm::jit_lazy_done`]), for a call compiled code
    /// makes itself ([`Vm::jit_call_native_direct`]).
    pub fn jit_lazy_begin(&mut self, virt: u64, levels: usize) {
        let fi = self.frames.len() - 1;
        self.frames[fi].virt = virt;
        self.max_frames = self.max_frames.saturating_sub(levels);
    }

    /// The built-in in register `reg` of the top frame: its object, native
    /// behaviour (`NativeData::f`) and realm. `None` for anything else.
    pub fn jit_callee_native_info(
        &self,
        reg: u32,
    ) -> Option<(crate::value::ObjRef, usize, crate::object::RealmId)> {
        use crate::object::{NativeSpecial, ObjectKind};
        let top = self.frames.last()?;
        let o = self.stack.get(top.regs + reg as usize)?.as_object()?;
        match &self.obj_for_kind(o).kind {
            ObjectKind::Native(n) if n.special == NativeSpecial::None => {
                Some((o, n.f as usize, n.realm))
            }
            _ => None,
        }
    }

    /// [`Vm::jit_callee_native_info`] of the value with raw word `word`
    /// (recorded feedback, [`oxide_js_bytecode::code::JitInfo::apply_native`]:
    /// it may be stale, then `None`).
    pub fn jit_native_of_word(
        &self,
        word: u64,
    ) -> Option<(crate::value::ObjRef, usize, crate::object::RealmId)> {
        use crate::object::{NativeSpecial, ObjectKind};
        let o = RawValue::from_word(word).as_object()?;
        if !self.is_live_object(o) {
            return None;
        }
        match &self.obj_for_kind(o).kind {
            ObjectKind::Native(n) if n.special == NativeSpecial::None => {
                Some((o, n.f as usize, n.realm))
            }
            _ => None,
        }
    }

    /// A `Call` of compiled code (through `op`) whose callee the backend
    /// identified as a built-in of realm `realm` (see
    /// [`Vm::jit_callee_native_info`]) and runs itself: `run` is the
    /// built-in's activation, as [`Vm::jit_call_native`] gives it one (the
    /// frame's pc past the call, the native stack checked, the callee's
    /// realm current). Its result goes to the accumulator; returns the
    /// next pc, or an exception's exit code. `run` must have read what it
    /// needs from the registers before anything that may collect garbage.
    pub fn jit_call_native_direct(
        &mut self,
        op: &JitCallOp,
        realm: crate::object::RealmId,
        run: impl FnOnce(&mut Vm) -> JsResult<RawValue>,
    ) -> i64 {
        let fi = self.frames.len() - 1;
        self.frames[fi].pc = op.pc as usize + 1;
        if let Err(e) = self.check_stack() {
            return self.jit_throw(e);
        }
        let saved = self.realm;
        self.realm = realm;
        let r = run(self);
        self.realm = saved;
        match r {
            Ok(v) => {
                self.acc = v;
                i64::from(op.pc) + 1
            }
            Err(e) => self.jit_throw(e),
        }
    }

    /// A call of a WebAssembly function that optimized code makes itself
    /// from inlined code with lazy inlined frames (design-jsir.md §14.25):
    /// the top frame's pc goes past its instruction `pc` (the call the
    /// inlined frames hang from), its virtual-frames word is `virt` and the
    /// frame limit is lowered by `levels` while `run` runs, with the native
    /// stack checked and realm `realm` current, as for
    /// [`Vm::jit_lazy_begin`] and [`Vm::jit_call_native_direct`]. The
    /// accumulator is left alone (`run` returns the result its own way).
    /// Returns 0, or an exception's exit code.
    pub fn jit_call_wasm(
        &mut self,
        pc: u32,
        virt: u64,
        levels: usize,
        realm: crate::object::RealmId,
        run: impl FnOnce(&mut Vm) -> JsResult<()>,
    ) -> i64 {
        let fi = self.frames.len() - 1;
        self.frames[fi].pc = pc as usize + 1;
        self.frames[fi].virt = virt;
        self.max_frames = self.max_frames.saturating_sub(levels);
        let r = match self.check_stack() {
            Ok(()) => {
                let saved = self.realm;
                self.realm = realm;
                let r = run(self);
                self.realm = saved;
                r
            }
            Err(e) => Err(e),
        };
        let code = match r {
            Ok(()) => 0,
            Err(e) => self.jit_throw(e),
        };
        if let Some(f) = self.frames.get_mut(fi) {
            f.virt = 0;
        }
        self.max_frames += levels;
        code
    }

    /// `GetNamed` (`set`: `SetNamed` of `value`) of an inlined callee
    /// through its site `site` on receiver `recv`, with lazy inlined frames
    /// (design-jsir.md §14.25): when the site's head applies to the receiver
    /// (an accessor, usually: the getter or setter runs as a nested call
    /// while the top frame's virtual-frames word is `virt` and the frame
    /// limit is lowered by `levels`), or for an access of a property named
    /// by the string `name` (`[[Get]]`, or `[[Set]]` failing loudly in
    /// `strict` code, with the frames described; design-jsir.md §14.26 for
    /// stores). Returns `None` (nothing done) otherwise: compiled code materializes
    /// the frames and lets the VM run the instruction. Else 0 (a load's
    /// result in the accumulator) or an exception's exit code.
    ///
    /// `pc`: the instruction of the top frame the inlined frames hang from
    /// (its call, or `new`). Whatever may throw or run JavaScript runs with
    /// the frame's pc past it, as for a call: the interpreter looks for the
    /// frame's handler there when compiled code has left with the exception,
    /// and stack traces report that line.
    #[allow(clippy::too_many_arguments)]
    pub fn jit_lazy_accessor(
        &mut self,
        site: &oxide_js_bytecode::code::InlineCache,
        recv: RawValue,
        value: RawValue,
        name: RawValue,
        set: bool,
        strict: bool,
        virt: u64,
        levels: usize,
        pc: u32,
    ) -> Option<i64> {
        use crate::ic::{self, LoadHit, StoreHit};
        use crate::icstats::{self, C};
        let h = site.0[0].get();
        let mut hit = None;
        // The property's name, when it is a string constant.
        let nm = match name.unpack() {
            crate::value::Raw::String(p) => Some(self.shapes.prims.str(p).clone()),
            _ => None,
        };
        if let Some(o) = recv.as_object() {
            let (ob, guard) = self.recv_view(o);
            let applies = guard == ic::head_shape(h)
                && if set {
                    ic::store_ok(h, &ob)
                } else {
                    ic::load_ok(h, &ob, false)
                };
            if applies && set {
                drop(ob);
                let v = self.shapes.prims.val(&value);
                match self.ic_store_hit(site, o, h, &v) {
                    StoreHit::Done => return Some(self.lazy_note(0, "head-store")),
                    StoreHit::Setter(s) => hit = Some((Some(s), vec![v])),
                    StoreHit::Miss => {}
                }
            } else if applies {
                let h2 = self.ic_load_hit(site, o, &ob, h);
                drop(ob);
                match h2 {
                    Some(LoadHit::Raw(v)) => {
                        self.acc = v;
                        return Some(self.lazy_note(0, "head-load"));
                    }
                    Some(LoadHit::Getter(g)) => hit = Some((g, Vec::new())),
                    None => {}
                }
            } else {
                // The site's polymorphic entries, then the megamorphic
                // cache (as the interpreter's `GetNamed` / `SetNamed`
                // misses): a polymorphic site of an inlined callee would
                // otherwise take the generic lookup at every access.
                let pic = ic::pic_find(site, guard).filter(|&e| {
                    if set {
                        ic::store_ok(e, &ob)
                    } else {
                        ic::load_ok(e, &ob, false)
                    }
                });
                drop(ob);
                if let Some(e) = pic {
                    if set {
                        let v = self.shapes.prims.val(&value);
                        let r = self.shapes.prims.raw_heap(&v);
                        if self.obj_set_slot_raw(o, ic::head_slot(e), r) {
                            return Some(self.lazy_note(0, "pic-store"));
                        }
                    } else if let Some(v) = self.slot_of(o, ic::head_slot(e)) {
                        self.lazy_verify(o, nm.as_ref(), v);
                        self.acc = v;
                        return Some(self.lazy_note(0, "pic-load"));
                    }
                }
                if guard != crate::shape::DICT_GUARD
                    && let Some(n) = &nm
                {
                    if set {
                        let v = self.shapes.prims.val(&value);
                        match self.mega_store(site, o, guard, n, &v) {
                            StoreHit::Done => return Some(self.lazy_note(0, "mega-store")),
                            StoreHit::Setter(s) => hit = Some((Some(s), vec![v])),
                            StoreHit::Miss => {}
                        }
                    } else {
                        let (ob, _) = self.recv_view(o);
                        let h2 = self.mega_load(site, o, &ob, guard, n, false);
                        drop(ob);
                        match h2 {
                            Some(LoadHit::Raw(v)) => {
                                self.lazy_verify(o, nm.as_ref(), v);
                                self.acc = v;
                                return Some(self.lazy_note(0, "mega-load"));
                            }
                            Some(LoadHit::Getter(g)) => hit = Some((g, Vec::new())),
                            None => {}
                        }
                    }
                }
            }
        }
        // Neither: a load of a named property, as `[[Get]]` (any receiver:
        // its errors do not depend on the frame).
        let key = match (&hit, &nm) {
            (None, Some(s)) => Some(crate::value::PropertyKey::from_str_value(s.clone())),
            (None, None) => return None,
            _ => None,
        };
        if let Some((None, _)) = hit {
            self.acc = RawValue::Undefined;
            return Some(self.lazy_note(0, "no-getter"));
        }
        if icstats::on() {
            let what = match (&hit, set) {
                (Some(_), false) => "getter",
                (Some(_), true) => "setter",
                (None, false) => "generic-load",
                (None, true) => "generic-store",
            };
            let n = nm
                .as_ref()
                .map(crate::value::JsStr::to_rust_string)
                .unwrap_or_default();
            icstats::named(C::JitLazyAccessor, &format!("{what} {n}"));
        }
        let recv_v = self.shapes.prims.val(&recv);
        let fi = self.frames.len() - 1;
        self.frames[fi].pc = pc as usize + 1;
        self.frames[fi].virt = virt;
        self.max_frames = self.max_frames.saturating_sub(levels);
        // The receiver's shape before a generic store (for its cache entry).
        let before = match (&key, set, recv.as_object()) {
            (Some(_), true, Some(o)) => self.obj(o).props.shape(),
            _ => None,
        };
        let r = match (hit, &key) {
            (Some((Some(f), args)), _) => self.call(&Value::Object(f), recv_v.clone(), &args),
            (_, Some(k)) if set => {
                let v = self.shapes.prims.val(&value);
                self.shapes.named_store.set(true);
                let r = self
                    .set_v(&recv_v, k.clone(), v, strict)
                    .map(|()| Value::Undefined);
                self.shapes.named_store.set(false);
                r
            }
            (_, Some(k)) => self.get_v(&recv_v, k),
            _ => Ok(Value::Undefined),
        };
        self.frames[fi].virt = 0;
        self.max_frames += levels;
        // A generic access fills the site and the megamorphic cache, as the
        // interpreter's slow paths do, so the next one hits.
        if r.is_ok()
            && let (Some(k), Value::Object(o)) = (&key, &recv_v)
            && self.is_live_object(*o)
        {
            let scratch = oxide_js_bytecode::code::InlineCache::default();
            let filled = if set {
                self.ic_fill_store(&scratch, *o, k, before)
            } else {
                self.ic_fill_load(&scratch, *o, k)
            };
            if filled.is_ok() && ic::head_kind(scratch.0[0].get()) != ic::kind::EMPTY {
                ic::install(site, &scratch);
                if let crate::value::PropertyKey::String(n) = k {
                    self.mega_put(n, set, &scratch);
                }
            }
        }
        Some(match r {
            Ok(v) => {
                if set {
                    // `SetNamed` leaves the accumulator as it was.
                    self.acc = value;
                } else {
                    self.set_acc(&v);
                }
                0
            }
            Err(t) => self.jit_throw(t),
        })
    }

    /// The cross-check of `OXJS_IC_VERIFY` for a load of property `name`
    /// of `o` that [`Vm::jit_lazy_accessor`] answered from a cache entry.
    fn lazy_verify(
        &self,
        o: crate::value::ObjRef,
        name: Option<&crate::value::JsStr>,
        v: RawValue,
    ) {
        if crate::icstats::verify()
            && let Some(n) = name
        {
            let key = crate::value::PropertyKey::String(n.clone());
            self.ic_verify_load(o, &key, &crate::ic::LoadHit::Raw(v));
        }
    }

    /// Counts a cache hit of [`Vm::jit_lazy_accessor`] (`OXJS_IC_STATS`);
    /// returns `r`.
    #[inline]
    fn lazy_note(&self, r: i64, what: &str) -> i64 {
        if crate::icstats::on() {
            crate::icstats::named(crate::icstats::C::JitLazyAccessor, what);
        }
        r
    }

    /// The function `new ctor(...)`'s receivers inherit as property `name`
    /// (a string raw value): a data property of `ctor.prototype` or of its
    /// prototype chain (eight levels at most) holding an object, as handle
    /// bits. What optimized code expects `this.initialize` to be in an
    /// inlined `Class.create` constructor (design-jsir.md §14.26; a guard
    /// on the function's code checks it). Runs no JavaScript.
    pub fn jit_proto_method(&self, ctor_bits: u64, name: RawValue) -> Option<u64> {
        use crate::value::{ObjRef, PropertyKey};
        let ctor = ObjRef::from_bits(ctor_bits);
        if !self.is_live_object(ctor) || self.proto_pending(ctor) {
            return None;
        }
        let proto = self
            .try_obj(ctor)?
            .props
            .get_data(&self.shapes, &PropertyKey::from_static("prototype"))?
            .as_object()?;
        let Value::String(s) = self.shapes.prims.val(&name) else {
            return None;
        };
        let key = PropertyKey::from_str_value(s);
        let mut cur = Some(proto);
        for _ in 0..8 {
            let o = cur?;
            let ob = self.try_obj(o)?;
            if ob.props.contains(&self.shapes, &key) {
                return ob
                    .props
                    .get_data(&self.shapes, &key)?
                    .as_object()
                    .map(ObjRef::to_bits);
            }
            cur = ob.proto;
        }
        None
    }

    /// Clears the virtual frames of frame `fi` (compiled code returned from
    /// a call out of inlined code another way than the direct return) and
    /// gives their `levels` back to the frame limit (compiled code lowers
    /// [`Vm::max_frames`] by their number while they exist).
    pub fn jit_lazy_done(&mut self, fi: usize, levels: usize) {
        if let Some(f) = self.frames.get_mut(fi) {
            f.virt = 0;
        }
        self.max_frames += levels;
    }
}

/// Pointers into the VM for the top frame, valid until the value stack or
/// the frame stack is next resized (any call into the VM may do that).
#[derive(Debug, Clone, Copy)]
pub struct JitFrame {
    /// Register 0.
    pub regs: *mut RawValue,
    /// Argument 0.
    pub args: *mut RawValue,
    /// The frame's `this` value.
    pub this: *mut RawValue,
    /// Number of arguments passed.
    pub argc: u32,
}

/// Where compiled code finds things in memory (see [`Vm::jit_layout`]).
///
/// Objects live in the GC heap's cell array: the cell of handle `(i, g)`
/// is at `base + i * stride`, where `base` is the `usize` at offset
/// `heap_base` of the `Vm` (re-read after anything that may allocate). The
/// table has `len` slots, the `usize` at offset `heap_len` (re-read like
/// `heap_base`; it shrinks when a collection releases free slots at its
/// end, so a stale handle may be past it: compiled code compares `i`
/// with it before reading the slot). It is live iff its `u32` at `slot_tag` is `slot_occupied` and its `u32` at
/// `slot_generation` is `g`. The [`Cell`](crate::heap::Cell) is at `cell`
/// within the slot: a tag byte ([`CELL_OBJECT`] for objects), the
/// [`JsObject`](crate::object::JsObject) at `object` within the cell. All
/// other offsets are relative to the object, or to the enum or field named:
///
/// * `kind`: the [`ObjectKind`](crate::object::ObjectKind), a tag byte
///   (see [`crate::object::kind_tags`]); `array_length`: an Array's
///   `length` (`u32`) within the kind.
/// * `proto`: the `Option<ObjRef>` prototype (its layout is not defined;
///   the backend measures it).
/// * `named`: the named-property storage, a tag byte ([`NAMED_SHAPED`]
///   for shaped storage) with the shape id (`u32`) at `named_shape`, the
///   number of slot words (`u16`) at `named_len`, the first
///   `inline_slots` words at `named_inline` (8 bytes each, raw values) and
///   at `named_overflow` the address of a `Vec` of raw values holding the
///   words from `inline_slots` on (0 when the object never had more). A
///   slot word of an object whose shape an inline cache guards on is what
///   the cache recorded for that shape (a data property's value for the
///   kinds compiled code reads in place; see
///   [`PropertyMap`](crate::shape::PropertyMap)), and the object has it:
///   `named_len` is the same for all objects of a shape. The inline words
///   from `named_len` on hold `undefined` and may be read (never as a
///   property) but not written, except to append. Appending a word is
///   writing it (inline, or by pushing it onto the overflow `Vec`),
///   incrementing `named_len` and storing the new shape.
/// * a [`RawSlot`](crate::shape::RawSlot) (dictionary entries, see
///   [`JitIcLayout`]): a tag byte ([`SLOT_DATA`] for data properties) with
///   the value at `slot_value`.
/// * `elements`: the indexed storage, a tag byte ([`ELEMENTS_DENSE`] for
///   dense elements) with the `Vec<Value>` at `dense`.
///
/// `Vec`'s own layout is not defined either; the backend measures it.
///
/// **Write barrier.** The heap is generational (see `oxide_js_gc`): before
/// compiled code stores a value into object `(i, g)` in place, it must
/// read the cell's flag byte at `flags + i`, where `flags` is the `usize`
/// at offset `heap_flags` of the `Vm` (re-read like `heap_base`), and if
/// `flag & barrier_mask == barrier_value` and the stored value is a young
/// object or one an incremental marking in progress has not marked yet
/// (its own flag byte `f` has `f & young_mask != old_flag`) call
/// [`Vm::jit_write_barrier`] for the object (or leave the store to the
/// VM). A compact value: [`Vm::jit_value_barrier`] decides.
///
/// **Compact objects** (`docs/design-nursery.md` §3.3, stage 4b): an
/// object handle whose index has [`COMPACT_BIT`](crate::COMPACT_BIT) set
/// names a compact cell, never a slot of the cell table. Its index without
/// the bit is a word `w` of the compact space; the cell starts at
/// `table[w >> CHUNK_SHIFT] + (w & (CHUNK_WORDS - 1)) * 8`, where `table`
/// is the `usize` at offset `compact_table` of the `Vm` (re-read like
/// `heap_base`) and `w >> CHUNK_SHIFT` is below the `usize` at offset
/// `compact_len` (true for every live handle). Word 0 is the header (see
/// [`compact_header`](crate::compact_header): the shape id in the low 32
/// bits, the flags at bits 48..56, the capacity at 56..64), word 1 the
/// prototype, words 2.. the slots: slot `i` of the shape is at
/// `cell + 16 + 8 * i`, and a shape's slot count never exceeds the cell's
/// capacity. A forwarded or dead cell has a reserved shape id no inline
/// cache records. A compact object is ordinary, extensible, shaped and
/// has no elements. **Its barrier**: before compiled code stores into it
/// in place, if its flags `& (OLD | REMEMBERED) == OLD` and the value is
/// an object or a primitive-table entry, it calls
/// [`Vm::jit_write_barrier`] (or leaves the store to the VM). Adding a
/// property in place by a cached transition from shape `s` to `t` (one
/// more slot, below the capacity) writes the new slot, then the shape in
/// the header (32 bits at offset 0); `s` has a transition, so it is not a
/// stable shape and nothing else is due.
/// Where the strings of the primitive table are: the entries are a `Vec`
/// at offset `entries` of the `Vm` (re-read like `heap_base`: it moves when
/// the table grows), `entry_size` bytes each, and the entry of a string
/// word (its low 32 bits index it; it is live while the word is in a
/// register) holds the string's `JsStr` at `entry_str` (see
/// `JsStr::jit_len_layout` for its length).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct JitStringLayout {
    pub entries: usize,
    pub entry_size: usize,
    pub entry_str: usize,
}

/// Where compiled code probes the keyed megamorphic cache (the module docs
/// of [`crate::ic`]): a `Vec` at offset `table` of the `Vm` (empty until
/// its first entry), `entry` bytes per entry, the entry's key
/// (`Option<JsStr>`: the string's one pointer, null for none) at `name` and
/// its site words at `ic`. The entry of a shape and a key string is at the
/// index [`ic::KEYED_HASH_SHAPE`](crate::ic::KEYED_HASH_SHAPE) describes,
/// or that index with its low bit flipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct JitKeyedLayout {
    pub table: usize,
    pub entry: usize,
    pub name: usize,
    pub ic: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct JitLayout {
    pub heap_base: usize,
    pub heap_flags: usize,
    pub heap_len: usize,
    pub barrier_mask: u8,
    pub barrier_value: u8,
    pub old_flag: u8,
    pub young_mask: u8,
    pub stride: usize,
    pub slot_tag: usize,
    pub slot_occupied: u32,
    pub slot_generation: usize,
    pub cell: usize,
    pub object: usize,
    pub proto: usize,
    pub extensible: usize,
    pub kind: usize,
    pub array_length: usize,
    pub named: usize,
    pub named_shape: usize,
    pub named_len: usize,
    pub named_inline: usize,
    pub named_overflow: usize,
    pub inline_slots: usize,
    pub slot_value: usize,
    pub elements: usize,
    pub dense: usize,
    /// The primitive table's escaped bitset (`Vec<u64>`, a bit per entry)
    /// within the VM: compiled code skips the escape helper for entries
    /// whose bit is set.
    pub escaped: usize,
    /// Offsets within `Vm` of the compact space's chunk table address and
    /// length (see above).
    pub compact_table: usize,
    pub compact_len: usize,
}

/// Where compiled code finds the frame stack, for calls between compiled
/// functions in machine code (see [`Vm::jit_frame_layout`]). Offsets are
/// within `Vm` (`frames`, `stack`: the `Vec`s of frame records and values;
/// `realm`: the current realm, a `u32`; `max_frames`: a `usize`), within a
/// frame record (`frame_*`; `frame_size` bytes each) or within a bytecode
/// function's [`FunctionData`](crate::object::FunctionData) (`fn_*`), which
/// the function object's kind holds boxed (the box pointer at `kind_box`
/// within the kind).
///
/// Compiled code may push a frame record by copying one the VM pushed for
/// the same callee code (a *template*: `code` is an `Rc` whose strong count
/// is the first word it points to, which compiled code increments), with
/// `base`, `argc`, `regs`, `this`, `env`, `func` and `script_or_module`
/// replaced, and pop it again (dropping the values above `base` and
/// decrementing the count) when the callee returns, as long as nothing
/// else changed the frame stack. Templates come from
/// [`Vm::jit_template_this_mode`]-approved frames only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct JitFrameLayout {
    pub frames: usize,
    pub stack: usize,
    pub realm: usize,
    pub max_frames: usize,
    pub frame_size: usize,
    pub frame_code: usize,
    pub frame_pc: usize,
    pub frame_base: usize,
    pub frame_argc: usize,
    pub frame_regs: usize,
    pub frame_env: usize,
    pub frame_this: usize,
    pub frame_func: usize,
    pub frame_realm: usize,
    pub frame_sm: usize,
    pub frame_virt: usize,
    pub kind_box: usize,
    pub fn_code: usize,
    pub fn_env: usize,
    pub fn_realm: usize,
    pub fn_sm: usize,
}

/// Where compiled code finds what its inline caches read in place, beyond
/// [`JitLayout`] (see [`Vm::jit_ic_layout`]):
///
/// * environments: the [`Env`](crate::heap::Env) at `env` within a cell
///   tagged [`CELL_ENV`], its `Option<EnvRef>` parent at `env_parent`
///   (laid out like an `Option<ObjRef>`), its kind (a tag byte, [`ENV_DECL`]
///   for declarative records) at `env_kind`, and a declarative record's
///   slot and import vectors at `env_slots` / `env_imports` (relative to
///   the kind). A frame record's environment is at `frame_env`
///   ([`JitFrameLayout`]).
/// * globals: the realms (`Vec<Realm>` at `realms` within `Vm`, each
///   `realm_size` bytes) with the global object's handle at `realm_global`
///   and the lexical bindings (`Vec`, `lex_size` bytes each, the value at
///   `lex_value`, the `const` flag byte at `lex_const`) at `realm_lex`;
///   dictionary storage (tag [`NAMED_DICT`]) boxes its dictionary at 8,
///   whose entry vector is at `dict_entries` (`dict_entry` bytes each, the
///   slot at `dict_slot` and the attribute byte at `dict_attrs` within a
///   present entry) and epoch (`u32`) at `dict_epoch`. Global sites are
///   described in [`crate::ic`]; a dictionary entry the site's epoch
///   guards is present, and only replaced by one with the same attributes
///   and slot kind.
/// * typed arrays: the kind's box (at [`JitFrameLayout::kind_box`]) holds
///   the [`TypedArrayData`](crate::object::TypedArrayData): element type
///   (a [`TypedKind`](crate::object::TypedKind) byte) at `ta_kind`, buffer
///   handle at `ta_buffer`, byte offset (`usize`) at `ta_offset` and the
///   `Option<usize>` length at `ta_length`; an ArrayBuffer's box holds the
///   [`ArrayBufferData`](crate::object::ArrayBufferData), whose bytes'
///   address (`usize`, 0 when detached) is at `ab_addr` and length
///   (`usize`) at `ab_len` (see [`Bytes`](crate::object::Bytes)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct JitIcLayout {
    pub env: usize,
    pub env_parent: usize,
    pub env_kind: usize,
    pub env_slots: usize,
    pub env_imports: usize,
    pub realms: usize,
    pub realm_size: usize,
    pub realm_global: usize,
    pub realm_lex: usize,
    pub lex_size: usize,
    pub lex_value: usize,
    pub lex_const: usize,
    pub dict_entries: usize,
    pub dict_epoch: usize,
    pub dict_entry: usize,
    pub dict_slot: usize,
    pub dict_attrs: usize,
    pub ta_kind: usize,
    pub ta_buffer: usize,
    pub ta_offset: usize,
    pub ta_length: usize,
    pub ab_addr: usize,
    pub ab_len: usize,
}

/// Tag of a [`Cell`](crate::heap::Cell) holding an environment.
pub const CELL_ENV: u8 = 1;
/// Tag of a declarative [`EnvKind`](crate::heap::EnvKind).
pub const ENV_DECL: u8 = 0;
/// Tag of dictionary named-property storage.
pub const NAMED_DICT: u8 = 1;

/// Tag of a [`Cell`](crate::heap::Cell) holding an object.
pub const CELL_OBJECT: u8 = 0;
/// Tag of shaped named-property storage.
pub const NAMED_SHAPED: u8 = 0;
/// Tag of a data [`RawSlot`](crate::shape::RawSlot).
pub const SLOT_DATA: u8 = 0;
/// Tag of dense [`Elements`](crate::shape::Elements).
pub const ELEMENTS_DENSE: u8 = 0;

/// The default number of calls plus loop iterations before a code block
/// is compiled.
pub const DEFAULT_THRESHOLD: u32 = 500;

/// Largest code block (in instructions) the VM offers to the backend.
pub const MAX_INSNS: usize = 50_000;

/// Code blocks up to this many instructions tier up after the threshold
/// of [`Vm::set_jit`]; a larger one needs that many calls plus loop
/// iterations per `SIZE_STEP` instructions (a 1000-instruction function
/// about 8×). Compiling costs about 60–100 µs per instruction (on a
/// background thread) and its gain grows with how often the code runs,
/// not with its size: a large function run a few hundred times while a
/// page starts is not worth its compile time, a loop-heavy one still
/// reaches the threshold within its first calls. `OXJS_JIT_SIZE_STEP=0`
/// turns the scaling off.
pub const SIZE_STEP: usize = 128;

/// The `SIZE_STEP` in effect (`OXJS_JIT_SIZE_STEP`, 0: no scaling).
fn size_step() -> usize {
    static STEP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *STEP.get_or_init(|| {
        std::env::var("OXJS_JIT_SIZE_STEP")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(SIZE_STEP)
    })
}

/// The tier-up threshold of a code block of `insns` instructions.
pub fn tier_up_threshold(threshold: u32, insns: usize) -> u32 {
    let step = size_step();
    if step == 0 || insns < 2 * step {
        return threshold;
    }
    let factor = u32::try_from(insns / step).unwrap_or(u32::MAX);
    threshold.saturating_mul(factor)
}

/// How the interpreter continues after compiled code returned.
pub(crate) enum Resume {
    /// Interpret the frame from this pc.
    At(usize),
    /// Continue with the (new) top frame.
    Frames,
    /// Unwind this exception.
    Throw(Throw),
}

impl Vm {
    /// Installs (or with `None` removes) a JIT backend. Code blocks are
    /// compiled once they have run `threshold` calls plus loop iterations
    /// (0: on first execution).
    pub fn set_jit(&mut self, backend: Option<Rc<dyn JitBackend>>, threshold: u32) {
        self.jit = backend;
        self.jit_threshold = threshold;
    }

    /// The memory layout compiled code may rely on (see [`JitLayout`]).
    pub fn jit_layout(&self) -> Option<JitLayout> {
        use crate::heap::Cell;
        use crate::object::{JsObject, ObjectKind};
        use crate::shape::RawSlot;
        let heap = self.heap.raw_layout()?;
        let global = self.realms.first()?.global;
        let cell = self.heap.get(global.0);
        let object = match cell {
            Cell::Object(o) => std::ptr::from_ref(o) as usize - std::ptr::from_ref(cell) as usize,
            Cell::Env(_) => return None,
        };
        let kind = ObjectKind::Array {
            length: 0,
            length_writable: true,
        };
        let array_length = match &kind {
            ObjectKind::Array { length, .. } => {
                std::ptr::from_ref(length) as usize - std::ptr::from_ref(&kind) as usize
            }
            _ => return None,
        };
        let slot = RawSlot::Data(RawValue::Undefined);
        let slot_value = match &slot {
            RawSlot::Data(v) => std::ptr::from_ref(v) as usize - std::ptr::from_ref(&slot) as usize,
            RawSlot::Accessor(..) => return None,
        };
        let po = crate::shape::jit_offsets()?;
        let props = std::mem::offset_of!(JsObject, props);
        Some(JitLayout {
            heap_base: std::mem::offset_of!(Vm, heap) + heap.base_offset,
            heap_flags: std::mem::offset_of!(Vm, heap) + heap.flags_offset,
            heap_len: std::mem::offset_of!(Vm, heap) + heap.len_offset,
            barrier_mask: heap.barrier_mask,
            barrier_value: heap.barrier_value,
            old_flag: heap.old_flag,
            young_mask: heap.young_mask,
            stride: heap.stride,
            slot_tag: heap.tag_offset,
            slot_occupied: heap.occupied,
            slot_generation: heap.generation_offset,
            cell: heap.value_offset,
            object,
            proto: std::mem::offset_of!(JsObject, proto),
            extensible: std::mem::offset_of!(JsObject, extensible),
            kind: std::mem::offset_of!(JsObject, kind),
            array_length,
            named: props + po.named,
            named_shape: po.shape,
            named_len: po.len,
            named_inline: po.inline,
            named_overflow: po.overflow,
            inline_slots: crate::shape::INLINE_SLOTS,
            slot_value,
            elements: props + po.elements,
            dense: po.dense,
            escaped: std::mem::offset_of!(Vm, shapes)
                + crate::shape::Shapes::prims_offset()
                + crate::prims::Prims::escaped_offset(),
            compact_table: std::mem::offset_of!(Vm, heap) + heap.compact_table_offset,
            compact_len: std::mem::offset_of!(Vm, heap) + heap.compact_len_offset,
        })
    }

    /// Where compiled code finds the strings of the primitive table (see
    /// [`JitStringLayout`]).
    pub fn jit_string_layout(&self) -> JitStringLayout {
        let (entries, entry_size, entry_str) = crate::prims::Prims::string_entry_layout();
        JitStringLayout {
            entries: std::mem::offset_of!(Vm, shapes)
                + crate::shape::Shapes::prims_offset()
                + entries,
            entry_size,
            entry_str,
        }
    }

    /// Where compiled code probes the keyed megamorphic cache (see
    /// [`JitKeyedLayout`]).
    pub fn jit_keyed_layout(&self) -> JitKeyedLayout {
        let (entry, name, ic) = crate::ic::mega_entry_layout();
        JitKeyedLayout {
            table: std::mem::offset_of!(Vm, keyed_mega),
            entry,
            name,
            ic,
        }
    }

    /// `OXJS_IC_VERIFY=1`: checks what compiled code read from the keyed
    /// megamorphic cache for `recv[key]` against a lookup: the value word `v`,
    /// or with `has` whether `key` is an own property. Panics if it is
    /// wrong.
    pub fn jit_verify_keyed(&self, recv: RawValue, key: RawValue, v: u64, has: bool) {
        let (Some(o), crate::value::Raw::String(p)) = (recv.as_object(), key.unpack()) else {
            panic!("OXJS_IC_VERIFY: compiled code probed the keyed table for another key");
        };
        let s = self.shapes.prims.str(p).clone();
        assert!(
            s.as_array_index().is_none(),
            "OXJS_IC_VERIFY: an array index in the keyed table"
        );
        let key = crate::value::PropertyKey::String(s);
        let v = RawValue::from_word(v);
        if has {
            assert_eq!(
                self.obj(o).props.attrs(&self.shapes, &key).is_some(),
                matches!(v.unpack(), crate::value::Raw::Bool(true)),
                "OXJS_IC_VERIFY: compiled code's hasOwnProperty is wrong"
            );
        } else {
            self.ic_verify_load(o, &key, &crate::ic::LoadHit::Raw(v));
        }
    }

    /// The `JsStr` of primitive table entry `i` and its address, if the
    /// entry is a string (for checking [`JitStringLayout`]).
    pub fn jit_string_entry(&self, i: u32) -> Option<(&crate::value::JsStr, usize)> {
        let s = self.shapes.prims.entry_str(i)?;
        Some((s, std::ptr::from_ref(s) as usize))
    }

    /// The layout of what inline caches in compiled code read in place
    /// (see [`JitIcLayout`]); `None` if it cannot be measured.
    pub fn jit_ic_layout(&self) -> Option<JitIcLayout> {
        use crate::heap::{Cell, DeclEnv, Env, EnvKind};
        use crate::object::{ArrayBufferData, Bytes, TypedArrayData};
        use crate::realm::{LexBinding, Realm};
        use std::mem::offset_of;
        let genv = self.realms.first()?.global_env;
        let cell = self.heap.get(genv.0);
        let env = match cell {
            Cell::Env(e) => std::ptr::from_ref(e) as usize - std::ptr::from_ref(cell) as usize,
            Cell::Object(_) => return None,
        };
        // A declarative record's payload follows the kind's tag byte at its
        // alignment (`repr(u8)`).
        let decl = std::mem::align_of::<DeclEnv>().max(1);
        let (dict_entries, dict_epoch, dict_entry, dict_slot, dict_attrs) =
            crate::shape::jit_dict_offsets();
        if std::mem::size_of::<EnvKind>() <= decl {
            return None;
        }
        Some(JitIcLayout {
            env,
            env_parent: offset_of!(Env, parent),
            env_kind: offset_of!(Env, kind),
            env_slots: decl + offset_of!(DeclEnv, slots),
            env_imports: decl + offset_of!(DeclEnv, imports),
            realms: offset_of!(Vm, realms),
            realm_size: std::mem::size_of::<Realm>(),
            realm_global: offset_of!(Realm, global),
            realm_lex: offset_of!(Realm, global_lex_values),
            lex_size: std::mem::size_of::<LexBinding>(),
            lex_value: offset_of!(LexBinding, value),
            lex_const: offset_of!(LexBinding, is_const),
            dict_entries,
            dict_epoch,
            dict_entry,
            dict_slot,
            dict_attrs,
            ta_kind: offset_of!(TypedArrayData, kind),
            ta_buffer: offset_of!(TypedArrayData, buffer),
            ta_offset: offset_of!(TypedArrayData, offset),
            ta_length: offset_of!(TypedArrayData, length),
            ab_addr: offset_of!(ArrayBufferData, bytes) + offset_of!(Bytes, addr),
            ab_len: offset_of!(ArrayBufferData, bytes) + offset_of!(Bytes, len),
        })
    }

    /// The frame stack layout compiled code may rely on to push and pop
    /// frames itself (see [`JitFrameLayout`]).
    pub fn jit_frame_layout(&self) -> JitFrameLayout {
        use crate::interp::ActiveFrame;
        use crate::object::{FunctionData, ObjectKind, TypedArrayData, TypedKind};
        use std::mem::offset_of;
        // The box of a boxed kind (`repr(u8)`: the payload follows the tag
        // at its alignment); measured on a kind that is cheap to make.
        let kind = ObjectKind::TypedArray(Box::new(TypedArrayData {
            kind: TypedKind::Uint8,
            buffer: self
                .realms
                .first()
                .map_or(crate::value::ObjRef::from_bits(0), |r| r.global),
            offset: 0,
            length: None,
        }));
        let kind_box = match &kind {
            ObjectKind::TypedArray(b) => {
                std::ptr::from_ref(b) as usize - std::ptr::from_ref(&kind) as usize
            }
            _ => 0,
        };
        JitFrameLayout {
            frames: offset_of!(Vm, frames),
            stack: offset_of!(Vm, stack),
            realm: offset_of!(Vm, realm),
            max_frames: offset_of!(Vm, max_frames),
            frame_size: std::mem::size_of::<ActiveFrame>(),
            frame_code: offset_of!(ActiveFrame, code),
            frame_pc: offset_of!(ActiveFrame, pc),
            frame_base: offset_of!(ActiveFrame, base),
            frame_argc: offset_of!(ActiveFrame, argc),
            frame_regs: offset_of!(ActiveFrame, regs),
            frame_env: offset_of!(ActiveFrame, env),
            frame_this: offset_of!(ActiveFrame, this),
            frame_func: offset_of!(ActiveFrame, func),
            frame_realm: offset_of!(ActiveFrame, realm),
            frame_sm: offset_of!(ActiveFrame, script_or_module),
            frame_virt: offset_of!(ActiveFrame, virt),
            kind_box,
            fn_code: offset_of!(FunctionData, code),
            fn_env: offset_of!(FunctionData, env),
            fn_realm: offset_of!(FunctionData, realm),
            fn_sm: offset_of!(FunctionData, script_or_module),
        }
    }

    /// Whether the top frame (just pushed for a call by compiled code) may
    /// serve as a frame template (see [`JitFrameLayout`]): a plain call
    /// (not `[[Construct]]`) of a bytecode function compiled by the running
    /// backend. Returns how its `this` is bound: `Some(true)` as passed
    /// (strict code and arrows), `Some(false)` sloppy (objects as passed,
    /// `undefined` / `null` as the realm's global `this`, which is returned
    /// as a handle too), or `None` if it may not.
    pub fn jit_template_this_mode(&self) -> Option<(bool, u64)> {
        use oxide_js_bytecode::code::CodeKind;
        let f = self.frames.last()?;
        let state = f.code.jit.state.get();
        if f.construct
            || !matches!(f.result, RawValue::Empty)
            || !f.new_target.is_undefined()
            || f.func.is_none()
            || f.code.lazy.is_some()
            || state == 0
            || (state >> 32) as u32 != self.jit_running
        {
            return None;
        }
        let strict = f.code.kind == CodeKind::Arrow || f.code.strict;
        let global_this = self.realms.get(f.realm as usize)?.global_this.to_bits();
        Some((strict, global_this))
    }

    /// The lowest native stack address compiled code may call down to
    /// before calls between compiled functions go through the VM (which
    /// then bounds native recursion, see `jit_callee`).
    pub fn jit_native_stack_floor(&self) -> usize {
        let budget = (self.stack_limit / 4).min(crate::interp::DIRECT_CALL_STACK);
        self.stack_base.saturating_sub(budget)
    }

    /// The prototype of object `o` (for checking the backend's view of
    /// [`JitLayout::proto`]).
    pub fn jit_proto_of(&self, o: crate::value::ObjRef) -> Option<crate::value::ObjRef> {
        self.obj(o).proto
    }

    /// A shaped object with the bits of its slot words, in order, and its
    /// shape (for checking the backend's view of the named storage of
    /// [`JitLayout`]): %Object.prototype%, which has more words than a
    /// cell holds. `None` if it is not in shaped mode.
    pub fn jit_named_probe(&self) -> Option<(crate::value::ObjRef, u32, Vec<u64>)> {
        let realm = self.realms.get(self.realm as usize)?;
        let o = realm.intrinsics.object_prototype;
        let ob = self.try_obj(o)?;
        let shape = ob.props.shape()?;
        let n = ob.props.slot_count()?;
        let words = (0..n)
            .map(|i| ob.props.slot_raw(i).map(RawValue::bits))
            .collect::<Option<Vec<u64>>>()?;
        Some((o, shape, words))
    }

    /// The current realm's global object (for checking the backend's view
    /// of [`JitLayout`]).
    pub fn jit_global(&self) -> Option<crate::value::ObjRef> {
        self.realms.get(self.realm as usize).map(|r| r.global)
    }

    /// The address of the GC heap's cell array (for checking the backend's
    /// view of [`JitLayout::heap_base`]).
    pub fn jit_heap_base(&self) -> usize {
        self.heap.raw_base()
    }

    /// The address and length of the compact space's chunk table (for
    /// checking the backend's view of [`JitLayout::compact_table`]).
    pub fn jit_compact_table(&self) -> (usize, usize) {
        self.heap.compact().table_raw()
    }

    /// Whether compiled code should handle compact objects in place: they
    /// are being allocated, or some exist. Code compiled while this is
    /// false treats a compact receiver as a miss (correct, slower).
    pub fn jit_compact_objects(&self) -> bool {
        self.compact_on || self.heap.compact().table_raw().1 > 0
    }

    /// Whether some compact object was forwarded to a slot-table cell:
    /// code compiled from then on follows forwarded cells in place
    /// (`docs/design-nursery.md` §16; the check costs a load and a branch
    /// per compact access, so code compiled before any forward has none).
    pub fn jit_compact_forwarded(&self) -> bool {
        self.compact_counters.forwarded > 0
    }

    /// The address of the GC heap's cell flag array (for checking the
    /// backend's view of [`JitLayout::heap_flags`]).
    pub fn jit_heap_flags(&self) -> usize {
        self.heap.raw_flags()
    }

    /// The number of slots of the GC heap's cell array (for checking the
    /// backend's view of [`JitLayout::heap_len`]).
    pub fn jit_heap_len(&self) -> usize {
        self.heap.raw_len()
    }

    /// The write barrier for compiled code that stores into object `o` in
    /// place (see [`JitLayout`]): records that `o` may now refer to young
    /// objects. Allocates nothing and runs no JavaScript.
    pub fn jit_write_barrier(&mut self, o: crate::value::ObjRef) {
        self.heap.remember(o.0);
    }

    /// The write barrier for compiled code that stores object `v` into
    /// object `o` in place, when `o` needs it (see [`JitLayout`]) and `v`
    /// is compact: records `o` if `v` is young or not marked yet by the
    /// incremental marking in progress. Allocates nothing and runs no
    /// JavaScript.
    pub fn jit_value_barrier(&mut self, o: crate::value::ObjRef, v: crate::value::ObjRef) {
        if self.heap.is_young_ref(v.0) {
            self.heap.remember(o.0);
        }
    }

    /// Whether the write barrier would record object `o` (it survived a
    /// collection and was not recorded since); for tests.
    pub fn jit_needs_barrier(&self, o: crate::value::ObjRef) -> bool {
        self.heap.is_old(o.0) && !self.heap.is_remembered(o.0)
    }

    /// Whether a JIT backend is installed.
    pub fn jit_enabled(&self) -> bool {
        self.jit.is_some()
    }

    /// Offset of the accumulator within `Vm`, for compiled code (the
    /// accumulator is a [`Value`], see [`crate::value::layout`]).
    pub fn jit_acc_offset() -> usize {
        std::mem::offset_of!(Vm, acc)
    }

    /// Offset within `Vm` of the flag (a `bool`) telling whether an object
    /// with `[[IsHTMLDDA]]` exists (see [`Vm::set_html_dda`]): while it is
    /// false, every object is truthy and loosely unequal to `null`.
    pub fn jit_html_dda_offset() -> usize {
        std::mem::offset_of!(Vm, html_dda_used)
    }

    /// Whether the raw value word `bits` is valid now: an object reference
    /// to a live object cell of its generation, a string, symbol or BigInt
    /// reference to an occupied primitive-table entry of its kind, or a
    /// value that refers to nothing. For the JIT's root check under GC
    /// stress (`docs/design-jsir.md` §9.4): a reference compiled code held
    /// across a safepoint must have been kept alive.
    pub fn jit_check_root(&self, bits: u64) -> bool {
        use crate::value::Raw;
        match RawValue::from_word(bits).unpack() {
            Raw::Object(o) => self.is_live_object(o),
            Raw::String(_) | Raw::Symbol(_) | Raw::BigInt(_) => {
                self.shapes.prims.is_live(&RawValue::from_word(bits))
            }
            _ => true,
        }
    }

    /// Marks shape `shape` stable for optimized code (`docs/design-jsir.md`
    /// §7.4, [`crate::shape::Shapes::mark_stable`]) if the object whose raw
    /// value word is `obj` is live and has that shape now. Returns whether
    /// code may depend on it: while the shape stays stable, the object has
    /// it.
    pub fn jit_mark_stable(&self, obj: u64, shape: u32) -> bool {
        use crate::value::Raw;
        let Raw::Object(o) = RawValue::from_word(obj).unpack() else {
            return false;
        };
        // A forwarded compact object: compiled code would read the
        // compact cell's words, which moved.
        self.is_live_object(o)
            && (!o.is_compact() || self.c_unforwarded(o).is_some())
            && self.shape_of(o) == Some(shape)
            && self.shapes.mark_stable(shape)
    }

    /// Whether shape `shape` is still stable.
    pub fn jit_shape_stable(&self, shape: u32) -> bool {
        self.shapes.is_stable(shape)
    }

    /// The stable shapes broken since the last call.
    pub fn jit_take_broken(&self) -> Vec<u32> {
        self.shapes.take_broken()
    }

    /// The count of stable shapes broken so far (see
    /// [`Vm::jit_stable_epoch_offset`]).
    pub fn jit_stable_epoch(&self) -> u64 {
        self.shapes.stable_epoch()
    }

    /// The layout of shape `shape` (the canonical shape with its
    /// properties: shapes with one layout differ only in their prototype).
    pub fn jit_shape_layout(&self, shape: u32) -> Option<u32> {
        ((shape as usize) < self.shapes.len()).then(|| self.shapes.layout(shape))
    }

    /// Offset within `Vm` of the address (a `usize`) of the dense table of
    /// shape layouts (entry `i`, a `u32`, is the layout of shape `i`), for
    /// compiled code that accepts any shape of a layout
    /// (`docs/design-jsir.md` §14.17).
    pub fn jit_shape_layouts_offset() -> usize {
        std::mem::offset_of!(Vm, shapes) + crate::shape::Shapes::layouts_offset()
    }

    /// Offset within `Vm` of the stable-shape epoch (a `u64`), for
    /// compiled code that depends on stable shapes.
    pub fn jit_stable_epoch_offset() -> usize {
        std::mem::offset_of!(Vm, shapes) + crate::shape::Shapes::stable_epoch_offset()
    }

    /// Extends the top frame by `n` words of the value stack above its
    /// registers (`undefined` at first), unless it has them: the extra root
    /// slots of optimized code (`docs/design-jsir.md` §6.2), which the
    /// collector scans as part of the stack. Frames pushed later start above
    /// them; popping the frame truncates the stack at its base.
    pub fn jit_reserve_roots(&mut self, n: usize) {
        let Some(f) = self.frames.last() else {
            return;
        };
        let need = f.regs + f.code.num_regs as usize + n;
        if self.stack.len() < need {
            self.stack.resize(need, RawValue::Undefined);
        }
    }

    /// Pointers into the VM for the top frame (for compiled code).
    pub fn jit_frame(&mut self) -> JitFrame {
        let p = self.stack.as_mut_ptr();
        match self.frames.last_mut() {
            Some(f) => JitFrame {
                regs: p.wrapping_add(f.regs),
                args: p.wrapping_add(f.base),
                this: &raw mut f.this,
                argc: f.argc,
            },
            None => JitFrame {
                regs: p,
                args: p,
                this: &raw mut self.acc,
                argc: 0,
            },
        }
    }

    /// The native function behind the current realm's `<object>.<name>`
    /// built-in (`object` a global, e.g. `Math`), as an address, and the
    /// offset of a native function's behaviour within its
    /// [`NativeData`](crate::object::NativeData): compiled code guards a
    /// callee by it to run the built-in inline. Reads own data properties
    /// only (no getters run).
    pub fn jit_builtin(&self, object: &str, name: &str) -> Option<(usize, usize)> {
        use crate::object::{NativeData, ObjectKind};
        let realm = self.realms.get(self.realm as usize)?;
        let get = |o: crate::value::ObjRef, k: &str| {
            self.ordinary_get_own(o, &crate::value::PropertyKey::from(k))?
                .value
        };
        // `object` is a dotted path from the global object
        // (`String.prototype`).
        let mut holder = realm.global;
        for part in object.split('.') {
            let Value::Object(o) = get(holder, part)? else {
                return None;
            };
            holder = o;
        }
        let Value::Object(f) = get(holder, name)? else {
            return None;
        };
        match &self.obj_for_kind(f).kind {
            ObjectKind::Native(n) => Some((n.f as usize, std::mem::offset_of!(NativeData, f))),
            _ => None,
        }
    }

    /// The behaviour of the native function in register `reg` of the top
    /// frame, as an address (compared with [`Vm::jit_builtin`]'s): call
    /// feedback that recognizes built-ins by identity rather than by the
    /// name they were loaded with.
    pub fn jit_callee_native(&self, reg: u32) -> Option<usize> {
        use crate::object::ObjectKind;
        let top = self.frames.last()?;
        let o = self.stack.get(top.regs + reg as usize)?.as_object()?;
        match &self.obj_for_kind(o).kind {
            ObjectKind::Native(n) => Some(n.f as usize),
            _ => None,
        }
    }

    /// Register 0 of frame `index` (counted from the bottom of the frame
    /// stack), for compiled code writing a frame back after a helper pushed
    /// frames above it; valid like [`Vm::jit_frame`]'s pointers.
    pub fn jit_regs_of(&mut self, index: usize) -> *mut RawValue {
        let p = self.stack.as_mut_ptr();
        match self.frames.get(index) {
            Some(f) => p.wrapping_add(f.regs),
            None => p,
        }
    }

    /// The step budget of compiled code: `(budget, quantum)`, the
    /// instructions compiled code may run until its next safepoint and the
    /// budget at the last safepoint (so `quantum - budget` instructions ran
    /// since). One budget is shared by all compiled activations, nested or
    /// not, so step counting does not depend on how often compiled code is
    /// entered.
    pub fn jit_budget(&self) -> (i64, i64) {
        if self.heap.stress() {
            // Safepoint (and so collect) as often as possible.
            (self.jit_budget.min(1), self.jit_quantum)
        } else {
            (self.jit_budget, self.jit_quantum)
        }
    }

    /// Stores the budget of compiled code (see [`Vm::jit_budget`]).
    pub fn set_jit_budget(&mut self, budget: i64, quantum: i64) {
        self.jit_budget = budget;
        self.jit_quantum = quantum;
    }

    /// ToBoolean of the accumulator.
    pub fn jit_truthy_acc(&self) -> bool {
        self.truthy_raw(&self.acc)
    }

    /// A safepoint reached by compiled code at instruction `pc` of the top
    /// frame: garbage collection, interrupts and the step budget (charging
    /// the instructions run since the last one, see [`Vm::jit_budget`]).
    /// Returns 0, or [`EXIT_THROW`].
    pub fn jit_safepoint(&mut self, pc: u32) -> i64 {
        if let Some(f) = self.frames.last_mut() {
            f.pc = pc as usize;
        }
        match self.jit_charge() {
            Ok(()) => 0,
            Err(e) => {
                self.jit_pending = Some(e);
                EXIT_THROW
            }
        }
    }

    /// Charges the budget used since the last safepoint at a safepoint and
    /// starts a new quantum.
    pub(crate) fn jit_charge(&mut self) -> JsResult<()> {
        let used = (self.jit_quantum - self.jit_budget).clamp(1, i64::from(u32::MAX)) as u32;
        // A failed safepoint leaves the budget exhausted, so the next
        // attempt (after a caught interrupt, say) charges again.
        let q = i64::from(self.safepoint(self.jit_roots_mark, used)?.max(1));
        self.jit_budget = q;
        self.jit_quantum = q;
        Ok(())
    }

    /// Records an exception raised for compiled code (see [`EXIT_THROW`]).
    pub(crate) fn jit_throw(&mut self, t: Throw) -> i64 {
        self.jit_pending = Some(t);
        EXIT_THROW
    }

    fn jit_compile(&mut self, backend: &Rc<dyn JitBackend>, code: &CodeBlock) -> Option<u32> {
        // Generator and async code is compiled too: compiled code leaves
        // at every suspension (see `JitBackend`), and a call of such a
        // function never runs its frame directly (`jit_push_compiled`).
        let ok = code.insns.len() <= MAX_INSNS;
        if ok && crate::vm::interp_profile::on() {
            crate::vm::interp_profile::compiled(code);
        }
        let traced = crate::trace::active().map(|h| (h, std::time::Instant::now()));
        let logged = crate::evlog::enabled().then(std::time::Instant::now);
        let compiled = ok.then(|| backend.compile(self, code)).flatten();
        if let Some(start) = logged {
            crate::evlog::event(
                "baseline_compile",
                format_args!(
                    "fn={}\tinsns={}\tok={}\tms={:.3}\tjit={}\tindex={}",
                    code.name.to_rust_string(),
                    code.insns.len(),
                    compiled.is_some(),
                    crate::evlog::ms(start.elapsed()),
                    backend.id(),
                    compiled.map_or(-1, i64::from)
                ),
            );
        }
        if let Some((h, start)) = traced {
            (h.record)(
                crate::trace::EngineWork::JitCompile,
                start,
                std::time::Instant::now(),
                &code.name.to_rust_string(),
                code.insns.len(),
            );
        }
        match compiled {
            Some(f) => {
                code.jit
                    .state
                    .set((u64::from(backend.id()) << 32) | u64::from(f));
                Some(f)
            }
            None => {
                code.jit.state.set(JitInfo::FAILED);
                None
            }
        }
    }

    /// `OXJS_INTERP_PROFILE`: the JIT class of `code` now: 0 not compiled
    /// yet (below its threshold), 1 waiting for its background
    /// compilation, 2 compiled code installed, 3 failed or another backend's.
    pub(crate) fn jit_class(&self, code: &CodeBlock) -> u8 {
        let state = code.jit.state.get();
        if state == 0 {
            return 0;
        }
        let Some(b) = self.jit.as_ref() else {
            return 3;
        };
        if state == JitInfo::FAILED || (state >> 32) as u32 != b.id() {
            return 3;
        }
        match b.ready(state as u32) {
            Some(true) => 2,
            Some(false) => 1,
            None => 3,
        }
    }

    /// The compiled function of `code` for the installed backend, compiling
    /// it if it became hot (`count`: one more call or iteration).
    pub(crate) fn jit_function(
        &mut self,
        code: &CodeBlock,
        count: bool,
    ) -> Option<(Rc<dyn JitBackend>, u32)> {
        if count && crate::vm::interp_profile::on() {
            let class = self.jit_class(code);
            crate::vm::interp_profile::entered(code, class);
        }
        let backend = self.jit.as_ref()?;
        let state = code.jit.state.get();
        if state == 0 {
            if !count {
                return None;
            }
            let h = code.jit.hotness.get().saturating_add(1);
            code.jit.hotness.set(h);
            let threshold = backend.tier_up_threshold(self.jit_threshold, code.insns.len());
            if h < threshold {
                // Warm code records what its calls and element accesses
                // see, so the backend can leave out paths never taken.
                if h == threshold / 4 {
                    code.jit.watch(code.insns.len());
                }
                return None;
            }
            let backend = backend.clone();
            let f = self.jit_compile(&backend, code)?;
            return Self::jit_ready(&backend, code, f).then_some((backend, f));
        }
        if (state >> 32) as u32 != backend.id() {
            return None;
        }
        let f = state as u32;
        Self::jit_ready(backend, code, f).then(|| (backend.clone(), f))
    }

    /// Whether compiled function `f` of `code` can run (see
    /// [`JitBackend::ready`]); marks the code as not compilable if its
    /// compilation failed.
    pub(crate) fn jit_ready(backend: &Rc<dyn JitBackend>, code: &CodeBlock, f: u32) -> bool {
        match backend.ready(f) {
            Some(r) => r,
            None => {
                code.jit.state.set(JitInfo::FAILED);
                false
            }
        }
    }

    /// Compiled code exited with a pc although its frame stack changed (a
    /// backend bug; release builds continue with the top frame): reported
    /// once on stderr.
    pub(crate) fn note_bad_jit_exit(&self) {
        static ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !ONCE.swap(true, std::sync::atomic::Ordering::Relaxed) {
            eprintln!(
                "oxide-js: compiled code exited with a pc after its frame stack changed (continuing with the top frame)"
            );
        }
    }

    /// Called by the interpreter when it starts (or resumes) running the
    /// top frame at `pc`: runs compiled code if there is (or now is) some.
    #[inline(never)]
    pub(crate) fn jit_frame_entry(
        &mut self,
        code: &CodeBlock,
        pc: usize,
        roots_mark: usize,
    ) -> Option<Resume> {
        let (backend, f) = self.jit_function(code, pc == 0)?;
        let saved = std::mem::replace(&mut self.jit_roots_mark, roots_mark);
        let saved_id = std::mem::replace(&mut self.jit_running, backend.id());
        let depth = self.frames.len();
        let r = backend.enter(self, f, pc as u32);
        self.jit_roots_mark = saved;
        self.jit_running = saved_id;
        Some(match r {
            EXIT_FRAMES => Resume::Frames,
            EXIT_THROW => match self.jit_pending.take() {
                Some(t) => Resume::Throw(t),
                None => Resume::Throw(self.type_error("internal error: lost JIT exception")),
            },
            pc if pc >= 0 => {
                // A return is executed by the interpreter (it pops the frame).
                let pc = (pc & !RETURN_BIT) as usize;
                if let Some(f) = self.frames.last_mut() {
                    f.pc = pc;
                }
                if self.frames.len() != depth {
                    // A pc names a place in the entered frame only: compiled
                    // code whose frame stack changed must exit with
                    // `EXIT_FRAMES` (design-jsir.md §14.24: the interpreter
                    // would run the entered function's instructions at a pc
                    // of another frame). The top frame continues.
                    debug_assert!(
                        false,
                        "compiled code exited with pc {pc} but the frame stack changed ({depth} -> {})",
                        self.frames.len()
                    );
                    self.note_bad_jit_exit();
                    return Some(Resume::Frames);
                }
                Resume::At(pc)
            }
            _ => Resume::Throw(self.type_error("internal error: bad JIT exit")),
        })
    }

    /// Called by the interpreter at a loop back-edge to `target`: counts
    /// the iteration and returns true if the frame should continue in
    /// compiled code (its pc is then `target`).
    #[inline(never)]
    pub(crate) fn jit_backedge(&mut self, code: &CodeBlock, target: usize) -> bool {
        if self.jit_function(code, true).is_some() {
            if let Some(f) = self.frames.last_mut() {
                f.pc = target;
            }
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::{SIZE_STEP, tier_up_threshold};

    #[test]
    fn large_code_blocks_need_more_heat() {
        if std::env::var_os("OXJS_JIT_SIZE_STEP").is_some() {
            return;
        }
        // Small blocks: the plain threshold; 0 stays "compile at once".
        assert_eq!(tier_up_threshold(500, 10), 500);
        assert_eq!(tier_up_threshold(500, 2 * SIZE_STEP - 1), 500);
        assert_eq!(tier_up_threshold(0, 10_000), 0);
        // Larger ones: one threshold per `SIZE_STEP` instructions.
        assert_eq!(tier_up_threshold(500, 2 * SIZE_STEP), 1000);
        assert_eq!(
            tier_up_threshold(500, 1000),
            500 * (1000 / SIZE_STEP) as u32
        );
        assert_eq!(tier_up_threshold(u32::MAX, 10_000), u32::MAX);
    }
}
