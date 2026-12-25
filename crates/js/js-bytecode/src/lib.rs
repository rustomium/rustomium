//! oxide-js: scope analysis and register-based bytecode compiler.
//!
//! Pipeline: [`oxide_js_parser`] AST → [`scope::resolve`] (hoisting,
//! closure capture analysis, `eval`/`with` pessimization) → `compile`
//! (accumulator-style register bytecode, see [`code::Insn`]).
//!
//! ```
//! let program = oxide_js_parser::parse_script("var x = 1 + 2;").unwrap();
//! let code = oxide_js_bytecode::compile_script(&program, "var x = 1 + 2;".into()).unwrap();
//! assert!(!code.insns.is_empty());
//! ```

#![forbid(unsafe_code)]

pub mod code;
mod compiler;
pub mod hash;
pub mod image;
mod lines;
pub mod scope;
pub mod string;

pub use code::{CodeBlock, Constant, Insn};
pub use compiler::{
    CompileError, LazyCode, ModuleExport, ModuleImport, ModuleInfo, ModuleRequest, ReleasedTrees,
    bigint_literal_to_decimal, compile_eval, compile_eval_lazy, compile_function_body,
    compile_function_body_lazy, compile_module, compile_module_lazy, compile_script,
    compile_script_lazy, dead_trees_pending, defer_tree_drops, end_tree_drop_deferral,
    number_to_string, rebuilt_trees, release_dead_trees, release_syntax_trees, syntax_tree_epoch,
};
pub use string::JsStr;
