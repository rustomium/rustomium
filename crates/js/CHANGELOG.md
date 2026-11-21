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
