# oxide-js-parser

ECMAScript lexer, parser, AST and early errors.

This crate is an internal building block of [`oxide-js`](https://crates.io/crates/oxide-js),
an embeddable JavaScript engine written in safe Rust. Its API is **unstable**
and follows the needs of the engine; applications should depend on `oxide-js`
instead.

The parser covers the full ECMAScript 2025 grammar plus finished proposals,
reports every early error (static semantics) with source positions, and
produces the AST consumed by `oxide-js-bytecode`.

```rust
let program = oxide_js_parser::parse_script("let x = 1 + 2;").unwrap();
assert!(oxide_js_parser::parse_module("export let let = 1;").is_err());
```

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
