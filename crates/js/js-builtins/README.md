# oxide-js-builtins

ECMAScript standard library built-ins.

This crate is an internal building block of [`oxide-js`](https://crates.io/crates/oxide-js),
an embeddable JavaScript engine written in safe Rust. Its API is **unstable**
and follows the needs of the engine; applications should depend on `oxide-js`
instead.

Every ECMAScript built-in object (Object, Array, String, RegExp, Date, Map,
Set, typed arrays, Promise, Proxy, Reflect, iterator helpers, …), plus
optional ECMA-402 `Intl` and `Temporal`.

## Cargo features

| Feature | Default | Contents |
|---|---|---|
| `intl` | yes | ECMA-402 `Intl` and locale-aware `toLocaleString`, `localeCompare`, `toLocaleUpperCase` (ICU4X compiled data; most of the binary size) |
| `temporal` | yes | The `Temporal` global (via `temporal_rs`) |

Without `intl`, `Intl` is absent and the `toLocale*` methods fall back to
their locale-independent forms. Named time zones for `Date` need the time
zone database that comes with either feature; without both, the local time
zone is UTC or an offset zone.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
