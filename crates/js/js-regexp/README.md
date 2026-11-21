# oxide-js-regexp

ECMAScript regular expression compiler and matcher.

This crate is an internal building block of [`oxide-js`](https://crates.io/crates/oxide-js),
an embeddable JavaScript engine written in safe Rust. Its API is **unstable**
and follows the needs of the engine; applications should depend on `oxide-js`
instead.

Implements the ECMAScript `RegExp` grammar and semantics: all flags
(`dgimsuyv`), named groups, lookbehind, Unicode property escapes, `v`-mode
set operations and case folding, with a backtracking matcher that has a step
budget.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
