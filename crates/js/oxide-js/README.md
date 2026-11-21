# oxide-js

An embeddable JavaScript engine written in safe Rust (`#![forbid(unsafe_code)]`):
an ECMAScript 2025+ parser with all early errors, a bytecode compiler, an
interpreter with inline caches, a precise garbage collector, the complete
standard library with optional ECMA-402 `Intl` and `Temporal`, and ES modules.
It is developed as part of the rustOmium browser and passes the vast majority
of test262.

> **Status:** `0.1.0-alpha`. The embedding API documented on docs.rs is the
> supported surface; it may still change before 1.0. The engine internals
> (`oxide_js::raw`) carry no stability guarantee.

## Quick start

```toml
[dependencies]
oxide-js = "0.1.0-alpha.1"
```

```rust
use oxide_js::{JsError, Runtime};

fn main() -> Result<(), JsError> {
    let mut rt = Runtime::new();

    // Expose a Rust function to JavaScript.
    rt.register_function("greet", |cx| {
        let name: String = cx.arg(0)?;
        Ok(format!("Hello, {name}!"))
    })?;

    // Run JavaScript and convert the result.
    let message: String = rt.eval_as("greet('world')")?;
    println!("{message}");

    // JavaScript exceptions are Rust errors.
    let err = rt.eval("null.x").unwrap_err();
    println!("{}: {}", err.name(), err.message());
    Ok(())
}
```

## Features of the API

* **Values and conversions**: `Value` (undefined, null, boolean, number,
  BigInt, string, symbol, object), `From`/`TryFrom` for Rust primitives and
  strings, `FromJs`/`IntoJs` for `Vec<T>`, `Option<T>` and handles, optional
  `serde_json` conversions.
* **Objects**: `Object` (get/set/delete/has/keys/define property/prototype),
  `Array`, `Function` (call/construct), `Promise`.
* **Native functions** from Rust closures, with argument conversion and
  error propagation in both directions (`JsError`).
* **Host classes**: expose a Rust struct as a JavaScript class with a
  constructor, methods, getters/setters and static methods (`Class<T>`);
  JavaScript subclasses work.
* **Promises**: create and settle promises from Rust, drive the job queue
  (`run_jobs`, `await_promise`).
* **Modules**: a host-provided `ModuleLoader` (`FsLoader`, sandboxed
  `FsLoader`, `MemoryLoader`, or your own).
* **Rooting**: object handles are reference-counted GC roots — store them
  anywhere, no lifetimes.
* **Sandboxing**: no I/O unless the host adds it; step budget, heap limit,
  native stack budget and a thread-safe interrupt flag.

See the crate documentation for the embedding guide (rooting rules,
threading model, sandboxing) and the [examples](examples/):

| Example | Shows |
|---|---|
| [`hello.rs`](examples/hello.rs) | The minimal embedding (under 40 lines) |
| [`native_functions.rs`](examples/native_functions.rs) | Arguments, optional arguments, arrays, callbacks, errors, shared state |
| [`host_class.rs`](examples/host_class.rs) | A Rust struct as a JavaScript class |
| [`modules.rs`](examples/modules.rs) | In-memory, custom and sandboxed file-system module loaders |
| [`sandboxed_eval.rs`](examples/sandboxed_eval.rs) | Running untrusted code with limits and a watchdog |

```sh
cargo run -p oxide-js --example hello
```

## Cargo features

| Feature | Default | Contents |
|---|---|---|
| `intl` | yes | ECMA-402 `Intl` and locale-aware `toLocaleString` / `localeCompare` / `toLocaleUpperCase` (ICU4X compiled data) |
| `temporal` | yes | The `Temporal` global (via `temporal_rs`, including the IANA time zone database) |
| `serde_json` | no | `Value::from_json` / `Value::to_json` |

Without `intl`, `Intl` is absent and the `toLocale*` methods use their
locale-independent forms. Without both `intl` and `temporal` there is no time
zone database: `Date` uses UTC or an offset zone set with
`oxide_js::set_default_time_zone`.

Release size of the `hello` example (Windows x64, MSVC, `lto = "thin"`,
`codegen-units = 1`; debug info in a separate `.pdb`):

| Features | Binary size |
|---|---|
| default (`intl`, `temporal`) | 19.3 MB |
| `intl` only | 18.6 MB |
| `temporal` only | 4.7 MB |
| none (`--no-default-features`) | 3.6 MB |

## Threading

A `Runtime` and its values are `!Send`/`!Sync`; use one runtime per thread.
The interrupt handle (`Arc<AtomicBool>`) can be set from any thread.

## C API

[`oxide-js-capi`](../oxide-js-capi) wraps this crate in a C API with a
hand-written header.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
