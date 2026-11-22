# Changelog: oxide-js

All notable changes to the `oxide-js` crates (`oxide-js`, `oxide-js-parser`, `oxide-js-bytecode`,
`oxide-js-gc`, `oxide-js-regexp`, `oxide-js-vm`, `oxide-js-builtins`, `oxide-js-capi`) are listed here.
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

### Changed (internal crates, unstable API)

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
