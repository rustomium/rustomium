//! # oxide-js
//!
//! An embeddable JavaScript (ECMAScript 2025+) engine written in safe Rust:
//! parser with all early errors, bytecode compiler, interpreter with
//! inline caches, precise garbage collector, the full standard library
//! (optionally with ECMA-402 `Intl` and `Temporal`) and ES modules.
//!
//! ## Quick start
//!
//! ```
//! use oxide_js::Runtime;
//!
//! let mut rt = Runtime::new();
//! rt.register_function("greet", |cx| {
//!     let name: String = cx.arg(0)?;
//!     Ok(format!("Hello, {name}!"))
//! })?;
//! let s: String = rt.eval_as("greet('embedder')")?;
//! assert_eq!(s, "Hello, embedder!");
//! # Ok::<(), oxide_js::JsError>(())
//! ```
//!
//! ## Concepts
//!
//! * [`Runtime`]: one engine instance (heap, global object, job queue).
//!   Create it with [`Runtime::new`] (built-ins + `print`),
//!   [`Runtime::new_bare`] (built-ins only) or [`Runtime::builder`].
//! * [`Value`]: a JavaScript value. Primitives are plain Rust data; objects
//!   are rooted handles ([`Object`], and the typed views [`Array`],
//!   [`Function`], [`Promise`]).
//! * [`Context`]: anything that can run JavaScript operations — the
//!   `Runtime` at the top level and the [`CallContext`] inside native
//!   functions. Handle methods take `cx: &mut impl Context`.
//! * [`JsError`]: errors in both directions. A JavaScript exception
//!   surfaces as `Err(JsError::Thrown { .. })`; a `JsError` returned from a
//!   native function is thrown into JavaScript (the original value when the
//!   error came from the engine, otherwise a new error object of the same
//!   name).
//!
//! ## Embedding patterns
//!
//! **Native functions.** [`Runtime::register_function`] and
//! [`Function::new`] wrap Rust closures. Arguments convert with
//! [`CallContext::arg`] (any [`FromJs`] type: numbers, strings, `Option<T>`
//! for optional arguments, `Vec<T>` for arrays, handles, [`Value`]); the
//! result is any [`IntoJs`] type.
//!
//! **Calling into JavaScript.** Evaluate code with [`Runtime::eval`] /
//! [`Runtime::eval_as`], read globals with [`Runtime::global`] and call
//! functions with [`Function::call`].
//!
//! **Host classes.** [`Class`] exposes a Rust struct as a JavaScript class
//! with a constructor, methods, accessors and static methods; instances
//! share the Rust value ([`Object::host_data`]).
//!
//! **Promises and async.** [`Promise::new`] returns a promise and its
//! [`Resolvers`]; settle it from Rust whenever the host operation finishes,
//! then drive reactions with [`Runtime::run_jobs`] or wait for one promise
//! with [`Runtime::await_promise`]. The engine has no event loop or timers
//! of its own: the host decides when jobs run.
//!
//! **Modules.** Install a [`ModuleLoader`] ([`FsLoader`], [`MemoryLoader`]
//! or your own) and use [`Runtime::load_module`] / [`Runtime::import`];
//! without a loader, `import` fails.
//!
//! ## Rooting and garbage collection
//!
//! Every object handle is a GC root: the object lives while a handle (or a
//! clone) exists, and dropping the last clone releases it. Handles can be
//! stored anywhere in Rust (structs, closures, collections) — there are no
//! lifetimes to manage. The flip side: a cycle that passes through a Rust
//! handle (e.g. a closure that captures the object it is stored on) is
//! never collected; keep such references weak on the Rust side or break the
//! cycle explicitly. Handles are tied to their runtime; using a handle with
//! another runtime panics.
//!
//! ## Sandboxing untrusted scripts
//!
//! A runtime has no I/O: scripts can only reach what the host exposes
//! (`print` with [`Runtime::new`], nothing with [`Runtime::new_bare`]; no
//! module loader unless installed). Bound execution with
//! [`Runtime::set_step_limit`] (instruction budget),
//! [`Runtime::set_heap_limit`], [`Runtime::set_stack_limit`] and
//! [`Runtime::interrupt_handle`] (stop from another thread, e.g. a
//! watchdog). A tripped limit returns [`JsError::Halted`], which scripts
//! cannot catch. See `examples/sandboxed_eval.rs`.
//!
//! ## Threading
//!
//! [`Runtime`], [`Value`] and the handles are `!Send` and `!Sync`: a runtime
//! lives on the thread that created it. Use one runtime per thread for
//! parallelism; only the interrupt handle (`Arc<AtomicBool>`) crosses
//! threads. Deeply recursive scripts need native stack: the default stack
//! budget (4 MiB) suits threads with at least 8 MiB of stack — run the
//! engine on a thread with a larger stack and raise
//! [`Runtime::set_stack_limit`] for heavy workloads.
//!
//! ## Cargo features
//!
//! * `intl` (default): ECMA-402 `Intl` and locale-aware `toLocaleString`,
//!   `localeCompare`, `toLocaleUpperCase` through ICU4X compiled data. This
//!   is most of the binary size; without it `Intl` is absent and the
//!   `toLocale*` methods fall back to their locale-independent forms.
//! * `temporal` (default): the `Temporal` global.
//! * `serde_json`: `Value::from_json` / `Value::to_json` (`serde_json::Value` conversions).
//! * `wasm` (default): the `WebAssembly` global (`oxide-js-wasm`): MVP and
//!   the common post-MVP features, run by an interpreter or, with `jit` on,
//!   compiled to machine code by Cranelift, in the background and when
//!   functions are first called (`OXJS_WASM_JIT=0` keeps WebAssembly
//!   interpreted; `OXJS_WASM_LAZY=0` compiles every function when a
//!   module is created).
//! * `jit` (default): the Cranelift baseline JIT (`oxide-js-jit`, x86-64
//!   and AArch64). Hot functions are compiled on a background thread and
//!   then run as machine code. On unless turned off with
//!   [`RuntimeBuilder::jit`]`(false)`, [`Runtime::set_jit`] or `OXJS_JIT=0`
//!   (other hosts, and processes that may not create executable memory,
//!   always interpret). It is the only part of the engine with `unsafe`
//!   code.
//!
//! Without both `intl` and `temporal` there is no IANA time zone database:
//! `Date` uses UTC (or an offset zone set with [`set_default_time_zone`]).
//!
//! ## Stability
//!
//! The API documented here is the supported embedding surface. The engine
//! internals are reachable through [`raw`] and [`Runtime::vm_mut`] for
//! advanced embedders (the browser's DOM bindings use them); they carry no
//! stability guarantee.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod class;
mod context;
mod error;
mod handle;
mod host;
#[cfg(feature = "serde_json")]
mod json;
mod module;
mod native;
mod object;
mod runtime;
mod value;

pub use class::{Class, ClassBuilder};
pub use context::{CallContext, Context};
pub use error::{ExceptionId, JsError};
pub use module::{FsLoader, MemoryLoader, ModuleLoader};
pub use object::{
    Array, Function, Object, Promise, PromiseState, Property, PropertyKey, Resolvers,
};
#[cfg(feature = "jit")]
pub use oxide_js_jit::set_idle_hook as set_jit_idle_hook;
pub use runtime::{Runtime, RuntimeBuilder, jit_available};
pub use value::{BigInt, FromJs, IntoJs, JsString, Symbol, Value};

pub(crate) use context::error_value;

/// **Unstable** access to the engine internals.
///
/// These crates are the engine's building blocks; their APIs change
/// without notice between releases. Use them only for what the stable API
/// does not cover yet (e.g. host objects with exotic property behaviour).
/// Values obtained through the raw VM are only rooted until the next
/// facade call — root them in `Vm::persistent` or wrap them with
/// [`Object::from_raw`].
pub mod raw {
    pub use oxide_js_bytecode as bytecode;
    pub use oxide_js_gc as gc;
    pub use oxide_js_parser as parser;
    pub use oxide_js_vm as vm;
    /// The WebAssembly engine (feature `wasm`).
    #[cfg(feature = "wasm")]
    pub use oxide_js_wasm as wasm;
}

/// The VM crate (alias of [`raw::vm`], kept for existing embedders).
#[doc(hidden)]
pub use oxide_js_vm as vm;

/// Commonly used items: `use oxide_js::prelude::*;`.
pub mod prelude {
    pub use crate::{
        Array, CallContext, Class, Context, FromJs, Function, IntoJs, JsError, Object, Promise,
        Runtime, Value,
    };
}

/// Version of the oxide-js engine.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Forces the local time zone used by `Date`, `Intl.DateTimeFormat` and
/// `Temporal.Now` (process-wide; an IANA name or `±HH:MM`). `None` restores
/// host detection (`TZ`, then the OS zone, then UTC). Embedders that need
/// deterministic output (test runners) set `Some("UTC")`.
pub fn set_default_time_zone(tz: Option<&str>) {
    oxide_js_builtins::set_default_time_zone(tz);
}

fn syntax_error(source: &str, err: &oxide_js_parser::ParseError) -> JsError {
    JsError::Syntax(err.describe(source))
}

/// Parses `source` as a classic script, reporting early errors as
/// [`JsError::Syntax`]. Nothing is evaluated.
///
/// ```
/// assert!(oxide_js::parse_script("let x = 1;").is_ok());
/// assert!(oxide_js::parse_script("let let = 1;").is_err());
/// ```
pub fn parse_script(source: &str) -> Result<(), JsError> {
    oxide_js_parser::parse_script(source)
        .map(drop)
        .map_err(|e| syntax_error(source, &e))
}

/// Parses `source` as a module, reporting early errors as
/// [`JsError::Syntax`]. Nothing is linked or evaluated.
pub fn parse_module(source: &str) -> Result<(), JsError> {
    oxide_js_parser::parse_module(source)
        .map(drop)
        .map_err(|e| syntax_error(source, &e))
}

#[cfg(test)]
mod api_tests;
#[cfg(test)]
mod tests;
#[cfg(all(test, feature = "wasm"))]
mod wasm_tests;
