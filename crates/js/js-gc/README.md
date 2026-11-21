# oxide-js-gc

Precise tracing garbage collector.

This crate is an internal building block of [`oxide-js`](https://crates.io/crates/oxide-js),
an embeddable JavaScript engine written in safe Rust. Its API is **unstable**
and follows the needs of the engine; applications should depend on `oxide-js`
instead.

A mark-and-sweep heap of typed cells addressed by generational `Handle`s
(stale handles are detected, never dangling), with a tracing API, root
stacks, persistent roots and support for external (embedder-owned) edges.
It contains no `unsafe` code.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
