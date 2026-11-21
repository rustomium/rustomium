# oxide-js-bytecode

Scope analysis and register-based bytecode compiler.

This crate is an internal building block of [`oxide-js`](https://crates.io/crates/oxide-js),
an embeddable JavaScript engine written in safe Rust. Its API is **unstable**
and follows the needs of the engine; applications should depend on `oxide-js`
instead.

Resolves bindings (lexical scopes, closures, `with`/`eval` dynamic scopes,
module imports) and compiles the AST from `oxide-js-parser` into compact
register/accumulator bytecode executed by `oxide-js-vm`.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
