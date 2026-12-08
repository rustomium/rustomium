# Changelog: oxide-js

All notable changes to the `oxide-js` crates (`oxide-js`, `oxide-js-parser`, `oxide-js-bytecode`,
`oxide-js-gc`, `oxide-js-regexp`, `oxide-js-vm`, `oxide-js-builtins`, `oxide-js-jit`, `oxide-js-wasm`, `oxide-js-capi`) are listed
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
- Tracing hook (`oxide_js_vm::trace::set_trace_hook`): an embedder learns of every garbage
  collection (minor or full), script compilation, lazy function compilation and baseline JIT
  compilation, with its start and end time and what was compiled; while the hook reports itself
  disabled a report costs one load. `Vm::function_origin` names a function and its script for
  traces, `Vm::has_pending_jobs` tells whether microtasks are queued.
- "Why is this alive?" (`oxide_js_vm::retain`): `Vm::retention` walks everything a full collection
  would keep, outside any collection, and records what reaches each cell and realm first;
  `Vm::retaining_path`, `Vm::why_alive(object)` and `Vm::detached_realms_report` print the path
  from a root, one step per line, with cell kinds, function names and scripts, property names and
  scope variables. Embedders name their root sets (`GcMarker::section`) and describe their
  external objects and state (`GcHooks::describe_external`, `GcHooks::describe_state`);
  `oxide_js_gc::EdgeScanner` lists what one cell or root set refers to. `OXJS_GC_RETAIN=1` prints
  one line per full collection (live cells, realms in use, detached and alive, freed, primitive
  table entries and pins, shapes, the code cache, the embedder's state) and the retaining path of
  every detached realm that survived, the first time it is seen (`oxjs-retain …` lines, to stderr
  or `OXJS_GC_STATS_FILE`). Off, nothing changes: a `GcMarker::section` call is one test.
- Allocation and collection counters (`OXJS_GC_STATS=2`, `Vm::set_gc_counters`,
  `Vm::gc_counters_json`; stage 0 of the young-generation work): cells allocated by kind and by
  site (an instruction, or the receivers of a constructor), how many die in or survive their first
  collection, the final number of named properties of ordinary objects and how many of them could
  live in a compact layout, array lengths, environment sizes, what triggered each collection with
  its pause, and the traffic of the primitive table and of the buffer pools. Printed as one line
  `oxjs-gc-counters {json}` when the VM is dropped (`OXJS_GC_STATS_FILE=<path>` appends the lines
  to a file instead; `OXJS_GC_STATS_EVERY=<n>` also writes the line after every `n`-th collection,
  for the agents of a browser, which are not dropped when the process exits). Off, a VM pays one test per allocated cell; `OXJS_GC_STATS=1` prints the
  pause times as before.
- Named properties in the object's cell (stage 1 of the young-generation work,
  `docs/design-nursery.md` §10): the named properties of an object in shaped mode are 8-byte words,
  the first six inside the object and the rest in an overflow buffer, instead of 16-byte tagged
  slots in a separate vector. An accessor takes two adjacent words (getter, setter), so a slot index
  is a property's position only in shapes without accessors (`Shapes::nslots`,
  `PropertyMap::shaped_slot`, `slot_count`, `slot_pair`). Objects with at most six words (96% of the
  ordinary objects of the benchmark scripts) no longer take or return a slot buffer, closures,
  iterator results and `arguments` objects neither; an inline-cache hit on such a word loads three
  words fewer in compiled code and checks no slot tag. A heap cell is 160 bytes instead of 128.
  `PropertyMap::from_shape` takes the slot words; `JitLayout` describes the new layout
  (`named_len`, `named_inline`, `named_overflow`, `inline_slots`). No API change for embedders.

### Web compatibility

- Sloppy-mode ordinary functions have own `arguments` and `caller` properties (non-writable,
  non-enumerable, non-configurable data properties after `length` and `name` in key order), as
  in V8, so `f.caller`, `f.arguments` and `arguments.callee.caller` no longer throw from
  Function.prototype's %ThrowTypeError% accessors (pages such as ansa.it failed on this). While
  `f` runs, `f.arguments` is an arguments object with the arguments of its innermost activation
  and `f.caller` the calling function if that is sloppy too; otherwise both are `null` (a strict
  caller is never revealed; `[[GetOwnProperty]]` keeps reporting `null`, so the invariants of
  non-writable, non-configurable properties hold). Strict functions, arrows, methods, classes, generators and async
  functions still have none (ECMAScript §17.1 allows the extension for sloppy functions only).
  The properties are created lazily together with the pending `prototype`, and inline caches do
  not cache them; 23 more test262 tests pass (`caller` feature, `arguments.callee.caller`).
- Calling or constructing a value that is not callable names the callee's source text, as V8
  does: `TypeError: window.turner_getGuid is not a function`, `o.a is not a constructor` (it
  was `not a function`, which made errors on pages such as cnn.com hard to compare with
  Chrome's). Member chains (`a.b`, `a?.b`, `a[k]`, `this.#p`) are named; a call whose
  arguments are followed by more of the chain (`a.b().c()`) keeps the short message.

- `stack` is an own accessor of each error object, as in V8, instead of the
  `Error.prototype.stack` accessor of the TC39 error-stack-accessor proposal. Every error (and
  every object given to `Error.captureStackTrace`) gets a non-enumerable, configurable `stack`
  property whose getter and setter are shared by all errors of a realm; the getter returns the
  trace (still formatted on first read) or whatever was assigned, and the setter accepts any
  value (`e.stack = {}` reads back the object; it threw "Error.prototype.stack must be a
  string", which stopped Kasada's bot-protection script on Twitch and many other sites).
  Receivers without a trace read `undefined` and ignore assignments; there is no
  `Error.prototype.stack`. `Error.captureStackTrace` defines the accessor with
  `[[DefineOwnProperty]]` checks (non-extensible targets and a non-configurable `stack` throw,
  as in V8), and errors created while `Error.stackTraceLimit` is not a number have a `stack` of
  `undefined`. The proposal's 35 test262 tests (`built-ins/Error/prototype/stack`) are expected
  failures. New `Vm` API: `define_stack_accessor`, `stack_getter`, `stack_setter`,
  `stack_value`, `set_stack_value`, `attach_stack_trace` (platform exceptions with a trace).

- `Vm::builtin_script_prefix`: functions of scripts whose path starts with it (an embedder's
  platform APIs written in JavaScript) read as `function name() { [native code] }` through
  `Function.prototype.toString`, and their frames are left out of stack traces, as V8 shows
  Blink's bindings. Native accessors read as `function get name() { [native code] }` (it was
  `function () { ... }`), as in V8.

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
- Lazy stack text for `Error.captureStackTrace`: the trace is captured as frames (code block,
  position, name) and the `stack` value is a lazy string (`JsStr::lazy`, `LazyText`) that is
  formatted the first time its length or units are needed. `stack` stays an own writable,
  configurable, non-enumerable data property (or `[[ErrorData]]` for error objects), with the
  header taken at capture time; `Error.stackTraceLimit` applies as before. Error headers are built
  as JS strings (`Vm::error_header_str`). `oxide_js_vm::stack::frames_formatted` counts formatted
  traces (tests check that creating and throwing errors formats none). JetStream chai: 10.1 s →
  0.54 s per iteration; 100k `captureStackTrace` calls 13 frames deep: 899 → 477 ms.
- Substring slices: `JsStr::slice` (used by `slice`, `substring`, `substr`, `trim*`, `split`,
  `at`/`charAt` and RegExp results) returns a view (root parent + offset) for results longer than
  `INLINE_LEN` units that are at least 1/`MAX_SLICE_RETAIN` (a quarter) of the root string, so a
  slice never keeps more than 4× its own size alive; slices of slices point at the root buffer,
  rope parents are flattened once, shorter results are still copied. `units()` reads the parent's
  buffer in place. A lexer loop `str = str.slice(n)` over 178k units: 3151 → 84 ms;
  OfflineAssembler: 10.7 s → 3.7 s (5 iterations). Memory reports count a slice's parent buffer.
- RegExp prefilter: a compiled pattern records, for up to 8 offsets from a match start, the
  ASCII code units the character there can be (from the matcher program: alternations,
  classes, case folding, optional parts and loops; lookarounds consume nothing) and the
  minimum match length. `find_from` skips start positions that fail on an ASCII unit without
  running the backtracking matcher and stops when too few units are left; non-ASCII units
  always go to the matcher, so surrogate pairs and case folding into ASCII are unaffected.
  oxjs, ms per iteration: regex-dna 117 → 33, Octane regexp 168 → 124, coffeescript-wtb
  3830 → 2840.
- Deferred scope analysis: `scope::resolve_deferring` (used for lazily compiled scripts and
  eval code) leaves out the bodies of functions met at the top level (listed in
  `Resolution::deferred`) and `scope::resolve_deferred` analyses one before its first
  compilation, also after a released syntax tree was parsed again. Exact while the top-level
  scope has no bindings (scripts, sloppy indirect eval without top-level lexical
  declarations); otherwise everything is analysed up front as before. `lazy::Tree::res` is a
  `RefCell`. JetStream first-/multi-inspector-code-load (a 2 MB eval defining one function):
  33.8 → 24.4 ms per iteration.
- `JsStr::to_rust_string` narrows runs of ASCII 16 code units at a time (new
  `string::utf16_to_string_lossy`); it converts the source of every `eval` and `new Function`.
- Baseline JIT compile cost: code blocks of at least `oxide_js_jit::LARGE_FUNCTION` (256)
  instructions are compiled in the background without Cranelift's optimization passes
  (`opt_level = "none"`); translation emits about 60 Cranelift instructions per bytecode
  instruction and the e-graph pass took a third of the compile time while gaining nothing
  measurable on such functions. Smaller (hot loop) functions keep `speed`. Octane regexp, whose
  nine `runBlock*` functions (560–1150 instructions) took 45–110 ms each: total process CPU
  2.03 → 1.88 s for 10 iterations, main thread unchanged. `OXJS_JIT_STATS=1` prints, when the
  JIT is dropped, the number of compiled functions, instructions, failures, total compile time,
  the slowest functions and names compiled more than once.
- Size-scaled tier-up (`oxide_js_vm::jit::tier_up_threshold`, `SIZE_STEP` = 128): a code block
  of n ≥ 256 instructions is compiled after `threshold × n / 128` calls plus loop iterations
  (`OXJS_JIT_SIZE_STEP=0` restores the flat threshold). Large functions run only a few hundred
  times while a page starts are no longer compiled: ansa.it load, JIT compile time 1.9–2.4 →
  1.1–1.2 s, machine code 8.5 → 5.4 MB, load 2618 → 2514 ms; Octane regexp process CPU 2.06 →
  1.61 s with an unchanged main thread; the Octane call and arithmetic tests are unchanged.
  `GetKeyed` no longer calls `h_get_keyed_fast` after its inline paths (it could never succeed
  there); `OXJS_JIT_STATS` also reports machine code bytes.
- Interpreter feedback for the JIT: warm code (from a quarter of its tier-up threshold) records
  per instruction whether it ran, whether a `Call` pushed a bytecode frame and whether
  `GetKeyed` / `SetKeyed` hit a typed array (`JitInfo::watch` / `note` / `feedback`); the
  JIT leaves out the inline call sequence and the typed-array paths at sites that ran without
  them (`OXJS_JIT_NO_FEEDBACK=1` ignores the feedback). Machine code: regexp −17%,
  navier-stokes −17%, crypto −11%, ansa.it 5.46 → 4.10 MB; compile time ansa.it 1.94 → 1.45 s;
  steady state unchanged (float-mm.c and gaussian-blur compile identical code).
- Baseline JIT coverage: generator and async function code is compiled (compiled code leaves at
  every suspension, a resumed frame re-enters after it; `jit_push_compiled` never runs such a
  callee's frame directly), and so is code that resolves names at run time (sloppy direct `eval`,
  `with`), whose `LdaName`-style instructions go through the VM. oxjs, ms per iteration: ARES-6
  ML 2460 → 1173 (its matrix operators are built with `eval` and were 95% of its interpreted
  instructions), Basic 103 → 72 (a generator was 96%). `OXJS_INTERP_PROFILE=1` prints which code
  blocks the interpreter runs (sampled at its safepoints) with their JIT state.
- Inline caches: a property addition may shadow a writable data property of a guarded prototype
  (`ADD` sites; classes with defaults in the prototype, Octane raytrace 401 → 196 together with
  the next item); `DefineNamed` (object literals) has a site of its own (kind `DEFINE`), and
  compiled code runs `CreateObject` / `DefineNamed` without `Vm::step` (`{x: i, y: 2}`:
  139 → 73 ns).
- Calls: `Function.prototype.call` / `apply` (marked by `NativeData::special` /
  `NativeSpecial`) called by `Call` with a bytecode target push its frame directly (`apply`:
  dense Arrays and arguments objects with their original `length`); native callees skip
  `Vm::call` and the temporary roots (`Vm::call_native_rooted`): `Math.abs(i)` in a loop
  48 → 37 ns.
- `SetKeyed` on an Array creates a hole or the next element of its dense storage in place when no
  prototype has elements or is exotic (`new Array(n)` filled in order): stanford-crypto-aes
  151 → 109 ms, SunSpider crypto-aes 26 → 22 ms, access-nsieve 16 → 9 ms.
- `instanceof` remembers a function shape without an own `@@hasInstance` inheriting from
  %Function.prototype% (`Vm::has_instance_default`); `Intrinsics::extra` uses the fast hasher;
  `CreateDataPropertyOrThrow` / `DefinePropertyOrThrow` format the key only for their errors.
  earley-boyer 173 → 148 ms.
- Bytecode: an integer literal right operand is an immediate (`BinaryInt`) for any left operand;
  loops whose test is a truthy literal have none. JIT: the accumulator and VM addresses are
  loaded once per entry. float-mm.c 1.2×, gaussian-blur 171 → 146 ms.
- `OXJS_JIT_DUMP=<name>` (with `OXJS_JIT_SYNC=1`) prints a compiled function's bytecode,
  Cranelift IR (bytecode pcs as source locations) and machine code.

### Page-load script time

Real pages run mostly run-once code, so the JIT did not shorten their script time; a sampling
profile of page loads (ansa.it, microsoft.com, github.com, Wikipedia, apple.com) showed where it
went instead: parsing and bytecode compilation (a quarter of ansa.it's script time, almost all
of github.com's), garbage collection, `new RegExp`, and DOM queries that walk the document.
`cargo xtask bench loadtime` (recorded corpus, medians of 3 interleaved runs against the
previous build, together with the browser-side changes of the same round: fewer collections
between tasks and DOM indexes kept across unrelated changes) measures script time 2056 → 1532 ms
on ansa.it, 1474 → 857 ms on microsoft.com, 168 → 71 ms on github.com's home page, 118 → 55 ms
on a GitHub repository page, 196 → 133 ms on BBC News, 151 → 81 ms on ti.com, 39 → 20 ms on
MDN, 167 → 143 ms on Wikipedia and 199 → 149 ms on apple.com; on the live sites (3 runs) ansa.it
4.2 → 3.4 s and github.com 1.32 → 1.08 s. The peak memory of a page load grows by up to 15 %
(syntax trees kept for lazy compilation, cached code, fewer collections).

- Lazy compilation: scripts, modules, `eval` code and dynamic functions are compiled with stubs
  for their nested functions (`oxide_js_bytecode::LazyCode`); a body is compiled on its first
  call from the syntax tree and scope analysis kept for the program, and shared by every
  closure of that function. Functions that never run (most of a bundle during page load) are
  never compiled. `OXJS_LAZY_COMPILE=0` compiles eagerly.
- Code cache: scripts, `eval` code (per call-site context) and `Function` bodies whose source
  text is compiled a second time are cached in the agent and reused from then on (48 MB of
  source at most, of which 32 MB for scripts and modules cached on their first compilation and
  not reused yet, enough for Speedometer's ~20 subtests to find their code in the next
  iteration; `Vm::set_code_cache`, `OXJS_CODE_CACHE=0`). Iframe realms reuse the
  embedder's preludes, and code rebuilt from the same string keeps its JIT code. Code with
  tagged templates is not cached (template objects belong to their site).
- Compiler: scopes with many bindings (minified bundles declare thousands of names in one
  function) find names through a hash index instead of a linear scan, and the compiler's and
  resolver's tables use the fast hasher (compiling github.com's 2.3 MB bundle: 75 → 46 ms
  eagerly, 16 ms lazily).
- Parser: arenas are sized from the source length and each atom is allocated once.
- `RegExp`: compiled patterns are shared by every RegExp object with the same source and flags
  (up to 512 per thread; `new RegExp` in a loop or a helper compiled the same pattern again
  each time), and case-insensitive classes are closed over case from the table entries in the
  class's ranges only (a scan of the whole case table per class made such patterns slow to
  compile: 29% of microsoft.com's script time).
- `Number.prototype.toString(radix)` uses 128-bit fixed point instead of big integers when the
  value allows (`Math.random().toString(36)`), with the same digits.

### Generational garbage collector

`oxide-js-gc` is now generational, without moving cells (handles stay indices; decision D-23).
Every slot has a flag byte; cells allocated since the last collection are young, and every
survivor of a collection is promoted, so a *minor* collection marks only young cells — from the
roots, a remembered set and the few cells it must always rescan — and sweeps only the list of
young cells, leaving the old generation alone. Full collections run when the old generation has
doubled since the last one (and holds at least 256 Ki cells), when the embedder asks
(`Vm::collect_garbage`, the page's collections between tasks), or always with the generational
collector off.

Measured against the previous build (`OXJS_GC_STATS=1` for GC times). Live heavy sites (3
interleaved page loads each, medians): GC time per load 579 → 366 ms on microsoft.com (18.8 % →
12.4 % of its script time), 307 → 287 ms on ansa.it and 161 → 153 ms on github.com; the longest
pause 56 → 35 ms, 88 → 37 ms and 36 → 27 ms. Recorded corpus (`cargo xtask bench loadtime`,
medians of 3 interleaved runs): ansa.it GC 121 → 86 ms (longest pause 34 → 17 ms), script time
1501 → 1457 ms; microsoft.com unchanged at 46 ms of GC (pause 14.6 → 12.8 ms); the other pages
collect at most once and do not change. Peak memory (`cargo xtask bench memory`, ten pages in
tabs) is unchanged within noise (1287–1305 MB before, 1306–1317 MB after). oxjs
(`cargo xtask bench jitspeed --quick` / `jsspeed --quick`): geometric means within 2.5 %;
raytrace 517 → 497 ms (GC 61 → 50 ms, 5 interleaved runs), splay unchanged (its young objects
mostly survive, so it runs at the single-generation pace). The collector does the same sweeping
work as before (dropping dead objects is now most of the GC time); it saves marking the old
generation again and again, which is what heap-heavy pages pay for.

- Write barrier: `Heap::get_mut`, the only way to change a cell from safe Rust, records the first
  mutable borrow of an old cell per cycle, so every store path is covered (properties, elements,
  environments and closures, `Map`/`Set`, weak collections, promises, generators, host payloads).
  The hot store paths of the interpreter and the inline caches (named and keyed stores, property
  additions, global and environment stores) use `Heap::get_mut_storing`, which records the cell
  only when the stored value is a young object: old objects that only receive numbers, strings
  or old objects stay out of the remembered set (ai-astar: 195k remembered cells per collection
  → none).
- JIT: the inline own-property store reads the target's and the stored value's flag bytes (the
  flag array's address is part of the `JitLayout` verified at install) and leaves the rare
  stores that need the barrier to the fast helpers, which call `Vm::jit_write_barrier`; all JIT
  `unsafe` stays in `rt.rs`.
- WebAssembly tables, globals, instances and function instances change behind shared cells (from
  JS, the interpreter and compiled code): their host objects answer
  `HostPayload::rescan_always` and are rescanned by every minor collection.
- Weak collections: in a minor collection old cells count as marked, and a WeakMap/WeakSet that
  holds a young key was allocated or mutated since the last collection, so its ephemerons are
  processed as before. Young host objects with an external id (DOM wrappers) are kept by minor
  collections, which do not decide external (DOM) liveness (`GcHooks` documents the contract;
  `GcMarker::is_minor`); DOM nodes are still only reclaimed by the quiescent full collections
  between tasks.
- Pacing: a minor collection once about the live heap has been allocated (64–256 Ki cells, so
  never more garbage between collections than before); when a collection finds that more than
  three quarters of the young cells survived (a program building a large structure, such as
  splay), collections follow the single-generation collector's pace (full, after allocating
  twice the live heap) until that changes. The page's collection between tasks runs once minor
  collections promoted half as many cells as the last full collection left (previously: once
  scripts allocated half the live heap).
- Marking is cheaper in both modes: the tracer no longer copies every slot's generation and
  allocates a mark bitmap per collection, and checks a handle's generation when it reads the
  cell anyway (one random memory access less per edge). Young host objects are found from a
  candidate list kept at allocation.
- Switches: `OXJS_GC_GENERATIONAL=0` / `Vm::set_gc_generational(false)` restores the
  single-generation collector; `OXJS_GC_VERIFY=1` / `Vm::set_gc_verify` checks every minor
  collection with a full marking pass and panics if a reachable cell was freed;
  `OXJS_GC_NURSERY=<cells>` / `Vm::set_gc_nursery` fixes the nursery (small values make minor
  collections frequent, for tests); `OXJS_GC_STATS=1` prints `oxjs-gc-stats {json}` (count,
  total and longest pause of minor and full collections) when a VM is dropped, and
  `OXJS_GC_TRACE=1` one line per collection (mark and sweep times, young, remembered, freed and
  promoted cells). New API: `Vm::collect_garbage_of`, `Vm::heap_stats`, `Vm::gc_pause_stats`.

### RegExp fast paths, lazy function prototypes, faster parser

Measured against the previous build (oxjs, `cargo xtask bench jitspeed --quick`, median of 3
interleaved runs; JIT times): `string-unpack-code` 120 → 43 ms (2.8×), JetStream `regexp`
362 → 169 ms (2.1×), `date-format-tofte` 40 → 28 ms, `string-tagcloud` 46 → 37 ms, our `regex`
microbenchmark 44 → 17 ms and `closures` 140 → 101 ms; `cargo xtask bench jsspeed --quick`
geometric means in oxjs: microbenchmarks 47.4 → 40.3 ms, SunSpider 25.1 → 23.7 ms, JetStream
subset 111.8 → 106.2 ms. Front end on eight large real bundles (2.4 MB to 0.47 MB; the new
`parsebench` example of `oxide-js-bytecode`, best of 15): parsing 73 → 89 MB/s, parsing plus
scope analysis 56 → 67 MB/s, plus top-level compilation 51 → 60 MB/s. Page loads
(`cargo xtask bench loadtime`, recorded corpus, medians of 3 interleaved runs) spend less time
in scripts: ansa.it 1777 → 1557 ms, microsoft.com 907 → 838 ms, apple.com 163 → 147 ms,
Wikipedia 139 → 128 ms, BBC News 121 → 112 ms, github.com 58 → 50 ms and its home page
70 → 58 ms.

- RegExp fast paths: `RegExp.prototype.test`, `[Symbol.replace]` (so `String.prototype.replace`
  / `replaceAll`), `[Symbol.match]` (`match`), `[Symbol.search]` (`search`) and `[Symbol.split]`
  (`split`) run the matcher directly when the RegExp is unmodified: no match arrays, no lookups
  of `exec`, `flags` (and the eight flag getters), `constructor` and `@@species`, no splitter
  object; replacement templates are expanded from the capture spans, a replacer function gets
  the captures directly, `split` scans forward instead of retrying a sticky match at every
  position. "Unmodified" is checked cheaply at the start of each call: the object is a RegExp
  whose only own property is the `lastIndex` it was created with, its prototype is the realm's
  %RegExp.prototype%, which still holds the original built-ins (a new per-realm property guard,
  `oxide_js_vm::guard`, compares the slots of the watched keys under a cached shape; no write
  barrier). Every effect stays exactly as specified (`lastIndex` updates, the legacy static
  properties after the last successful match, the order of conversions that may run user
  code); anything else takes the generic path.
- `RegExp.prototype.exec` builds its result array with a precomputed shape, and the legacy
  static properties (`RegExp.$1` …) store capture positions and slice the strings when read.
- Lazy `prototype` objects: ordinary and generator functions are created without their
  `prototype` object, under a distinct shape with only `length` and `name`; the property is
  created with its specified value the first time anything could observe it (a lookup of
  `prototype` on the function or through a prototype chain, `[[OwnPropertyKeys]]`, adding,
  redefining or deleting any own property, `new`). Key order stays `length`, `name`,
  `prototype`. Creating a function expression is 1.9× faster (1M closures: 410 → 220 ms), the
  module pattern 15% faster.
- Parser: lists (arguments, statements, declarators, array and object literals, sequences,
  parenthesized expressions) are built on reusable stacks and moved out with one exact-size
  allocation; the node arenas are sized for minified bundles and shrunk after parsing; name sets
  hold up to eight names inline and hash with FxHash; a direct-mapped cache maps short ASCII
  identifiers and string literals to their atoms without widening them to UTF-16 or probing
  the interner; string literals without escapes take a fast path.
- `date-format-xparb` (JIT 0.97× of the interpreter) was profiled: dynamic name lookups in its
  `eval`-created functions take about 3% of its time, so it was left as is.

### Baseline JIT (on by default)

The Cranelift baseline JIT (decision D-07) in the new crate `oxide-js-jit`, the default
`oxide-js` feature `jit`. It is on unless turned off with `RuntimeBuilder::jit(false)`,
`Runtime::set_jit` or `OXJS_JIT=0` (`OXJS_JIT_THRESHOLD` sets the tier-up threshold; oxjs:
`--jit`, `--no-jit`, `--jit-threshold <n>`; `cargo xtask test262 [--jit | --no-jit]
[--jit-threshold 0]`; `cargo xtask bench jitspeed` compares the interpreter with the JIT).
Hosts other than x86-64 and AArch64, and processes that may not create executable memory,
interpret.

`cargo xtask bench jitspeed` (median of 3 interleaved runs, geometric means, interpreter vs JIT):
SunSpider 1.37×, JetStream subset 1.34× (phase 2: 1.31×), our microbenchmarks 1.20×; for example
property access 2.0×, calls 1.6×, richards 1.6×, delta-blue 1.4×, crypto 1.9×, float-mm 2.3×.
The tests that were slower than the interpreter: `FlightPlanner` 0.96× → 1.14×, `regexp`
0.97× → 1.00×, `date-format-xparb` 0.94× → 0.97× and `string-unpack-code` 0.98× (both within
the 1 ms timer resolution; longer runs measure them about 2% slower: their hot code is
`eval`-created and recompiled every iteration). Page loads (`cargo xtask bench loadtime`, 12
recorded pages, JIT on vs `OXJS_JIT=0`): script time unchanged within noise (ansa 2035 vs 2048 ms,
microsoft 1224 vs 1227 ms); compiling on the page's thread instead (`OXJS_JIT_SYNC=1`) would
add 76 ms of script time to the Wikipedia article.

- Background compilation: a hot code block is copied into a `Send` snapshot (instructions,
  handlers, constant kinds, inline-cache addresses and the kind each site cached) and translated
  and compiled on worker threads shared by every runtime of the process (one per four cores, at
  most two); the interpreter keeps running the code until the machine code is installed (the VM
  asks with the new `JitBackend::ready`). The JavaScript thread no longer pays for compilation
  (about 25 µs per bytecode instruction, more than half of it in register allocation). Threshold
  0 and `OXJS_JIT_SYNC=1` compile synchronously (tests, test262 at threshold 0).
- Calls from compiled code to functions that are not compiled (not hot yet, or not compilable,
  such as code in the scope of a sloppy direct `eval`), and compiled callees that drop to the
  interpreter, run in a nested interpreter loop: the caller stays in compiled code instead of
  leaving it and re-entering it after the call (when the native stack allows; deep recursion
  still goes through the interpreter's own loop).
- Property sites are compiled from what their inline caches recorded while interpreted: the
  inline own-property path only for own data properties, the fast helper unless the site
  resolves to an accessor or a missing property (DOM accessors go straight to the VM), which
  makes code smaller and faster to compile.
- The code generator is created on the first compilation (most runtimes never compile), and a
  once-per-process probe compiles and runs a tiny function first: where the operating system
  forbids generated code (Windows arbitrary code guard, a macOS hardened runtime without the
  JIT entitlement, SELinux `execmem`), the engine interprets.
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
  block, and returns to the caller's compiled code; uncompiled callees run in a nested
  interpreter loop (see above); native stack use past 512 KiB and exceptions leave compiled code
  and the interpreter re-enters it afterwards.
- Step accounting: compiled code charges the step budget for every instruction it runs (once
  per straight-line run, counting the instruction pairs the interpreter fuses as one), and one
  budget is shared by all compiled activations, so step limits stop compiled code about where
  they stop the interpreter (test262 results no longer depend on the JIT). Safepoints (GC,
  interrupts, the step limit) at loop back-edges and calls.
- Compiled calls and returns: a `Call` between compiled functions no longer goes through the
  VM. Each call site keeps a template of the callee's frame record (taken from a frame the VM
  pushed for it); compiled code checks that the callee has the template's code and realm, that
  `this` binds without conversion, the step budget, the native stack and the room in the frame
  and value stacks, then pushes the frame from the template, copies the arguments
  (reference-counted ones through a helper), calls the callee's machine code directly and pops
  the frame when it returns. `Return` no longer leaves compiled code (it reports
  `oxide_js_vm::jit::RETURN_BIT`). Frames are complete `ActiveFrame` records, so stack traces,
  `Error.captureStackTrace`, `arguments`, sloppy `f.caller` / `f.arguments`, exceptions,
  interrupts, the frame limit (RangeError) and the GC behave as before; other calls (natives,
  bound functions, proxies, `new`, getters, uncompiled callees) take a leaner VM path with a
  per-site entry cache. Per call (oxjs microbenchmark, plain function / method): 51 → 26 ns /
  58 → 35 ns.
- Inline caches in machine code: prototype data properties (method loads; receiver shape and
  each prototype level's object and shape), global variables (lexical bindings with TDZ and
  `const` checks, the global object's shaped slots and dictionary entries, guarded by the
  site's realm, the lexical binding count and the shape or dictionary epoch; a dictionary's
  epoch now also changes when an entry is removed or changes attributes), closure variables
  (`LdaEnv` / `StaEnv`: the environment chain walked by depth), dense elements (bounds and
  holes; stores into existing elements of extensible Arrays) and fixed-length typed arrays of
  the integer, `Uint8Clamped`, `Float32` and `Float64` kinds (the view inside a non-detached
  buffer; stores convert like the VM). Stores check the GC write barrier inline. The layouts
  are described by the VM (`JitFrameLayout`, `JitIcLayout`; `EnvKind` and `TypedKind` are now
  `repr(u8)`) and checked when the JIT is installed.
  Together (oxjs, interpreter / previous JIT / new JIT, min of 2 interleaved runs of the
  median iteration): richards 296 / 185 / 150 ms, delta-blue 249 / 177 / 133 ms,
  navier-stokes 129 / 83 / 61 ms, gaussian-blur 701 / 282 / 168 ms, mandreel 4.5 / 3.1 /
  2.3 s, float-mm.c 60 / 26 / 19 s, octane-zlib 23 / 13.4 / 9.2 s, microbenchmark `calls`
  108 / 68 / 41 ms. On richards, compiled code is now 86% of the main thread's time, with
  about 9% left in the VM's call path (sites whose callee changes) and 3% in property helpers
  (previously 39% / 34% / 21%).
- x86-64 and AArch64; other targets keep interpreting. The JIT is the only engine code with
  `unsafe`, all of it in one module of `oxide-js-jit`; the VM reaches it through the safe
  `oxide_js_vm::jit::JitBackend` trait.

### WebAssembly

The new crate `oxide-js-wasm` (default `oxide-js` feature `wasm`) adds the `WebAssembly` global
to every realm: `Module`, `Instance`, `Memory`, `Table`, `Global`, `CompileError`, `LinkError`,
`RuntimeError`, `validate`, `compile`, `instantiate` (`compileStreaming` /
`instantiateStreaming` come with the browser's `Response`).

- Decoder and validator (spec-exact, safe Rust): the MVP plus multi-value, sign-extension
  operators, non-trapping float-to-int conversions, bulk memory, reference types, multiple
  memories, extended constant expressions and fixed-width SIMD (`v128`); mutable globals are
  importable and exportable, `i64` maps to `BigInt`. Not supported: threads and shared memories,
  exception handling, tail calls, typed function references and GC types, 64-bit memories,
  relaxed SIMD.
- Interpreter: validation compiles each function to slot-based code (operand stack positions are
  fixed frame slots, `local.get` is folded into its consumer, results go to locals directly); one
  activation runs nested WebAssembly calls without native recursion. Always available, including
  where executable memory is forbidden.
- Compiled tier (with `jit`, on while the JIT is on; `OXJS_WASM_JIT=0` keeps WebAssembly
  interpreted): `oxide-js-jit` translates the same code to Cranelift IR when a module is created,
  in parallel on scoped threads; functions using references, `v128` or other memories than the
  first stay interpreted and the tiers call each other freely. Explicit bounds checks against
  the memory length, fuel at loop back-edges and function entries (interrupts and the step
  budget stop runaway loops), a native-stack check per call (`RangeError`). The new unsafe code
  is confined to one private module (`oxide_js_jit::wasm::rt`).
- Lazy and background compilation (`oxide_js_jit::wasm::lazy`; `OXJS_WASM_LAZY=0` restores
  compiling every function when the module is created): creating a module validates it and
  compiles nothing. A process-wide pool of at most four below-normal-priority threads
  (`OXJS_WASM_JIT_THREADS`) compiles functions largest first; a function called before that is
  compiled on the VM thread (with a loop: at its first call; without: after four interpreted
  calls, the pool being asked for it first), small ones as baseline code (no optimization,
  single-pass register allocation; `OXJS_WASM_BASELINE=0` turns it off) that the pool's optimized
  code replaces. Code is installed on the VM thread only, in batches; entries not installed yet
  are per-type thunks that compile on demand. `ModuleRt::module` and `ModuleRt::code` are now
  `Arc`s (shared with the pool). `OXJS_WASM_JIT_STATS=1` prints compile and install statistics.
- `Memory.prototype.buffer` is a real `ArrayBuffer` holding the linear memory (scripts cannot
  detach it; growing moves the bytes to a new buffer and detaches the old one). Traps become
  `WebAssembly.RuntimeError`s, call stack exhaustion a `RangeError`. References held by running
  WebAssembly code are rooted precisely when it calls out to JS (reference maps per call site).
- `Runtime::set_wasm_compiled` selects the tier; `oxide_js::raw::wasm` exposes the engine.
- Tests: `cargo xtask wasm-spec` runs the WebAssembly specification test suite (Wasm 3.0
  `.wast` scripts, pinned) with both tiers: 60,632 of 64,011 commands pass with each tier
  (94.7%; the failures are the unsupported proposals above). WPT `wasm/jsapi`, `wasm/webapi`
  and `wasm/serialization/module` run in `cargo xtask wpt`. A decoder/validator fuzz target
  (`wasm_validate`).
- Benchmarks: `cargo xtask bench jitspeed` and `jsspeed` include our own WebAssembly kernels
  (`xtask/src/bench/wasm/*.wat`; oxjs, median of 3 interleaved runs): the compiled tier runs
  them 11.4× faster than the interpreter (geometric mean; fib 22×, sieve 16×, matmul 24×,
  crc32 13.5×, mandelbrot 16×; calls into JS 1.2×); `jsspeed`: geometric mean 6.2 ms in oxjs, 5.9 ms in the web view,
  2.3 ms in Chrome (2.5–2.7×; matmul is faster than Chrome), with matching checksums.

### Changed (internal crates, unstable API)

- `Value` is `#[repr(u8)]` with explicit tags (layout documented in `oxide_js_vm::value::layout`,
  shared with the JIT); `CodeBlock::jit` holds the JIT's hotness counter and state; `Vm::set_jit`,
  `Vm::jit_exec` and the other `jit_*` entry points form the VM side of the JIT interface.
- `JitBackend::ready` (default: always ready) lets a backend compile in the background;
  `oxide_js_jit::Jit::set_background` and `JitStats::ready` are new.
- Inline caches: a site whose head is an own data property keeps up to three more own-data
  resolutions for other shapes (`ic::install`, `ic::pic_find`), checked by the interpreter and by
  compiled code before the megamorphic cache.
- `oxide_js_gc::Heap` slots and `oxide_js_vm` `Cell`, `ObjectKind` (tags in
  `object::kind_tags`), `shape::Slot`, `shape::Elements` and the named-property storage have
  defined (`repr`) layouts; `Heap::raw_layout` / `raw_base` and `Vm::jit_layout` describe them.
- The prototype is part of the shape (`docs/design-jsir.md` §15): `JsObject::proto` is private
  to the VM crate; read it with `JsObject::proto()` and change it with `Vm::set_proto_raw` (no
  checks) or `Vm::ordinary_set_prototype_of`, which move the object to the shape for its new
  prototype. `Shapes::layout`, `Shapes::proto`, `Shapes::with_proto` and
  `PropertyMap::push_shaped_layout` are new. Inline caches and compiled code no longer compare
  prototypes along a chain (each level's shape implies the next level), and the megamorphic
  caches are keyed by shape alone. `OXJS_GC_STATS` prints an `oxjs-shapes` line (shapes,
  prototype shapes, emptied ones, bytes).
- `Vm::trim_memory` and `Runtime::trim_memory` take `keep_code`: a full trim with it drops only
  the code cache's entries not reused for a trim interval instead of emptying it (the browser
  empties it only for hidden pages; its trim 10 s after a load emptied it in the middle of
  Speedometer's second iteration).
- `Vm::set_html_dda` gives an object `[[IsHTMLDDA]]` (use it instead of setting
  `JsObject::html_dda`: compiled code relies on the VM knowing whether such objects exist).
- `GetPrototypeFromConstructor` reads a closure's `prototype` slot directly while the closure
  keeps its creation shape (faster `new` in the interpreter and the JIT).
- Realms can be released: after `Vm::detach_realm(id)` a realm's global object, intrinsics and
  modules are no longer roots of full collections; the realm stays alive while any reachable cell
  refers to it (cells that store a realm id report it while they are marked: closures, built-ins,
  global environments, suspended frames, module namespaces; also running frames and objects
  inheriting from its prototypes; `oxide_js_gc::Tracer::refer`) and is freed by the first full
  collection that finds none (`Vm::is_realm_alive`, `Vm::live_realm_count`). Browsers
  use it for the windows of frames that navigated away.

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
- Lazy compilation: `oxide_js_bytecode::compile_script_lazy`, `compile_eval_lazy`,
  `compile_function_body_lazy` and `compile_module_lazy` take the `Program` by value;
  `CodeBlock::lazy` marks a stub (no instructions, `JitInfo::FAILED`) and holds its
  `LazyCode`. The VM compiles stubs where it pushes a function's frame
  (`Vm::compile_lazy`). The eager `compile_*` functions are unchanged.
- `scope::Resolution` uses the fast hasher for its maps; `Scope::find` uses an index for scopes
  with more than 12 bindings (bindings are only added through the resolver).
- `oxide_js_parser::atom::Interner` stores each string once as `Rc<[u16]>`, so `Program` is no
  longer `Send`.
- `Vm::set_code_cache`, `Vm::code_cache_hits`, `Vm::heap_allocated_since_gc` and
  `Vm::heap_collections` are new.
