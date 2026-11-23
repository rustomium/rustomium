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
//! * [`jsapi`]: the `WebAssembly` namespace object ([`install`]).
//!
//! Supported: the MVP plus multi-value, sign-extension operators,
//! non-trapping float-to-int conversions, bulk memory operations,
//! reference types, mutable globals import/export, `i64` ⇄ `BigInt`
//! integration and extended constant expressions. Not supported: SIMD,
//! threads and shared memories, exception handling, tail calls, multiple
//! memories, 64-bit memories, typed function references and GC.

#![forbid(unsafe_code)]

pub mod backend;
pub mod decode;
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
