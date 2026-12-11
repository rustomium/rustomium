//! oxide-js: WebAssembly.
//!
//! A WebAssembly engine for the oxide-js JavaScript engine, in safe Rust:
//!
//! * [`decode`]: the binary format, decoded into a [`decode::Module`];
//! * [`validate`]: validation (spec-exact), compiling each function body
//!   into the slot-based internal code of [`ir`];
//! * [`interp`]: the interpreter, always available;
//! * [`mod@backend`]: the hook for a compiled tier (the Cranelift tier is in
//!   `oxide-js-jit`, the only engine crate with `unsafe` code);
//! * [`runtime`]: instances, instantiation, calls between JS, the
//!   interpreter and compiled code, value conversions;
//! * [`jsapi`]: the `WebAssembly` namespace object ([`install`]);
//! * [`canon`]: canonical types (iso-recursive equivalence) and subtyping;
//! * [`gc`]: structs, arrays and `i31` references.
//!
//! Supported: the MVP plus multi-value, sign-extension operators,
//! non-trapping float-to-int conversions, bulk memory operations,
//! reference types, mutable globals import/export, `i64` ⇄ `BigInt`
//! integration, extended constant expressions, SIMD,
//! multiple memories, 64-bit memories and tables (memory64), tail calls
//! (`return_call`, `return_call_indirect`) and exception handling
//! (`try_table`, `throw`, `throw_ref`, `exnref`, the legacy
//! `try`/`catch`/`rethrow`/`delegate`; `WebAssembly.Tag`, `Exception` and
//! `JSTag`), typed function references (`call_ref`, `return_call_ref`,
//! `br_on_null`, non-nullable locals, table initializers) and GC
//! (recursion groups, subtyping, structs, arrays, `i31ref`, casts; GC
//! objects are opaque JS objects managed by the VM's collector). Functions
//! that use references run in the interpreter. Not supported: threads and
//! shared memories.

#![forbid(unsafe_code)]

pub mod backend;
pub mod canon;
pub mod decode;
pub mod gc;
pub mod interp;
pub mod ir;
pub mod jsapi;
pub mod runtime;
pub mod simd;
pub mod types;
pub mod validate;

pub use backend::{Backend, CompiledInstance, CompiledModule};
pub use decode::CompileError;
pub use jsapi::{backend, install, set_backend};
pub use runtime::{Exit, ModuleRt, Trap};

#[cfg(test)]
mod tests;
