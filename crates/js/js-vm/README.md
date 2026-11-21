# oxide-js-vm

Interpreter, object model, shapes and inline caches.

This crate is an internal building block of [`oxide-js`](https://crates.io/crates/oxide-js),
an embeddable JavaScript engine written in safe Rust. Its API is **unstable**
and follows the needs of the engine; applications should depend on `oxide-js`
instead.

The core of the engine: values, objects with hidden classes (shapes), all
exotic objects, property inline caches, generators/async functions, the
promise job queue, modules, and GC integration (precise rooting, host objects
and embedder GC hooks).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
