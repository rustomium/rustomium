//! Lazy compilation of function bodies.
//!
//! Most functions of a page's scripts never run while it loads (bundles
//! define whole libraries up front), yet compiling them costs more than
//! parsing them. Code compiled through the `*_lazy` entry points keeps the
//! parsed program and its scope analysis in a shared [`Unit`] and emits a
//! *stub* [`CodeBlock`] for each nested function: it carries everything
//! closure creation and `Function.prototype.toString` need (name, length,
//! kind, strictness, flags, source span) but no instructions, and points to
//! its [`LazyCode`]. The VM compiles the body on the first call
//! ([`LazyCode::compile`]); the result is kept in the stub, so later
//! closures created from it share the compiled code. Functions nested in
//! a lazily compiled body are stubs again.
//!
//! The scope analysis already covers the whole program, so compiling a
//! body later gives exactly the code eager compilation would have given.
//! A compile error (only resource limits: nesting depth, register count)
//! surfaces when the function is first called instead of when the script
//! is loaded.
//!
//! `OXJS_LAZY_COMPILE=0` turns laziness off (every body is compiled with
//! its script).
//!
//! # Releasing syntax trees
//!
//! A unit's syntax tree is several times larger than its source text and
//! lives as long as any of its stubs, which on a page is usually as long
//! as the page. [`release_syntax_trees`] drops the trees of units that
//! compiled no function since the previous call (or of all units); a unit
//! whose tree was released parses and analyses its source again when one
//! of its stubs is first called. Parsing and scope analysis are
//! deterministic (same source, same parse options, same thread), so the
//! rebuilt tree has the same function ids and binding slots as the one
//! the already compiled code came from. `OXJS_RELEASE_TREES=1` releases
//! every tree right after each use (a stress mode for tests).
//!
//! # Dropping dead trees
//!
//! When the last stub of a unit dies, so does its tree: for a large script
//! (a 2 MB bundle evaluated again and again by a benchmark) a million
//! nodes, many owning lists, a few milliseconds to drop, and a dead realm
//! can take dozens of them at once. While a VM of the thread asks for it
//! ([`defer_tree_drops`]) a dying unit hands a large tree to a queue
//! instead, and the VM releases it a slice at a time between safepoints
//! within a time budget ([`release_dead_trees`]).

use std::cell::{Cell, OnceCell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Instant;

use oxide_js_parser::ast::FuncId;
use oxide_js_parser::{EvalContext, Goal, ParseOptions, Program};

use super::{CResult, Compiler, err};
use crate::code::{CodeBlock, CodeKind, EvalInfo};
use crate::scope::{Resolution, ScopeKey, TopLevel, resolve, resolve_deferred, resolve_deferring};
use crate::string::JsStr;

/// A program's syntax tree and scope analysis (completed function by
/// function for the bodies [`resolve_deferring`] left out).
pub(crate) struct Tree {
    pub(crate) program: Program,
    pub(crate) res: RefCell<Resolution>,
}

impl Tree {
    /// Drops about `n` nodes, strings or scopes (see
    /// [`Program::release_some`]); returns whether all of them are
    /// released.
    fn release_some(&mut self, n: usize) -> bool {
        if !self.program.release_some(n) {
            return false;
        }
        let mut n = n;
        oxide_js_parser::release_tail(&mut self.res.get_mut().scopes, &mut n)
    }

    /// Completes the scope analysis for compiling function `func`: the
    /// deferred top-level function that is or contains it (a tree parsed
    /// again defers its top-level functions again, also when one of their
    /// nested functions is compiled next). Deferred functions never nest.
    fn resolve_for(&self, func: FuncId) {
        let target = {
            let res = self.res.borrow();
            if res.deferred.is_empty() {
                return;
            }
            if res.deferred.contains_key(&func) {
                Some(func)
            } else if res.scope(ScopeKey::FuncParams(func)).is_some() {
                None
            } else {
                let ast = &self.program.ast;
                let span = ast[func].span;
                res.deferred.keys().copied().find(|&d| {
                    let s = ast[d].span;
                    s.start <= span.start && span.end <= s.end
                })
            }
        };
        if let Some(f) = target {
            resolve_deferred(&self.program.ast, &mut self.res.borrow_mut(), f);
        }
    }
}

/// The scope analysis of a lazily compiled unit's top level: function
/// bodies are analysed when first compiled, unless every body is compiled
/// with its script (`OXJS_LAZY_COMPILE=0`).
pub(crate) fn resolve_unit(
    program: &Program,
    body: &[oxide_js_parser::ast::StmtId],
    top: TopLevel,
    strict: bool,
) -> Resolution {
    if enabled() {
        resolve_deferring(&program.ast, body, top, strict)
    } else {
        resolve(&program.ast, body, top, strict, &[])
    }
}

/// What a unit was compiled from, to parse and analyse it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    /// A classic script.
    Script,
    /// A module.
    Module,
    /// Eval code; direct evals parse with their call site's context
    /// (`Unit::eval_ctx`).
    Eval { strict: bool, direct: bool },
    /// The function of a `new Function(…)` source.
    FunctionBody(FuncId),
}

/// A compiled program's source and (while kept) syntax tree and scope
/// analysis, shared by the lazy functions compiled from it.
pub(crate) struct Unit {
    tree: RefCell<Option<Rc<Tree>>>,
    pub(crate) source: Rc<str>,
    pub(crate) top: TopLevel,
    pub(crate) eval_ctx: Rc<EvalInfo>,
    origin: Origin,
    /// A function was compiled from the tree since the last
    /// [`release_syntax_trees`].
    used: Cell<bool>,
    /// The strings of the unit's names and literals (see
    /// [`Unit::intern`]).
    strs: RefCell<crate::hash::FastHashSet<JsStr>>,
}

thread_local! {
    /// Units that may hold a tree (dead entries are pruned as it grows).
    static UNITS: RefCell<(Vec<Weak<Unit>>, usize)> = const { RefCell::new((Vec::new(), 64)) };
    /// Large trees of dead units not released yet (see
    /// [`release_dead_trees`]), and the number of [`defer_tree_drops`]
    /// calls not ended yet (none: units drop their trees at once).
    static DEAD_TREES: RefCell<(Vec<DeadTree>, usize)> = const { RefCell::new((Vec::new(), 0)) };
    /// Bumped whenever a tree is built (see [`syntax_tree_epoch`]).
    static EPOCH: Cell<u64> = const { Cell::new(0) };
    /// Trees parsed again after their release, and the nanoseconds that
    /// took (see [`rebuilt_trees`]).
    static REBUILT: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
}

/// How many released syntax trees this thread parsed and analysed again
/// for a function compiled later, and the nanoseconds that took in all
/// (statistics).
pub fn rebuilt_trees() -> (u64, u64) {
    REBUILT.get()
}

/// A counter of the syntax trees built on this thread (new units and
/// trees parsed again): when it has not changed since a
/// [`release_syntax_trees`] call that kept nothing, no tree is held.
pub fn syntax_tree_epoch() -> u64 {
    EPOCH.get()
}

/// Trees of at least this many arena bytes are released incrementally
/// when their unit dies (smaller ones take some tens of microseconds to
/// drop).
const DEFER_TREE_BYTES: usize = 256 << 10;

/// Nodes, strings or scopes released per slice of
/// [`release_dead_trees`] (some tens of microseconds).
const TREE_SLICE: usize = 1024;

/// Trees with at most this many arena bytes are dropped in one go by
/// [`release_dead_trees`] (about 2 ms for 16 MiB): dropping a tree in
/// slices between safepoints costs about twice as much in all, the
/// mutator having evicted the tree and the allocator's page data from the
/// caches by the next slice.
const WHOLE_TREE_BYTES: usize = if cfg!(test) { 8 << 20 } else { 16 << 20 };

/// A tree of a dead unit waiting for [`release_dead_trees`].
struct DeadTree {
    tree: Tree,
    /// Dropped in one go rather than in slices (see [`WHOLE_TREE_BYTES`]).
    whole: bool,
}

/// Until the matching [`end_tree_drop_deferral`], units of this thread
/// that die hand their large syntax trees to [`release_dead_trees`]
/// instead of dropping them (see the module docs). Called by each VM when
/// it is created; calls nest.
pub fn defer_tree_drops() {
    DEAD_TREES.with_borrow_mut(|(_, n)| *n += 1);
}

/// Ends a [`defer_tree_drops`] (a VM is dropped); after the last one, the
/// queued trees are dropped and units drop their trees at once again.
pub fn end_tree_drop_deferral() {
    let q = DEAD_TREES.with_borrow_mut(|(q, n)| {
        *n = n.saturating_sub(1);
        if *n == 0 {
            std::mem::take(q)
        } else {
            Vec::new()
        }
    });
    drop(q);
}

/// Releases the trees of dead units a slice at a time until `deadline`
/// (at least one slice), or all of them without a deadline. Returns
/// whether any is left.
pub fn release_dead_trees(deadline: Option<Instant>) -> bool {
    DEAD_TREES.with_borrow_mut(|(q, _)| {
        while let Some(t) = q.last_mut() {
            if t.whole || t.tree.release_some(TREE_SLICE) {
                q.pop();
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                break;
            }
        }
        !q.is_empty()
    })
}

/// Whether trees of dead units wait for [`release_dead_trees`].
pub fn dead_trees_pending() -> bool {
    DEAD_TREES.with_borrow(|(q, _)| !q.is_empty())
}

/// Whether every tree is released right after use (`OXJS_RELEASE_TREES=1`).
fn stress() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_RELEASE_TREES").is_some_and(|v| v == "1"))
}

impl Drop for Unit {
    fn drop(&mut self) {
        let Some(tree) = self.tree.get_mut().take() else {
            return;
        };
        let bytes = tree.program.ast.heap_bytes();
        if bytes < DEFER_TREE_BYTES {
            return;
        }
        let Ok(tree) = Rc::try_unwrap(tree) else {
            return;
        };
        let mut tree = Some(tree);
        // Not possible while the thread's locals are destroyed: the tree is
        // dropped here then.
        let _ = DEAD_TREES.try_with(|q| {
            if let Ok(mut q) = q.try_borrow_mut()
                && q.1 > 0
                && let Some(t) = tree.take()
            {
                q.0.push(DeadTree {
                    tree: t,
                    whole: bytes <= WHOLE_TREE_BYTES,
                });
            }
        });
    }
}

impl Unit {
    /// The string of `units`, shared by every function compiled from the
    /// unit (eagerly or lazily): property names in shapes and inline
    /// caches then compare by pointer across functions.
    pub(crate) fn intern(&self, units: &[u16]) -> JsStr {
        intern_in(&mut self.strs.borrow_mut(), units)
    }

    /// A unit for `program` (already resolved as `res`), registered for
    /// [`release_syntax_trees`].
    pub(crate) fn new(
        program: Program,
        res: Resolution,
        source: Rc<str>,
        top: TopLevel,
        eval_ctx: Rc<EvalInfo>,
        origin: Origin,
    ) -> Rc<Unit> {
        let unit = Rc::new(Unit {
            tree: RefCell::new(Some(Rc::new(Tree {
                program,
                res: RefCell::new(res),
            }))),
            source,
            top,
            eval_ctx,
            origin,
            used: Cell::new(true),
            strs: RefCell::default(),
        });
        UNITS.with_borrow_mut(|(units, prune_at)| {
            if units.len() >= *prune_at {
                units.retain(|u| u.strong_count() > 0);
                *prune_at = (units.len() * 2).max(64);
            }
            units.push(Rc::downgrade(&unit));
        });
        EPOCH.set(EPOCH.get() + 1);
        unit
    }

    /// The syntax tree and scope analysis, rebuilt from the source if they
    /// were released.
    pub(crate) fn tree(&self) -> CResult<Rc<Tree>> {
        self.used.set(true);
        if let Some(t) = &*self.tree.borrow() {
            return Ok(t.clone());
        }
        let start = Instant::now();
        let tree = Rc::new(self.rebuild()?);
        let (n, ns) = REBUILT.get();
        REBUILT.set((n + 1, ns + start.elapsed().as_nanos() as u64));
        EPOCH.set(EPOCH.get() + 1);
        *self.tree.borrow_mut() = Some(tree.clone());
        Ok(tree)
    }

    /// Releases the tree in stress mode (after a use).
    pub(crate) fn after_use(&self) {
        if stress() {
            self.tree.borrow_mut().take();
        }
    }

    fn rebuild(&self) -> CResult<Tree> {
        let src = &*self.source;
        let parsed = match self.origin {
            Origin::Script | Origin::FunctionBody(_) => oxide_js_parser::parse_script(src),
            Origin::Module => oxide_js_parser::parse_module(src),
            Origin::Eval { direct: false, .. } => oxide_js_parser::parse_script(src),
            Origin::Eval { direct: true, .. } => {
                let i = &self.eval_ctx;
                let opts = ParseOptions {
                    eval: Some(EvalContext {
                        strict: i.strict,
                        new_target: i.new_target,
                        super_prop: i.super_prop,
                        super_call: i.super_call,
                        in_field_init: i.in_field_init,
                        private_names: i
                            .private_names
                            .iter()
                            .map(|n| n.to_rust_string().trim_start_matches('#').to_owned())
                            .collect(),
                    }),
                    ..ParseOptions::default()
                };
                oxide_js_parser::parse(src, Goal::Script, &opts)
            }
        };
        let program = parsed.map_err(|e| err(format!("cannot parse again: {}", e.message)))?;
        let res = match self.origin {
            Origin::Script => {
                resolve_unit(&program, &program.body, TopLevel::Script, program.strict)
            }
            Origin::Module => resolve(&program.ast, &program.body, TopLevel::Module, true, &[]),
            Origin::Eval { strict, .. } => {
                resolve_unit(&program, &program.body, TopLevel::Eval { strict }, strict)
            }
            Origin::FunctionBody(f) => resolve(&program.ast, &[], TopLevel::Script, false, &[f]),
        };
        Ok(Tree {
            program,
            res: RefCell::new(res),
        })
    }

    /// Approximate bytes of the tree, if kept.
    fn tree_bytes(&self) -> usize {
        self.tree.borrow().as_ref().map_or(0, |t| {
            let res = t.res.borrow();
            let scopes: usize = res
                .scopes
                .iter()
                .map(|s| {
                    std::mem::size_of::<crate::scope::Scope>()
                        + s.bindings.capacity() * std::mem::size_of::<crate::scope::Binding>()
                })
                .sum();
            t.program.heap_bytes() + scopes + res.by_key.capacity() * 16
        })
    }
}

/// What [`release_syntax_trees`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReleasedTrees {
    /// Trees released.
    pub released: usize,
    /// Their approximate size in bytes.
    pub bytes: usize,
    /// Trees kept (used since the previous call).
    pub kept: usize,
}

/// Releases the syntax trees of this thread's lazily compiled units (see
/// the module docs): all of them, or (`only_unused`) those no function was
/// compiled from since the previous call. Units parse their source again
/// when needed. Also forgets where the lines of dead sources are.
pub fn release_syntax_trees(only_unused: bool) -> ReleasedTrees {
    crate::lines::release_dead();
    let mut out = ReleasedTrees::default();
    UNITS.with_borrow_mut(|(units, prune_at)| {
        units.retain(|w| {
            let Some(u) = w.upgrade() else { return false };
            if u.tree.borrow().is_none() {
                return true;
            }
            if only_unused && u.used.replace(false) {
                out.kept += 1;
                return true;
            }
            out.bytes += u.tree_bytes();
            out.released += 1;
            u.tree.borrow_mut().take();
            true
        });
        *prune_at = (units.len() * 2).max(64);
    });
    out
}

/// The not yet compiled body of a stub [`CodeBlock`] (see the module
/// docs).
pub struct LazyCode {
    from: Body,
    compiled: OnceCell<Rc<CodeBlock>>,
}

/// Where a stub's body comes from.
enum Body {
    /// Compiled from a function of a unit's syntax tree.
    Unit {
        unit: Rc<Unit>,
        func: FuncId,
        name: Option<JsStr>,
        span: Option<(u32, u32)>,
    },
    /// Decoded from function `func` of a code image (see [`crate::image`]).
    Image {
        image: Rc<crate::image::Image>,
        func: u32,
    },
}

impl std::fmt::Debug for LazyCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let func = match &self.from {
            Body::Unit { func, .. } => format!("{func:?}"),
            Body::Image { func, .. } => format!("image function {func}"),
        };
        f.debug_struct("LazyCode")
            .field("func", &func)
            .field("compiled", &self.compiled.get().is_some())
            .finish()
    }
}

impl LazyCode {
    /// Takes the compiled body out (see [`crate::CodeBlock::take_nested`]).
    pub(crate) fn take_compiled(&mut self) -> Option<Rc<CodeBlock>> {
        self.compiled.take()
    }

    pub(crate) fn new(
        unit: Rc<Unit>,
        func: FuncId,
        name: Option<JsStr>,
        span: Option<(u32, u32)>,
    ) -> LazyCode {
        LazyCode {
            from: Body::Unit {
                unit,
                func,
                name,
                span,
            },
            compiled: OnceCell::new(),
        }
    }

    /// A stub decoding function `func` of `image` on first use.
    pub(crate) fn image(image: Rc<crate::image::Image>, func: u32) -> LazyCode {
        LazyCode {
            from: Body::Image { image, func },
            compiled: OnceCell::new(),
        }
    }

    /// An identity of the shared [`Unit`], its approximate size in bytes
    /// (syntax tree and scope analysis), and the compiled body if any.
    pub(crate) fn unit_info(&self) -> (usize, usize, Option<Rc<CodeBlock>>) {
        match &self.from {
            Body::Unit { unit, .. } => (
                Rc::as_ptr(unit) as usize,
                unit.tree_bytes(),
                self.compiled.get().cloned(),
            ),
            // The image's bytes are static, not a per-unit tree.
            Body::Image { image, .. } => {
                (Rc::as_ptr(image) as usize, 0, self.compiled.get().cloned())
            }
        }
    }

    /// The compiled code, compiling it on first use.
    pub fn compile(&self) -> CResult<Rc<CodeBlock>> {
        if let Some(c) = self.compiled.get() {
            return Ok(c.clone());
        }
        let (unit, func, name, span) = match &self.from {
            Body::Unit {
                unit,
                func,
                name,
                span,
            } => (unit.clone(), *func, name.clone(), *span),
            Body::Image { image, func } => {
                let code = image
                    .function(*func)
                    .ok_or_else(|| err("damaged code image"))?;
                return Ok(self.compiled.get_or_init(|| code).clone());
            }
        };
        let tree = unit.tree()?;
        tree.resolve_for(func);
        let res = tree.res.borrow();
        let mut c = Compiler::new(
            &tree.program,
            &res,
            unit.source.clone(),
            unit.top,
            CodeKind::Normal,
        );
        c.unit = Some(unit.clone());
        c.eval_ctx = unit.eval_ctx.clone();
        let code = c.compile_function_now(func, name, span);
        drop(c);
        drop(res);
        drop(tree);
        unit.after_use();
        let code = code?;
        Ok(self.compiled.get_or_init(|| code).clone())
    }

    /// The compiled code, if [`LazyCode::compile`] ran.
    pub fn compiled(&self) -> Option<Rc<CodeBlock>> {
        self.compiled.get().cloned()
    }
}

/// Whether function bodies are compiled lazily (`OXJS_LAZY_COMPILE`).
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_LAZY_COMPILE").is_none_or(|v| v != "0"))
}

/// The string of `units` from `set`, added if missing.
pub(crate) fn intern_in(set: &mut crate::hash::FastHashSet<JsStr>, units: &[u16]) -> JsStr {
    if let Some(s) = set.get(units) {
        return s.clone();
    }
    let s = JsStr::from_units(units);
    set.insert(s.clone());
    s
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use crate::code::{CodeBlock, CodeKind, Constant};

    fn functions(code: &CodeBlock) -> Vec<Rc<CodeBlock>> {
        code.consts
            .iter()
            .filter_map(|c| match c {
                Constant::Function(f) => Some(f.clone()),
                _ => None,
            })
            .collect()
    }

    fn script(src: &str) -> Rc<CodeBlock> {
        let p = oxide_js_parser::parse_script(src).expect("parses");
        crate::compile_script_lazy(p, Rc::from(src)).expect("compiles")
    }

    #[test]
    fn dead_trees_are_released_in_slices_while_deferred() {
        // Scripts whose trees are over the deferral threshold, and (the
        // second) over the size dropped in one go.
        let source = |n| {
            let mut src = String::new();
            for i in 0..n {
                src.push_str(&format!(
                    "function f{i}(a) {{ return [a, a + {i}, {{k: a}}].map((x) => x); }}\n"
                ));
            }
            src
        };
        let (src, big) = (source(4000), source(20000));
        let pending = || super::dead_trees_pending();
        assert!(!pending());
        // Without a deferral the tree goes with its unit.
        drop(script(&src));
        assert!(!pending());
        super::defer_tree_drops();
        drop(script(&src));
        if super::enabled() {
            assert!(pending());
            // Dropped whole.
            assert!(!super::release_dead_trees(Some(std::time::Instant::now())));
            drop(script(&big));
            assert!(pending());
            let mut slices = 0;
            while super::release_dead_trees(Some(std::time::Instant::now())) {
                slices += 1;
            }
            assert!(slices > 10, "{slices}");
            drop(script(&src));
            assert!(pending());
        }
        // The last deferral's end drops the rest.
        super::end_tree_drop_deferral();
        assert!(!pending());
        drop(script(&src));
        assert!(!pending());
    }

    #[test]
    fn nested_functions_are_stubs_until_compiled() {
        if !super::enabled() {
            return;
        }
        let src = "'use strict'; function outer(a, b = 1) { return function inner() { return a; }; }\n\
                   var arrow = async (x) => x;";
        let top = script(src);
        assert!(top.lazy.is_none() && !top.insns.is_empty());
        let fs = functions(&top);
        assert_eq!(fs.len(), 2);
        let outer = &fs[0];
        // The stub has the metadata closure creation needs, no code.
        assert!(outer.lazy.is_some() && outer.insns.is_empty());
        assert_eq!(outer.name.to_rust_string(), "outer");
        assert_eq!(outer.length, 1);
        assert!(outer.strict && outer.is_constructor);
        assert_eq!(outer.kind, CodeKind::Normal);
        assert_eq!(outer.jit.state.get(), crate::code::JitInfo::FAILED);
        assert!(outer.source_text().starts_with("function outer(a, b = 1)"));
        let arrow = &fs[1];
        assert!(arrow.is_async && !arrow.is_constructor);
        assert_eq!(arrow.kind, CodeKind::Arrow);
        assert_eq!(arrow.name.to_rust_string(), "arrow");

        let lazy = outer.lazy.as_ref().expect("stub");
        assert!(lazy.compiled().is_none());
        let compiled = lazy.compile().expect("compiles");
        assert!(compiled.lazy.is_none() && !compiled.insns.is_empty());
        assert_eq!(compiled.name.to_rust_string(), "outer");
        assert_eq!(compiled.length, outer.length);
        assert_eq!(compiled.span, outer.span);
        // Compiled once; later calls share the code.
        assert!(Rc::ptr_eq(&compiled, &lazy.compile().expect("compiles")));
        assert!(Rc::ptr_eq(&compiled, &lazy.compiled().expect("kept")));
        // Its own nested function is a stub again.
        let inner = functions(&compiled);
        assert_eq!(inner.len(), 1);
        assert!(inner[0].lazy.is_some());
        assert_eq!(inner[0].name.to_rust_string(), "inner");
    }

    #[test]
    fn lazy_and_eager_code_agree() {
        if !super::enabled() {
            return;
        }
        let src = "class A extends Object { static #p = 1; m() { return A.#p; } get g() { return 2; } }\n\
                   function* gen(x) { yield* [x]; }\n\
                   label: for (const k of [1]) { (function () { with ({}) { eval('k'); } })(); }";
        let p = oxide_js_parser::parse_script(src).expect("parses");
        let eager = crate::compile_script(&p, Rc::from(src)).expect("compiles");
        let lazy = script(src);
        fn flatten(code: &Rc<CodeBlock>, out: &mut Vec<Rc<CodeBlock>>) {
            let code = match &code.lazy {
                Some(l) => l.compile().expect("compiles"),
                None => code.clone(),
            };
            out.push(code.clone());
            for c in &code.consts {
                if let Constant::Function(f) = c {
                    flatten(f, out);
                }
            }
        }
        let (mut a, mut b) = (Vec::new(), Vec::new());
        flatten(&eager, &mut a);
        flatten(&lazy, &mut b);
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(&b) {
            assert_eq!(x.name, y.name);
            assert_eq!(x.span, y.span);
            assert_eq!(x.num_regs, y.num_regs);
            assert_eq!(x.insns, y.insns, "{}", x.name);
        }
    }

    /// Compiles every function of `code` (stubs included), depth first.
    fn compile_all(code: &Rc<CodeBlock>, out: &mut Vec<Rc<CodeBlock>>) {
        let code = match &code.lazy {
            Some(l) => l.compile().expect("compiles"),
            None => code.clone(),
        };
        out.push(code.clone());
        for c in &code.consts {
            if let Constant::Function(f) = c {
                compile_all(f, out);
            }
        }
    }

    #[test]
    fn released_trees_are_rebuilt_identically() {
        if !super::enabled() {
            return;
        }
        let src = "var g = 1; function a(x) { let y = x + g; return function b() {                    return [y, typeof c, (() => y * 2)()]; }; }
                   class C { #p = 3; m() { const q = this.#p; return () => q + g; } }";
        // Reference: compiled with the tree kept.
        let mut kept = Vec::new();
        compile_all(&script(src), &mut kept);
        // The same script, its tree released before any function compiles
        // (and again after each level).
        let top = script(src);
        let r = super::release_syntax_trees(false);
        assert!(r.released >= 1, "{r:?}");
        let epoch = super::syntax_tree_epoch();
        let mut rebuilt = Vec::new();
        compile_all(&top, &mut rebuilt);
        assert!(
            super::syntax_tree_epoch() > epoch,
            "the tree was parsed again"
        );
        assert_eq!(kept.len(), rebuilt.len());
        for (x, y) in kept.iter().zip(&rebuilt) {
            assert_eq!(x.name, y.name);
            assert_eq!(x.span, y.span);
            assert_eq!(x.num_regs, y.num_regs);
            assert_eq!(x.insns, y.insns, "{}", x.name);
        }
        // Used since the last call: kept; then released when unused.
        let r = super::release_syntax_trees(true);
        assert!(r.kept >= 1 && r.released == 0, "{r:?}");
        let r = super::release_syntax_trees(true);
        assert!(r.kept == 0 && r.released >= 1, "{r:?}");
    }

    #[test]
    fn deferred_functions_resolve_on_first_compile() {
        if !super::enabled() {
            return;
        }
        // Top-level function bodies are analysed when first compiled, also
        // when the tree was parsed again and a nested function compiles
        // first.
        let src = "function a(x) { var y = x; return function b() { return () => y + x; }; }
                   var e = function named() { return named; };
                   (function () { eval('1'); })();";
        let mut eager = Vec::new();
        let p = oxide_js_parser::parse_script(src).expect("parses");
        compile_all(
            &crate::compile_script(&p, Rc::from(src)).expect("compiles"),
            &mut eager,
        );
        let top = script(src);
        let a = functions(&top)[0].clone();
        let a_code = a.lazy.as_ref().expect("stub").compile().expect("compiles");
        let b = functions(&a_code)[0].clone();
        super::release_syntax_trees(false);
        let b_code = b.lazy.as_ref().expect("stub").compile().expect("compiles");
        let mut lazy = Vec::new();
        compile_all(&top, &mut lazy);
        assert_eq!(eager.len(), lazy.len());
        for (x, y) in eager.iter().zip(&lazy) {
            assert_eq!(x.name, y.name);
            assert_eq!(x.num_regs, y.num_regs);
            assert_eq!(x.insns, y.insns, "{}", x.name);
        }
        let eager_b = eager
            .iter()
            .find(|c| c.name.to_rust_string() == "b")
            .expect("b");
        assert_eq!(eager_b.insns, b_code.insns);
    }

    #[test]
    fn eval_units_parse_again_with_their_context() {
        if !super::enabled() {
            return;
        }
        // Direct eval code using `new.target` only parses with the call
        // site's context.
        let src = "new.target; (function f() { return 1; })";
        let ctx = Rc::new(crate::code::EvalInfo {
            new_target: true,
            ..Default::default()
        });
        let opts = oxide_js_parser::ParseOptions {
            eval: Some(oxide_js_parser::EvalContext {
                new_target: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let p = oxide_js_parser::parse(src, oxide_js_parser::Goal::Script, &opts).expect("parses");
        let top = crate::compile_eval_lazy(p, Rc::from(src), false, ctx, true).expect("compiles");
        super::release_syntax_trees(false);
        let mut out = Vec::new();
        compile_all(&top, &mut out);
        assert_eq!(out.len(), 2);
    }
}
