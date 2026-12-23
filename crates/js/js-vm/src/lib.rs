//! oxide-js: interpreter, object model, shapes and inline caches.
//!
//! The VM executes [`oxide_js_bytecode`] code blocks. Its main pieces:
//!
//! * [`value`]: the [`Value`] type (an enum for now; NaN-boxing later);
//! * [`object`] / [`shape`]: objects with hidden classes (shapes), dense
//!   and sparse element storage and all exotic kinds;
//! * [`props`] / [`proxy`]: the object internal methods;
//! * [`interp`]: the register/accumulator interpreter (frame layout in its
//!   module docs); [`ic`]: inline caches for properties and globals;
//!   [`jit`]: the safe hook interface to the optional baseline JIT
//!   (`oxide-js-jit`);
//! * [`generator`] / [`promise`]: coroutines, async functions and the job
//!   queue; [`module`]: module linking and evaluation;
//! * [`vm`]: the agent tying it together, including GC rooting: every heap
//!   reference is a handle into an `oxide_js_gc::Heap` and collections only
//!   happen at interpreter safepoints.
//!
//! The standard library lives in `oxide-js-builtins`, installed through
//! [`vm::HostHooks::init_realm`].

#![forbid(unsafe_code)]

pub mod bigint;
mod call;
mod codecache;
mod compact;
pub mod conv;
mod dispose;
mod envops;
pub mod eval;
pub mod evlog;
mod gcstats;
pub mod generator;
pub mod guard;
pub mod heap;
pub mod ic;
pub mod icstats;
pub mod imagestore;
pub mod interp;
pub mod iter;
pub mod jit;
pub mod memreport;
pub mod module;
pub mod object;
mod pool;
mod prims;
pub mod promise;
pub mod props;
pub mod proxy;
pub mod realm;
pub mod retain;
pub mod shape;
pub mod stack;
pub mod trace;
pub mod typed;
pub mod value;
pub mod vm;

pub use compact::{FORWARDED as COMPACT_FORWARDED, ObjView};
pub use object::{
    CallCtx, HostClass, HostData, HostExotic, HostNamed, HostPayload, JsObject, NativeFn,
    ObjectKind, RealmId, SlotValues,
};
pub use oxide_js_gc::{CHUNK_SHIFT, CHUNK_WORDS, COMPACT_BIT, header as compact_header};
pub use props::PropertyDescriptor;
pub use value::{JsStr, ObjRef, PropertyKey, RawValue, Symbol, Value};
pub use vm::{
    ArrayPart, CodeGeneration, DenseElems, ErrorType, GcHooks, GcMarker, Halt, JsResult, Throw, Vm,
};

/// Maximum string length in code units.
pub const MAX_STRING_LEN: usize = (1 << 30) - 25;
