# oxide-js-wasm

WebAssembly for oxide-js: binary decoder, validator, interpreter and the
`WebAssembly` JavaScript API.

This crate is an internal building block of [`oxide-js`](https://crates.io/crates/oxide-js),
an embeddable JavaScript engine written in safe Rust. Its API is **unstable**
and follows the needs of the engine; applications should depend on `oxide-js`
with its `wasm` feature instead (a default feature).

- **Decoder and validator** (spec-exact, `#![forbid(unsafe_code)]`): the
  binary format and validation of the core specification, MVP plus
  multi-value, sign-extension operators, non-trapping float-to-int
  conversions, bulk memory operations, reference types, multiple memories and
  extended constant expressions.
- **Interpreter**: validation compiles each function body to a flat,
  slot-based internal code (stack positions become fixed frame slots,
  `local.get` is folded into its consumer, results are written to locals
  directly); the interpreter runs it without native recursion and is always
  available (also where executable memory is forbidden).
- **Compiled tier**: a hook (`Backend`) implemented by `oxide-js-jit`, which
  translates the same internal code to Cranelift IR. Functions it does not
  support (references, `v128`, multiple memories) stay interpreted; calls
  cross between the tiers freely.
- **JS API**: `WebAssembly.Module`, `Instance`, `Memory`, `Table`, `Global`,
  `CompileError`, `LinkError`, `RuntimeError`, `validate`, `compile`,
  `instantiate`; `i64` ⇄ `BigInt`; `Memory.prototype.buffer` is a real
  `ArrayBuffer` holding the linear memory (detached when the memory grows).

Not supported yet: SIMD (`v128` instructions; the type itself is accepted),
threads and shared memories, exception handling, tail calls, typed function
references, garbage collection types, 64-bit memories.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
