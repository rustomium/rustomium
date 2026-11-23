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

use std::cell::OnceCell;
use std::rc::Rc;

use oxide_js_parser::Program;
use oxide_js_parser::ast::FuncId;

use super::{CResult, Compiler};
use crate::code::{CodeBlock, CodeKind, EvalInfo};
use crate::scope::{Resolution, TopLevel};
use crate::string::JsStr;

/// A compiled program's syntax tree and scope analysis, kept for the lazy
/// functions compiled from it.
pub(crate) struct Unit {
    pub(crate) program: Program,
    pub(crate) res: Resolution,
    pub(crate) source: Rc<str>,
    pub(crate) top: TopLevel,
    pub(crate) eval_ctx: Rc<EvalInfo>,
}

/// The not yet compiled body of a stub [`CodeBlock`] (see the module
/// docs).
pub struct LazyCode {
    unit: Rc<Unit>,
    func: FuncId,
    name: Option<JsStr>,
    span: Option<(u32, u32)>,
    compiled: OnceCell<Rc<CodeBlock>>,
}

impl std::fmt::Debug for LazyCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazyCode")
            .field("func", &self.func)
            .field("compiled", &self.compiled.get().is_some())
            .finish()
    }
}

impl LazyCode {
    pub(crate) fn new(
        unit: Rc<Unit>,
        func: FuncId,
        name: Option<JsStr>,
        span: Option<(u32, u32)>,
    ) -> LazyCode {
        LazyCode {
            unit,
            func,
            name,
            span,
            compiled: OnceCell::new(),
        }
    }

    /// The compiled code, compiling it on first use.
    pub fn compile(&self) -> CResult<Rc<CodeBlock>> {
        if let Some(c) = self.compiled.get() {
            return Ok(c.clone());
        }
        let unit = self.unit.clone();
        let mut c = Compiler::new(
            &unit.program,
            &unit.res,
            unit.source.clone(),
            unit.top,
            CodeKind::Normal,
        );
        c.unit = Some(unit.clone());
        c.eval_ctx = unit.eval_ctx.clone();
        let code = c.compile_function_now(self.func, self.name.clone(), self.span)?;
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
}
