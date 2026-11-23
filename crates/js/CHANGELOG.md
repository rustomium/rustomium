# Changelog: oxide-js

All notable changes to the `oxide-js` crates (`oxide-js`, `oxide-js-parser`, `oxide-js-bytecode`,
`oxide-js-gc`, `oxide-js-regexp`, `oxide-js-vm`, `oxide-js-builtins`, `oxide-js-jit`, `oxide-js-capi`) are listed
here.
The crates share one version number. The format follows [Keep a Changelog](https://keepachangelog.com/),
and versions follow [Semantic Versioning](https://semver.org/) (pre-1.0: minor releases may break the API).

Release with `cargo xtask release` (see `xtask/src/release.rs`).

## [0.1.0-alpha.1] - Unreleased

First public pre-release.

- ECMAScript engine in safe Rust: parser with early errors, register bytecode, handle-based GC,
  interpreter; test262 98.7% (parse-only 100%).
- Embedding API: `Runtime` (builder, limits, interrupt handle), `Value`, `Object`, `Array`, `Function`,
  `Promise`, native functions, host classes (`Class<T>`), module loaders (`FsLoader`, `MemoryLoader`),
  `JsError` with stacks.
- Optional features: `intl` (ECMA-402 on ICU4X), `temporal`, `serde_json`.
- C API (`oxide-js-capi`) with `include/oxide_js.h`.

### Performance

The interpreter is about 3–4× faster than in the first import (`cargo xtask bench jsspeed`, oxjs:
SunSpider 1.0.2 geomean 135 → 35 ms, JetStream 2.2 non-Wasm subtests without `float-mm.c`
638 → 178 ms, our microbenchmarks 172 → 60 ms; `float-mm.c` now completes, in about 57 s per
iteration; see the README's testbench section for the comparison with Chrome).

- Interpreter loop: one contiguous value stack for arguments and registers, a single accumulator,
  JS→JS calls that push a frame without allocating, cold instructions moved out of the hot loop,
  inline Number fast paths for arithmetic, comparisons and bit operations, a comparison fused with
  the conditional jump that follows it, and dense-array / typed-array element fast paths.
- Inline caches (`oxide_js_vm::ic`): monomorphic caches for own and prototype-chain data
  properties, accessors, missing properties, `Array` `length`, primitive receivers and property
  additions (shape transitions), backed by a VM-wide megamorphic cache; inline caches for global
  variables (lexical bindings and global object properties).
- Shapes: a lookup cache keyed by (shape, key identity), linear scans for small shapes, shaped
  mode up to 512 properties for objects whose properties are named in the source (64 otherwise),
  precomputed shapes for closures, arguments objects and iterator results.
- Bytecode compiler: local registers are used in place as operands (no copy to a temporary) when
  the other operand cannot assign them; `BinaryReg` / `BinaryInt` instructions; unused postfix
  updates compile as prefix ones; no redundant register initialization at function entry.
- Strings: `JsStr` is one pointer (so `Value` is 16 bytes), stores strings of up to 20 code units
  inline and builds ropes for long concatenations (flattened once, iteratively).
- A fast seeded hasher (`oxide_js_bytecode::hash`) for property, shape and `Map`/`Set` tables.
- Built-ins: dense fast paths for `Array.prototype` `push` / `pop` / `shift` / `splice`, element
  reads and `CreateListFromArrayLike`; direct stepping of `for (… of array)`; faster
  `JSON.parse` (no-escape strings, integer literals, a key cache); lazy RegExp legacy statics;
  for-in without shadowing bookkeeping when the prototype chain has no enumerable properties;
  integer `%` and `ToInt32` / `ToUint32` without `fmod`; `instanceof` with the default
  `@@hasInstance` skips the native call.
- GC: collections start when the allocations since the last one reach twice the live cell count
  (was once), halving collection work for programs with large live heaps.

### Baseline JIT (experimental, off by default)

The Cranelift baseline JIT (decision D-07) in the new crate `oxide-js-jit`, built with the
`oxide-js` feature `jit` and controlled with `RuntimeBuilder::jit`, `Runtime::set_jit` or
`OXJS_JIT` (`OXJS_JIT_THRESHOLD` sets the tier-up threshold; oxjs: `--jit`, `--no-jit`,
`--jit-threshold <n>`; `cargo xtask test262 --jit --jit-threshold 0`;
`cargo xtask bench jitspeed` compares the interpreter with the JIT).
It stays off by default for now: a few builtin-bound tests are still 2-6% slower with it (see
below).

`cargo xtask bench jitspeed` (median of 3 interleaved runs, geometric means, interpreter vs JIT):
SunSpider 1.39× (first slice: 1.18×), JetStream subset 1.31× (1.10×), our microbenchmarks
1.20× (1.09×); for example property access 2.1×, calls 1.6×, richards 1.6×, delta-blue 1.3×,
float-mm 2.3×. The object-heavy tests that were slower are now faster (Air 1.10×, Basic 1.01×,
cdjs 1.27×, raytrace 1.05×, 3d-raytrace 1.36×, richards); still slightly slower:
`date-format-xparb`, `FlightPlanner`, `regexp` (0.94-0.97×) and a few string and regexp tests at
0.98×.

- Tier-up after 500 calls plus loop back-edges per code block (generators and async functions, and
  code in a `with` statement or the scope of a sloppy direct `eval`, stay interpreted). Each
  bytecode instruction becomes Cranelift IR; only the first instruction of each straight-line run
  is an entry point, and helpers return straight out of the function, which keeps compile time
  linear in the function size.
- Compiled code keeps the interpreter's frame layout (registers in the VM's value stack, the
  accumulator in the VM), so the GC sees every value and leaving compiled code is possible at
  any instruction. Inline: register moves, constants (strings from a per-function constant
  pool), Number arithmetic, comparisons fused with the following conditional jump, `==` /
  `===` / `!=` / `!==` for every type (strings through a small helper), `typeof` of primitives,
  `!` and truthiness tests, int32 bitwise operators and `%`, `this`, TDZ checks, jumps.
- Objects in place: the VM describes where objects live in its GC heap (`oxide_js_vm::jit::JitLayout`:
  `repr(u8)` cell, object-kind, property-storage and slot enums, the heap's cell array from the
  new `oxide_js_gc::RawLayout`), and the JIT checks the description against a live object when it
  is installed (layouts Rust leaves undefined, `Vec` and `Option<ObjRef>`, are measured). Compiled
  code reads and writes monomorphic own data properties in place behind a handle and shape guard;
  small helpers that read the heap directly (no VM entry) handle prototype data properties,
  polymorphic sites, property additions by a cached shape transition, Array `length`, dense
  elements and global variables; binary operators on primitives (string concatenation) get a
  light helper. Only misses enter the VM.
- Calls: when an instruction pushes a frame (a call, `new`, a getter or setter) and the callee is
  compiled, its compiled code runs directly, nested on the native stack with the caller's context
  block, and returns to the caller's compiled code; everything unusual (uncompiled callees, native
  stack use past 512 KiB, exceptions) leaves compiled code and the interpreter re-enters it
  afterwards.
- Step accounting: compiled code charges the step budget for every instruction it runs (once
  per straight-line run, counting the instruction pairs the interpreter fuses as one), and one
  budget is shared by all compiled activations, so step limits stop compiled code about where
  they stop the interpreter (test262 results no longer depend on the JIT). Safepoints (GC,
  interrupts, the step limit) at loop back-edges and calls.
- x86-64 and AArch64; other targets keep interpreting. The JIT is the only engine code with
  `unsafe`, all of it in one module of `oxide-js-jit`; the VM reaches it through the safe
  `oxide_js_vm::jit::JitBackend` trait.

### Changed (internal crates, unstable API)

- `Value` is `#[repr(u8)]` with explicit tags (layout documented in `oxide_js_vm::value::layout`,
  shared with the JIT); `CodeBlock::jit` holds the JIT's hotness counter and state; `Vm::set_jit`,
  `Vm::jit_exec` and the other `jit_*` entry points form the VM side of the JIT interface.
- Inline caches: a site whose head is an own data property keeps up to three more own-data
  resolutions for other shapes (`ic::install`, `ic::pic_find`), checked by the interpreter and by
  compiled code before the megamorphic cache.
- `oxide_js_gc::Heap` slots and `oxide_js_vm` `Cell`, `ObjectKind` (tags in
  `object::kind_tags`), `shape::Slot`, `shape::Elements` and the named-property storage have
  defined (`repr`) layouts; `Heap::raw_layout` / `raw_base` and `Vm::jit_layout` describe them.
- `Vm::set_html_dda` gives an object `[[IsHTMLDDA]]` (use it instead of setting
  `JsObject::html_dda`: compiled code relies on the VM knowing whether such objects exist).
- `GetPrototypeFromConstructor` reads a closure's `prototype` slot directly while the closure
  keeps its creation shape (faster `new` in the interpreter and the JIT).

- `oxide_js_bytecode::code::CodeBlock::ics` is now `Box<[InlineCache]>` (eight `Cell<u64>` words
  per site, layout defined in `oxide_js_vm::ic`); new instructions `Insn::BinaryReg` and
  `Insn::BinaryInt`.
- `oxide_js_vm::realm::Realm::global_lex` maps names to indices into the new `global_lex_values`
  (stable indices for inline caches); use `Realm::lex` / `lex_mut` / `lex_contains` /
  `lex_insert`. `global_lex`, `var_names`, `MapData::index` and `ForInData::visited` use the fast
  hasher; `ForInData` has a new `last` field.
- `oxide_js_vm::object::tags::ARRAY_ITERATOR` and `Intrinsics::array_iterator_next` let the
  interpreter recognize the built-in array iterator.
- `JsStr::addr`, `JsStr::from_unit`, `Shapes::transition_to` / `lookup_transition`,
  `PropertyMap::from_shape` / `push_shaped` / `slot` / dictionary accessors are new.
