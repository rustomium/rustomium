# oxide-js-jit

Cranelift baseline JIT for oxide-js (decision D-07).

This crate is an internal building block of [`oxide-js`](https://crates.io/crates/oxide-js),
an embeddable JavaScript engine written in safe Rust. Its API is **unstable**
and follows the needs of the engine; applications should depend on `oxide-js`
with its `jit` feature instead (a default feature, on at run time unless
`RuntimeBuilder::jit(false)` or `OXJS_JIT=0` turn it off).

It implements the VM's `JitBackend` hook (`oxide_js_vm::jit`): hot code blocks
are translated one bytecode instruction at a time to Cranelift IR, keeping the
interpreter's frame layout (registers in the VM's value stack, the accumulator
in the VM), so compiled code can hand back to the interpreter at any
instruction. Number arithmetic, comparisons and equality, int32 bitwise
operators, `typeof`, truthiness, register moves, constants and jumps run
inline; monomorphic own-property reads and writes are checked and done in
place in the GC heap (through a layout the VM describes and this crate
verifies at start-up); prototype properties, polymorphic sites, Array `length`
and dense elements go through small helpers that read the heap directly; the
rest calls back into the VM for that one instruction. Calls (including `new`,
getters and setters) between compiled functions run directly, nested on the
native stack, and calls to functions that are not compiled run in a nested
interpreter loop; compiled code charges the step budget for every instruction
it runs, like the interpreter.

Hot code blocks are translated and compiled on worker threads shared by the
process (the interpreter keeps running the code until its machine code is
installed), so compilation does not stall the thread running JavaScript.
A once-per-process probe checks that generated code can run (some sandboxes
and code-signing policies forbid executable memory); if not, the engine
interprets.

This is the only crate of the engine with `unsafe` code, all of it in one
private module (`rt`). Supported targets: x86-64 and AArch64; elsewhere the
engine keeps interpreting.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
