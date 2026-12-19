//! Bytecode instructions and compiled code blocks.
//!
//! The VM is a register machine with an accumulator (similar to V8's
//! Ignition): most instructions read and write the implicit accumulator
//! `acc` and name at most a few registers explicitly. Instructions are a Rust
//! enum for now (a compact byte encoding can replace it without changing the
//! compiler's structure).

use std::cell::Cell;
use std::rc::Rc;

use crate::string::JsStr;

/// A register index within a frame.
pub type Reg = u32;

/// "No register" marker for optional register operands.
pub const NO_REG: Reg = u32::MAX;

/// Binary operators (`acc = lhs op acc`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Exp,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    UShr,
    Eq,
    NotEq,
    StrictEq,
    StrictNotEq,
    Lt,
    Gt,
    LtEq,
    GtEq,
    InstanceOf,
    In,
}

/// Unary operators (`acc = op acc`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    /// `-x`
    Neg,
    /// `+x` (ToNumber)
    Plus,
    /// `~x`
    BitNot,
    /// `!x`
    Not,
    /// `typeof x`
    TypeOf,
    /// ToNumeric (for postfix update expressions).
    ToNumeric,
    /// Numeric `+ 1`.
    Inc,
    /// Numeric `- 1`.
    Dec,
    /// ToString (template literals).
    ToString,
    /// ToPropertyKey (computed keys).
    ToPropertyKey,
    /// ToObject.
    ToObject,
}

/// Kinds of errors raised by [`Insn::ThrowError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// `TypeError`
    Type,
    /// `ReferenceError`
    Reference,
    /// `SyntaxError`
    Syntax,
    /// `RangeError`
    Range,
}

/// What kind of method [`Insn::DefineMethod`] defines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MethodKind {
    /// A data property holding the method.
    Method,
    /// A getter.
    Getter,
    /// A setter.
    Setter,
}

/// Operations of [`Insn::Dispose`] on a DisposeCapability object
/// (explicit resource management: `using` / `await using`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisposeOp {
    /// acc = a new, empty DisposeCapability (the register is not read).
    Init,
    /// AddDisposableResource(acc, sync-dispose); acc is unchanged.
    AddSync,
    /// AddDisposableResource(acc, async-dispose); acc is unchanged.
    AddAsync,
    /// One step of DisposeResources: acc = the empty marker when done,
    /// the capability object itself when nothing must be awaited, or a
    /// value to `Await`. Throws what a dispose method throws.
    Step,
    /// Records acc as an error of the disposal (wrapping the previous one
    /// in a SuppressedError).
    Error,
    /// Throws the recorded error, if any.
    Finish,
}

/// One bytecode instruction.
#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(missing_docs)]
pub enum Insn {
    // ------------------------------------------------------------ loads
    LdaUndefined,
    LdaNull,
    LdaTrue,
    LdaFalse,
    /// The internal "empty" value (TDZ marker, array hole).
    LdaHole,
    LdaInt(i32),
    /// Constant pool entry (number, string, BigInt).
    LdaConst(u32),
    Ldar(Reg),
    Star(Reg),
    Mov {
        src: Reg,
        dst: Reg,
    },
    // ------------------------------------------------- frame values
    /// The (already coerced) `this` argument of the call.
    LdaThisArg,
    LdaNewTarget,
    /// The active function object.
    LdaFunc,
    /// Argument `i`, or undefined.
    LdaArg(u32),
    /// The realm's global `this`.
    LdaGlobalThis,
    CreateUnmappedArguments,
    /// `acc = arguments.length` of a function whose arguments object is
    /// elided (the frame's argument count).
    LdaArgc,
    /// `acc = arguments[acc]` of a function whose arguments object is
    /// elided: an argument for an index below the count, else the same read
    /// of a fresh arguments object (mapped like a sloppy function's, with no
    /// parameter mapped, if `mapped`).
    GetArgKeyed {
        mapped: bool,
    },
    /// `this.apply(r[args], arguments)` of a function whose arguments object
    /// is elided, `callee` holding `this.apply`: when it is the built-in
    /// `Function.prototype.apply` and `this` is callable, calls `this` with
    /// `r[args]` as its `this` and the frame's arguments; otherwise calls
    /// `callee` with a fresh arguments object (as for `GetArgKeyed`).
    CallApplyArgs {
        callee: Reg,
        this: Reg,
        args: Reg,
        mapped: bool,
    },
    /// Mapped arguments; the constant is an [`Constant::ArgMap`] of env slots.
    CreateMappedArguments(u32),
    /// Rest parameter array from argument `i` on.
    CreateRest(u32),
    // ------------------------------------------------- environments
    LdaEnv {
        depth: u32,
        slot: u32,
    },
    StaEnv {
        depth: u32,
        slot: u32,
    },
    /// Pushes a declarative environment for a [`Constant::Scope`].
    PushEnv(u32),
    PopEnv,
    /// Replaces the current environment with a copy (per-iteration bindings).
    CopyEnv,
    /// Pushes an object environment for `with` (acc = object value).
    PushWith,
    LdaGlobal {
        name: u32,
        ic: u32,
    },
    /// Like `LdaGlobal` but unresolvable names give undefined (`typeof`).
    LdaGlobalOrUndef {
        name: u32,
    },
    StaGlobal {
        name: u32,
        ic: u32,
    },
    /// Initializes a global lexical binding (acc).
    InitGlobalLex {
        name: u32,
    },
    /// GlobalDeclarationInstantiation checks and bindings ([`Constant::GlobalDecls`]).
    DeclareGlobals(u32),
    /// CreateGlobalFunctionBinding(name, acc).
    DeclareGlobalFunc {
        name: u32,
    },
    /// EvalDeclarationInstantiation for sloppy direct eval ([`Constant::GlobalDecls`]).
    DeclareEvalVars(u32),
    /// Annex B.3.2.3: SetMutableBinding(name, acc) in the variable
    /// environment of sloppy eval code (no-op if the name was not hoisted).
    StaEvalVar {
        name: u32,
    },
    /// Binds a function declared by sloppy eval code in the variable environment.
    DeclareEvalFunc {
        name: u32,
    },
    /// Dynamic (by name) lookup through the environment chain.
    LdaName {
        name: u32,
    },
    LdaNameOrUndef {
        name: u32,
    },
    StaName {
        name: u32,
    },
    /// Dynamic lookup that also stores the reference's `this` value
    /// (`with` base object or undefined) in `this`.
    LdaNameThis {
        name: u32,
        this: Reg,
    },
    DeleteName {
        name: u32,
    },
    /// Resolves `name` now (before a right-hand side is evaluated): `dst`
    /// = the `with` object holding it, or the hole if it is not an object
    /// environment binding.
    ResolveName {
        name: u32,
        dst: Reg,
    },
    /// Reads `name` through a reference from `ResolveName`.
    LdaNameRef {
        name: u32,
        base: Reg,
    },
    /// PutValue on `name` through a reference from `ResolveName`.
    StaNameRef {
        name: u32,
        base: Reg,
    },
    /// Looks up a function-level special binding (`this`, `new.target`,
    /// `%fn`) through the dynamic chain, skipping object environments.
    LdaDynSpecial {
        name: u32,
    },
    /// ReferenceError (TDZ) if acc is the hole.
    ThrowIfHole(u32),
    /// ReferenceError "super() called twice" if acc is not the hole.
    ThrowIfNotHole,
    /// TypeError: assignment to a constant.
    ThrowConstAssign(u32),
    // ---------------------------------------------- closures, literals
    CreateClosure(u32),
    /// SetFunctionName(acc, key, prefix): prefix 0 = none, 1 = "get", 2 = "set".
    SetFunctionName {
        key: Reg,
        prefix: u8,
    },
    /// A new ordinary object for an object literal (or a rest pattern):
    /// `site` is its allocation site ([`CodeBlock::alloc`]), `props` the
    /// named slot words the literal defines when known (a data property
    /// one, an accessor two), [`ALLOC_UNKNOWN`] with a spread.
    CreateObject {
        site: u32,
        props: u32,
    },
    CreateArray,
    /// Appends acc to the array in `arr`.
    ArrayPush(Reg),
    /// Appends a hole (increments length).
    ArrayHole(Reg),
    /// Appends every element of the iterable in acc.
    ArraySpread(Reg),
    /// CreateDataPropertyOrThrow(obj, key, acc).
    DefineOwn {
        obj: Reg,
        key: Reg,
    },
    /// CreateDataPropertyOrThrow(obj, name, acc) in an object literal,
    /// through inline-cache site `ic` (see `oxide_js_vm::ic`, kind
    /// `DEFINE`).
    DefineNamed {
        obj: Reg,
        name: u32,
        ic: u32,
    },
    /// Defines a method/accessor (closure in acc) and sets its home object.
    DefineMethod {
        obj: Reg,
        key: Reg,
        kind: MethodKind,
        enumerable: bool,
    },
    /// `__proto__: acc` in an object literal.
    SetProtoLiteral {
        obj: Reg,
    },
    /// CopyDataProperties(target, acc, excluded keys in `excluded..excluded+count`).
    CopyDataProperties {
        target: Reg,
        excluded: Reg,
        count: u32,
    },
    GetTemplateObject(u32),
    CreateRegExp(u32),
    // ------------------------------------------------------ properties
    GetNamed {
        obj: Reg,
        name: u32,
        ic: u32,
    },
    /// `acc = obj[acc]`, through keyed-load cache site `ic` (an index into
    /// [`CodeBlock::keyed`]).
    GetKeyed {
        obj: Reg,
        ic: u32,
    },
    SetNamed {
        obj: Reg,
        name: u32,
        ic: u32,
    },
    SetKeyed {
        obj: Reg,
        key: Reg,
    },
    /// `acc = delete obj[acc]`
    DeleteKeyed {
        obj: Reg,
    },
    /// GetMethod(obj, name) (undefined if null/undefined; TypeError if not callable).
    GetMethod {
        obj: Reg,
        name: u32,
    },
    /// `acc = super[acc]` with the home object of function `home_fn`.
    GetSuper {
        home_fn: Reg,
        this: Reg,
    },
    /// `super[key] = acc`
    SetSuper {
        home_fn: Reg,
        this: Reg,
        key: Reg,
    },
    // ---------------------------------------------------- private names
    /// Creates a new Private Name with the given description constant.
    CreatePrivateName(u32),
    /// acc = obj.#acc
    GetPrivate {
        obj: Reg,
    },
    /// obj.#name = acc
    SetPrivate {
        obj: Reg,
        name: Reg,
    },
    /// acc = #name in acc
    PrivateIn {
        name: Reg,
    },
    // ---------------------------------------------------------- classes
    /// ClassDefinitionEvaluation core: creates the constructor (acc) and
    /// prototype (`proto_dst`). `ctor` is a function constant or
    /// `u32::MAX` for a default constructor; `heritage` is `NO_REG` when
    /// there is no `extends`; `name` holds the class name value.
    CreateClass {
        ctor: u32,
        heritage: Reg,
        name: Reg,
        proto_dst: Reg,
    },
    /// Adds a private method/accessor (closure in acc) for class `class`.
    /// kind: 0 method, 1 getter, 2 setter.
    DefinePrivateMethod {
        class: Reg,
        name: Reg,
        kind: u8,
        is_static: bool,
    },
    /// DefineField(obj, key, acc): CreateDataPropertyOrThrow or PrivateFieldAdd.
    DefineField {
        obj: Reg,
        key: Reg,
    },
    /// Sets the instance-fields initializer (closure in acc) of class `class`.
    SetClassFields {
        class: Reg,
    },
    /// InitializeInstanceElements(acc, func).
    InitFields {
        func: Reg,
    },
    /// Calls the static-elements initializer (closure in acc) with
    /// `this` = class `class` (home object = the class).
    RunStaticInit {
        class: Reg,
    },
    /// The methods and accessors of class `class` and its prototype
    /// `proto` are defined (emitted after the class elements, before
    /// anything can reach either object): the VM may finish building them
    /// (`CreateClass` builds them in dictionary mode, this gives each its
    /// shape; the accumulator is kept).
    FinishClass {
        class: Reg,
        proto: Reg,
    },
    /// `acc = func.[[GetPrototypeOf]]()`
    GetSuperConstructor {
        func: Reg,
    },
    // ------------------------------------------------------------ calls
    Call {
        callee: Reg,
        this: Reg,
        args: Reg,
        argc: u32,
    },
    /// Arguments come from the array in `args`.
    CallSpread {
        callee: Reg,
        this: Reg,
        args: Reg,
    },
    /// A possible direct eval; `info` is a [`Constant::EvalInfo`].
    CallEval {
        callee: Reg,
        this: Reg,
        args: Reg,
        argc: u32,
        info: u32,
    },
    New {
        callee: Reg,
        args: Reg,
        argc: u32,
    },
    NewSpread {
        callee: Reg,
        args: Reg,
    },
    SuperCall {
        ctor: Reg,
        new_target: Reg,
        args: Reg,
        argc: u32,
    },
    SuperCallSpread {
        ctor: Reg,
        new_target: Reg,
        args: Reg,
    },
    /// Default derived constructor: forwards the frame's arguments.
    SuperCallForward {
        ctor: Reg,
        new_target: Reg,
    },
    // -------------------------------------------------------- operators
    Binary {
        op: BinOp,
        lhs: Reg,
    },
    /// `acc = lhs op rhs` (both operands in registers).
    BinaryReg {
        op: BinOp,
        lhs: Reg,
        rhs: Reg,
    },
    /// `acc = lhs op imm` (an integer literal on the right).
    BinaryInt {
        op: BinOp,
        lhs: Reg,
        imm: i32,
    },
    Unary(UnOp),
    // ---------------------------------------------------------- control
    Jump(u32),
    JumpIfTrue(u32),
    JumpIfFalse(u32),
    JumpIfNullish(u32),
    JumpIfNotNullish(u32),
    JumpIfUndefined(u32),
    JumpIfNotUndefined(u32),
    JumpIfObject(u32),
    JumpIfNotHole(u32),
    /// Jumps if register `reg` holds the integer `value`.
    JumpIfIntEq {
        reg: Reg,
        value: i32,
        target: u32,
    },
    Return,
    Throw,
    ThrowError {
        kind: ErrorKind,
        msg: u32,
    },
    /// TypeError with message constant `msg` if acc is not an object.
    ThrowIfNotObject(u32),
    /// TypeError if acc is null or undefined.
    RequireObjectCoercible,
    Debugger,
    Nop,
    // -------------------------------------------------------- iteration
    /// GetIterator(acc): `dst` = iterator, `dst + 1` = next method.
    GetIterator {
        dst: Reg,
        is_async: bool,
    },
    /// Calls next; jumps to `done` if the result is done, else acc = value.
    IterStep {
        iter: Reg,
        done: u32,
    },
    /// acc = iterator.next(acc) (raw result object, unchecked).
    IterNext {
        iter: Reg,
    },
    /// IteratorClose with a normal completion.
    IterClose {
        iter: Reg,
    },
    /// IteratorClose for a throw completion: calls `return`, ignoring errors.
    IterCloseQuiet {
        iter: Reg,
    },
    /// Starts a for-in loop over acc: writes the loop's state to `dst` and
    /// `dst + 1` (an object to enumerate and a Number position, or a
    /// for-in iterator object and `undefined`; see the VM).
    ForInPrepare {
        dst: Reg,
    },
    /// Next for-in key in acc (advancing the state in `iter`, `iter + 1`),
    /// or jump to `done`.
    ForInNext {
        iter: Reg,
        done: u32,
    },
    // ---------------------------------------------- generators & async
    /// Creates the generator object and suspends (generator prologue end).
    GeneratorStart,
    /// Suspends with acc; resumes with acc = sent value (throw resumptions
    /// throw here).
    Yield,
    /// Like `Yield`, but acc is an iterator result object that is returned
    /// to the caller as-is (`yield*` in sync generators).
    YieldRaw,
    /// Jumps if the last resumption was a `return`.
    ResumeIsReturn(u32),
    /// Awaits acc; resumes with the fulfilled value or throws.
    Await,
    // ---------------------------------------------------------- modules
    /// `import(acc, options)`: acc = promise. `phase`: 0 evaluation,
    /// 1 source (`import.source`), 2 defer (`import.defer`).
    DynamicImport {
        options: Reg,
        phase: u8,
    },
    /// `import.meta`.
    ImportMeta,
    // --------------------------------------------- resource management
    /// A [`DisposeOp`] on the DisposeCapability in `stack`.
    Dispose {
        stack: Reg,
        op: DisposeOp,
    },
}

/// An exception handler: a throw at `pc` with `start <= pc < end` jumps to
/// `target` with the exception in acc after popping environments down to
/// `env_depth`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handler {
    /// First covered instruction.
    pub start: u32,
    /// One past the last covered instruction.
    pub end: u32,
    /// Handler entry.
    pub target: u32,
    /// Environment depth (relative to the frame's base) to restore.
    pub env_depth: u32,
}

/// Binding kinds as seen at runtime (for dynamic lookups).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindKind {
    /// `var` / function declaration / parameter: mutable, no TDZ.
    Var,
    /// `let`: mutable, TDZ.
    Let,
    /// `const` (and `using`): immutable, TDZ.
    Const,
    /// `class` declaration: mutable, TDZ.
    Class,
    /// Inner class name binding: immutable, TDZ.
    ClassInner,
    /// Named function expression's own name: immutable, assignment ignored
    /// in sloppy mode.
    FuncName,
    /// Function-level special (`this`, `new.target`, `%fn`).
    Special,
    /// Private name.
    Private,
    /// Compiler-internal slot.
    Hidden,
    /// Function declaration in a block or at top level (mutable, no TDZ).
    Function,
    /// Catch parameter.
    Catch,
    /// Module import (indirect).
    Import,
}

impl BindKind {
    /// Whether assignment is an error (or ignored).
    pub fn is_immutable(self) -> bool {
        matches!(
            self,
            BindKind::Const | BindKind::ClassInner | BindKind::FuncName | BindKind::Import
        )
    }

    /// Whether the binding is lexical (let/const/class) for redeclaration checks.
    pub fn is_lexical(self) -> bool {
        matches!(self, BindKind::Let | BindKind::Const | BindKind::Class)
    }
}

/// Static information about a runtime environment.
#[derive(Debug, Clone)]
pub struct ScopeInfo {
    /// Slot names.
    pub names: Vec<JsStr>,
    /// Slot kinds.
    pub kinds: Vec<BindKind>,
    /// Target of `var` declarations from sloppy direct eval.
    pub is_var_scope: bool,
    /// Holds a function's special bindings.
    pub is_function_scope: bool,
}

impl ScopeInfo {
    /// Slot index of `name`.
    pub fn slot_of(&self, name: &JsStr) -> Option<usize> {
        self.names.iter().rposition(|n| n == name)
    }
}

/// Declarations processed by [`Insn::DeclareGlobals`] /
/// [`Insn::DeclareEvalVars`].
#[derive(Debug, Clone, Default)]
pub struct GlobalDecls {
    /// `var` names (excluding functions).
    pub vars: Vec<JsStr>,
    /// Top-level function names.
    pub functions: Vec<JsStr>,
    /// Lexical names with "is const".
    pub lexicals: Vec<(JsStr, bool)>,
    /// Annex B.3.2.2/3 block function names that may become vars.
    pub annex_b_functions: Vec<JsStr>,
}

/// Compile-time context of a potential direct eval call.
#[derive(Debug, Clone, Default)]
pub struct EvalInfo {
    /// The calling code is strict.
    pub strict: bool,
    /// `new.target` is allowed (inside a non-arrow function).
    pub new_target: bool,
    /// `super.x` is allowed.
    pub super_prop: bool,
    /// `super()` is allowed.
    pub super_call: bool,
    /// Inside a class field initializer (`arguments` is an error).
    pub in_field_init: bool,
    /// Private names visible at the call site.
    pub private_names: Vec<JsStr>,
}

/// What a code block is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeKind {
    /// Classic script.
    Script,
    /// Module body.
    Module,
    /// Eval code.
    Eval,
    /// Function declaration/expression.
    Normal,
    /// Arrow function.
    Arrow,
    /// Method (object literal or class).
    Method,
    /// Getter.
    Getter,
    /// Setter.
    Setter,
    /// Base class constructor.
    ClassConstructor,
    /// Derived class constructor.
    DerivedConstructor,
    /// Synthetic class field initializer / static block.
    ClassInit,
}

/// Constant pool entries.
#[derive(Debug, Clone)]
pub enum Constant {
    /// A number.
    Number(f64),
    /// A string.
    String(JsStr),
    /// A BigInt literal (decimal or prefixed digits).
    BigInt(Box<str>),
    /// A nested function.
    Function(Rc<CodeBlock>),
    /// An environment layout.
    Scope(Rc<ScopeInfo>),
    /// A template literal site.
    Template {
        /// Unique site id (template objects are cached per realm and site).
        site: u64,
        /// Raw strings.
        raw: Vec<JsStr>,
        /// Cooked strings (`None` for invalid escapes).
        cooked: Vec<Option<JsStr>>,
    },
    /// A regular expression literal.
    RegExp {
        /// Pattern source.
        pattern: JsStr,
        /// Flags.
        flags: JsStr,
    },
    /// Global/eval declarations.
    GlobalDecls(Rc<GlobalDecls>),
    /// Direct-eval context.
    EvalInfo(Rc<EvalInfo>),
    /// Mapped-arguments slots: env slot of parameter `i` (`u32::MAX` = unmapped).
    ArgMap(Rc<[u32]>),
}

/// Storage of one inline cache site: eight words whose meaning is defined
/// by the VM (`oxide_js_vm::ic` documents the layout). All words start at 0,
/// which the VM reads as an empty cache.
#[derive(Debug, Default)]
pub struct InlineCache(pub [Cell<u64>; 8]);

/// Entries of a [`KeyedCache`].
pub const KEYED_ENTRIES: usize = 4;

/// Storage of one keyed-load cache site (`GetKeyed` with a string key):
/// up to [`KEYED_ENTRIES`] resolutions of (receiver guard, key identity),
/// most recent first. `heads` holds inline-cache head words (layout defined
/// by the VM, `oxide_js_vm::ic`; 0 = empty), `keys` the address of each
/// entry's key string, compared by identity, and `hold` the key strings
/// themselves, which keeps the addresses from being reused while an entry
/// names them.
#[derive(Default)]
pub struct KeyedCache {
    /// Head words.
    pub heads: [Cell<u64>; KEYED_ENTRIES],
    /// Key addresses ([`JsStr::addr`]).
    pub keys: [Cell<usize>; KEYED_ENTRIES],
    /// The keys (only kept alive, never read).
    pub hold: [Cell<Option<JsStr>>; KEYED_ENTRIES],
}

impl std::fmt::Debug for KeyedCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyedCache")
            .field("heads", &self.heads)
            .field("keys", &self.keys)
            .finish_non_exhaustive()
    }
}

impl KeyedCache {
    /// Whether an entry is still empty.
    #[inline]
    pub fn has_room(&self) -> bool {
        self.heads[KEYED_ENTRIES - 1].get() == 0
    }

    /// Records `head` for `key` as the most recent entry, dropping the
    /// oldest, or a previous entry for the same key and receiver guard
    /// (the head's low 32 bits).
    pub fn insert(&self, key: &JsStr, head: u64) {
        let addr = key.addr();
        let at = (0..KEYED_ENTRIES)
            .find(|&i| self.keys[i].get() == addr && self.heads[i].get() as u32 == head as u32)
            .unwrap_or(KEYED_ENTRIES - 1);
        for i in (1..=at).rev() {
            self.heads[i].set(self.heads[i - 1].get());
            self.keys[i].set(self.keys[i - 1].get());
            self.hold[i].set(self.hold[i - 1].take());
        }
        self.heads[0].set(head);
        self.keys[0].set(addr);
        self.hold[0].set(Some(key.clone()));
    }
}

/// The targets [`JitInfo::note_apply`] recorded at one pc: the pc, the
/// (code key, handle bits) pairs, whether there were more.
type ApplyTargets = (u32, Vec<(usize, u64)>, bool);

/// Baseline-JIT bookkeeping of a [`CodeBlock`], owned by the VM (all
/// fields start at 0). The VM counts calls and loop back-edges in
/// `hotness` and records the compiled function in `state`:
/// 0 = not compiled, [`JitInfo::FAILED`] = cannot be compiled, otherwise
/// `backend id << 32 | function index`.
#[derive(Debug, Default)]
pub struct JitInfo {
    /// Calls plus loop back-edges seen by the interpreter.
    pub hotness: Cell<u32>,
    /// Compilation state (see the type docs).
    pub state: Cell<u64>,
    /// What the interpreter saw at each instruction (see [`JitInfo::note`]).
    feedback: std::cell::OnceCell<Box<[Cell<u8>]>>,
    /// The receivers `new` created for this function (see [`AllocSite`]).
    pub receivers: AllocSite,
    /// The constructor each `New` of this code called: `(pc, the
    /// function's handle bits)`, the bits
    /// [`JitInfo::NEW_POLY`] after two different ones (the optimizing tier
    /// inlines monomorphic `new`, docs/design-jsir.md §14.24).
    new_targets: std::cell::RefCell<Vec<(u32, u64)>>,
    /// Per `CallApplyArgs` pc: the bytecode functions it forwarded to (a
    /// key of each one's code and the handle bits of a function with it),
    /// up to [`JitInfo::MAX_TARGETS`], and whether more were seen
    /// (design-jsir.md §14.26: the optimizing tier inlines them).
    apply_targets: std::cell::RefCell<Vec<ApplyTargets>>,
    /// Per `CallApplyArgs` pc: the built-in it forwarded to (its value's
    /// raw word), [`JitInfo::NEW_POLY`] after two different ones (the
    /// optimizing tier calls a WebAssembly function directly).
    apply_natives: std::cell::RefCell<Vec<(u32, u64)>>,
}

impl JitInfo {
    /// `state` of code that cannot be compiled.
    pub const FAILED: u64 = u64::MAX;
    /// Feedback bit: this `Call` pushed a frame for a bytecode function.
    pub const SEEN_BYTECODE_CALL: u8 = 1;
    /// Feedback bit: this `GetKeyed` / `SetKeyed` accessed a typed array.
    pub const SEEN_TYPED_ARRAY: u8 = 2;
    /// Feedback bit: the instruction ran (the other bits are meaningful).
    pub const SEEN: u8 = 4;
    /// Feedback bit: this arithmetic, bitwise or relational instruction
    /// saw an operand that is not a Number (the optimizing tier does not
    /// speculate on its operands).
    pub const SEEN_NON_NUMBER: u8 = 8;
    /// Feedback bit: this `GetKeyed` read a typed array whose elements are
    /// not all int32s (`Uint32`, floats, BigInts).
    pub const SEEN_WIDE_ELEMENT: u8 = 16;
    /// Feedback bit: this `GetKeyed` / `SetKeyed` had a Number key (the
    /// baseline translation leaves the inline element paths out of sites
    /// that never had one).
    pub const SEEN_ELEMENT: u8 = 32;
    /// Feedback bit: this property access had a compact object as its
    /// receiver (`docs/design-nursery.md` stage 4a).
    pub const SEEN_COMPACT: u8 = 64;
    /// Feedback bit: this `GetKeyed` / `SetKeyed` left the inline element
    /// paths (a hole, an index outside the elements, a receiver without
    /// dense elements, a key that is not an index): the optimizing tier
    /// keeps the VM bridge for its misses instead of deoptimizing
    /// (docs/design-jsir.md §14.30).
    pub const SEEN_DENSE_MISS: u8 = 128;

    /// Starts recording feedback for a code block of `len` instructions
    /// (the VM does this once the code is warm): from then on, an
    /// instruction whose bit is clear has not seen that case.
    pub fn watch(&self, len: usize) {
        self.feedback
            .get_or_init(|| (0..len).map(|_| Cell::new(0)).collect());
    }

    /// Records feedback `bit` for the instruction at `pc` if the code is
    /// watched.
    #[inline]
    pub fn note(&self, pc: usize, bit: u8) {
        if let Some(c) = self.feedback.get().and_then(|f| f.get(pc)) {
            c.set(c.get() | bit);
        }
    }

    /// [`JitInfo::new_target`] of a `New` that called several constructors.
    pub const NEW_POLY: u64 = u64::MAX;

    /// Records that the `New` at `pc` called the constructor whose handle
    /// bits are `bits` (always: a `new` allocates anyway, and code
    /// compiled at low thresholds is never watched).
    #[inline]
    pub fn note_new(&self, pc: usize, bits: u64) {
        let mut t = self.new_targets.borrow_mut();
        match t.iter_mut().find(|e| e.0 as usize == pc) {
            Some(e) if e.1 != bits => e.1 = Self::NEW_POLY,
            Some(_) => {}
            None => t.push((pc as u32, bits)),
        }
    }

    /// Targets [`JitInfo::note_apply`] keeps per instruction.
    pub const MAX_TARGETS: usize = 4;

    /// Records that the `CallApplyArgs` at `pc` forwarded to a function
    /// with handle bits `bits` whose code is identified by `key`.
    pub fn note_apply(&self, pc: usize, key: usize, bits: u64) {
        let mut t = self.apply_targets.borrow_mut();
        let e = match t.iter_mut().position(|e| e.0 as usize == pc) {
            Some(i) => &mut t[i],
            None => {
                t.push((pc as u32, Vec::new(), false));
                t.last_mut().expect("just pushed")
            }
        };
        if let Some(x) = e.1.iter_mut().find(|x| x.0 == key) {
            x.1 = bits;
        } else if e.1.len() < Self::MAX_TARGETS {
            e.1.push((key, bits));
        } else {
            e.2 = true;
        }
    }

    /// Records that the `CallApplyArgs` at `pc` forwarded to a built-in
    /// whose value has raw word `word`.
    pub fn note_apply_native(&self, pc: usize, word: u64) {
        let mut t = self.apply_natives.borrow_mut();
        match t.iter_mut().find(|e| e.0 as usize == pc) {
            Some(e) if e.1 != word => e.1 = Self::NEW_POLY,
            Some(_) => {}
            None => t.push((pc as u32, word)),
        }
    }

    /// The built-in the `CallApplyArgs` at `pc` forwarded to (its raw
    /// word), if it always was the same one ([`JitInfo::note_apply_native`]).
    pub fn apply_native(&self, pc: usize) -> Option<u64> {
        self.apply_natives
            .borrow()
            .iter()
            .find(|e| e.0 as usize == pc)
            .map(|e| e.1)
            .filter(|&w| w != Self::NEW_POLY)
    }

    /// The functions the `CallApplyArgs` at `pc` forwarded to (handle
    /// bits) and whether there were more ([`JitInfo::note_apply`]).
    pub fn apply_targets(&self, pc: usize) -> Option<(Vec<u64>, bool)> {
        self.apply_targets
            .borrow()
            .iter()
            .find(|e| e.0 as usize == pc)
            .map(|e| (e.1.iter().map(|x| x.1).collect(), e.2))
    }

    /// The constructor the `New` at `pc` called (handle bits), if it was
    /// recorded ([`JitInfo::NEW_POLY`]: several).
    pub fn new_target(&self, pc: usize) -> Option<u64> {
        self.new_targets
            .borrow()
            .iter()
            .find(|e| e.0 as usize == pc)
            .map(|e| e.1)
    }

    /// The feedback recorded per instruction, if the code is watched.
    pub fn feedback(&self) -> Option<Vec<u8>> {
        self.feedback
            .get()
            .map(|f| f.iter().map(Cell::get).collect())
    }
}

/// [`Insn::CreateObject`]'s `props` when the literal's size is unknown.
pub const ALLOC_UNKNOWN: u32 = u32::MAX;

/// Allocation-site feedback (`docs/design-nursery.md` §4.3): what the VM
/// saw of the objects allocated at a `CreateObject` instruction or as the
/// receivers of a constructor. The allocator sizes compact objects from it
/// and the optimizing tier may read the final shape. All fields start at
/// 0; only the VM writes them.
#[derive(Debug, Default)]
pub struct AllocSite {
    /// Objects allocated here.
    pub count: Cell<u32>,
    /// Objects whose final state was seen (receivers: when the construct
    /// frame returned).
    pub observed: Cell<u32>,
    /// The most named slot words a final state had (saturating).
    pub slots: Cell<u8>,
    /// The shape of the last final state (0: none seen, or dictionary
    /// mode).
    pub shape: Cell<u32>,
    /// Whether final states had different shapes.
    pub poly: Cell<bool>,
    /// Compact objects of the site that outgrew their capacity and were
    /// moved to slot-table cells (receivers only: a literal's objects do
    /// not know their site).
    pub overflows: Cell<u32>,
    /// The VM's cache of the last receiver capacity it chose by prototype
    /// for this site: the prototype's handle bits.
    pub cache_proto: Cell<u64>,
    /// ... and that capacity, with the VM's sizing epoch above bit 8.
    pub cache_cap: Cell<u32>,
    /// Receivers: how many different names the constructor's code stores
    /// with `SetNamed`, plus 1 (0: not counted yet; saturating).
    pub stored_names: Cell<u8>,
}

impl AllocSite {
    /// The number of different property names `code` stores with
    /// `SetNamed` (an upper bound of the properties a constructor adds to
    /// its receiver, if it adds them by name), saturating at 254; counted
    /// once and kept in [`AllocSite::stored_names`].
    pub fn stored_names_of(&self, code: &CodeBlock) -> u8 {
        let n = self.stored_names.get();
        if n != 0 {
            return n - 1;
        }
        let mut names: Vec<u32> = code
            .insns
            .iter()
            .filter_map(|i| match *i {
                Insn::SetNamed { name, .. } => Some(name),
                _ => None,
            })
            .collect();
        names.sort_unstable();
        names.dedup();
        let c = u8::try_from(names.len()).unwrap_or(u8::MAX).min(254);
        self.stored_names.set(c + 1);
        c
    }
}

impl AllocSite {
    /// Records a final state with `slots` named slot words and shape
    /// `shape` (0: dictionary mode).
    #[inline]
    pub fn observe(&self, slots: u32, shape: u32) {
        self.observed.set(self.observed.get().saturating_add(1));
        let s = u8::try_from(slots).unwrap_or(u8::MAX);
        if s > self.slots.get() {
            self.slots.set(s);
        }
        let old = self.shape.get();
        if old != shape {
            if old != 0 {
                self.poly.set(true);
            }
            self.shape.set(shape);
        }
    }
}

/// A compiled function, script, module or eval body.
#[derive(Debug)]
pub struct CodeBlock {
    /// Function name (may be empty; computed names are set at runtime).
    pub name: JsStr,
    /// Kind.
    pub kind: CodeKind,
    /// Strict mode code.
    pub strict: bool,
    /// `async`.
    pub is_async: bool,
    /// Generator.
    pub is_generator: bool,
    /// Expected argument count (the `length` property).
    pub length: u32,
    /// Instructions.
    pub insns: Vec<Insn>,
    /// Constant pool.
    pub consts: Vec<Constant>,
    /// Exception handlers, innermost first.
    pub handlers: Vec<Handler>,
    /// Number of registers.
    pub num_regs: u32,
    /// Inline cache sites, one per `ic` operand (opaque to the compiler;
    /// the VM defines their layout).
    pub ics: Box<[InlineCache]>,
    /// Keyed-load cache sites, one per `GetKeyed` (see [`KeyedCache`]).
    pub keyed: Box<[KeyedCache]>,
    /// Allocation sites, one per `CreateObject` (see [`AllocSite`]).
    pub alloc: Box<[AllocSite]>,
    /// Source text of the whole program this code came from.
    pub source: Rc<str>,
    /// Byte range of this function in `source` (for `toString`).
    pub span: (u32, u32),
    /// Source positions: `(pc, byte offset in source)` pairs sorted by pc.
    /// The position of an instruction is that of the last entry at or
    /// before its pc (for stack traces).
    pub positions: Box<[(u32, u32)]>,
    /// Whether the function has a `[[Construct]]` method.
    pub is_constructor: bool,
    /// Class constructors only: the class has instance fields or private methods
    /// (informational).
    pub has_fields: bool,
    /// Baseline-JIT counters and state (opaque to the compiler).
    pub jit: JitInfo,
    /// A stub of a lazily compiled function: no instructions yet; the VM
    /// runs [`crate::LazyCode::compile`]'s result instead (see
    /// `compiler::lazy`).
    pub lazy: Option<Box<crate::compiler::LazyCode>>,
}

impl CodeBlock {
    /// Moves the code blocks this one holds (nested functions, the body of
    /// a lazy stub) to `out`, so that a dead tree of code can be dropped a
    /// block at a time instead of all at once (the VM releases dead code
    /// between safepoints rather than in a collection's pause).
    pub fn take_nested(&mut self, out: &mut Vec<Rc<CodeBlock>>) {
        for c in &mut self.consts {
            if let Constant::Function(_) = c
                && let Constant::Function(f) = std::mem::replace(c, Constant::Number(0.0))
            {
                out.push(f);
            }
        }
        if let Some(l) = &mut self.lazy
            && let Some(c) = l.take_compiled()
        {
            out.push(c);
        }
    }

    /// Approximate bytes this code block owns out of line: instructions,
    /// constants, handlers, inline caches and source positions. Nested
    /// functions, the source text and a lazy stub's syntax tree are not
    /// counted (they are shared; see [`CodeBlock::lazy_unit`]).
    pub fn heap_bytes(&self) -> usize {
        use std::mem::size_of;
        self.insns.capacity() * size_of::<Insn>()
            + self.consts.capacity() * size_of::<Constant>()
            + self.handlers.capacity() * size_of::<Handler>()
            + self.ics.len() * size_of::<InlineCache>()
            + self.keyed.len() * size_of::<KeyedCache>()
            + self.positions.len() * size_of::<(u32, u32)>()
            + self.lazy.as_ref().map_or(0, |_| 64)
    }

    /// For a lazily compiled stub: an identity of the shared syntax tree
    /// it compiles from, that tree's approximate size in bytes, and the
    /// compiled body once it exists.
    pub fn lazy_unit(&self) -> Option<(usize, usize, Option<Rc<CodeBlock>>)> {
        self.lazy.as_ref().map(|l| l.unit_info())
    }

    /// Byte offset in `source` of the instruction at `pc` (the function's
    /// start when no position was recorded).
    pub fn position_at(&self, pc: usize) -> u32 {
        let pc = pc as u32;
        let i = self.positions.partition_point(|&(p, _)| p <= pc);
        if i == 0 {
            self.span.0
        } else {
            self.positions[i - 1].1
        }
    }

    /// 1-based line and column (UTF-16 code units) of byte `offset` in
    /// `source`.
    pub fn line_col(&self, offset: u32) -> (u32, u32) {
        let src = self.source.as_bytes();
        let end = (offset as usize).min(src.len());
        let mut line = 1u32;
        let mut line_start = 0usize;
        for (i, &b) in src[..end].iter().enumerate() {
            if b == b'\n' {
                line += 1;
                line_start = i + 1;
            }
        }
        let col = self
            .source
            .get(line_start..end)
            .map_or(0, |t| t.encode_utf16().count());
        (line, col as u32 + 1)
    }

    /// The source text of this function.
    pub fn source_text(&self) -> &str {
        self.source
            .get(self.span.0 as usize..self.span.1 as usize)
            .unwrap_or("")
    }
}
