# WebIDL sources

These `.webidl` files are the IDL fragments of the web standards that the
DOM bindings are generated from (`crates/engine/bindings/build.rs`, using
`rustomium-webidl-codegen`). They are unmodified copies of the files that
[webref](https://github.com/w3c/webref) extracts from the specifications
(as vendored in web-platform-tests `interfaces/`):

| File | Specification | Copyright / license |
|---|---|---|
| `dom.webidl` | [DOM Standard](https://dom.spec.whatwg.org/) | WHATWG (Apple, Google, Mozilla, Microsoft), [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/) |
| `html.webidl` | [HTML Standard](https://html.spec.whatwg.org/) | WHATWG (Apple, Google, Mozilla, Microsoft), [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/) |
| `console.webidl` | [Console Standard](https://console.spec.whatwg.org/) | WHATWG, [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/) |
| `webidl.webidl` | [Web IDL Standard](https://webidl.spec.whatwg.org/) | WHATWG, [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/) |
| `uievents.webidl` | [UI Events](https://w3c.github.io/uievents/) | W3C, [W3C Software and Document License](https://www.w3.org/copyright/software-license-2023/) |
| `pointerevents.webidl` | [Pointer Events](https://w3c.github.io/pointerevents/) (also `MouseEvent`, `WheelEvent`) | W3C, [W3C Software and Document License](https://www.w3.org/copyright/software-license-2023/) |
| `pointerlock.webidl` | [Pointer Lock 2.0](https://w3c.github.io/pointerlock/) | W3C, [W3C Software and Document License](https://www.w3.org/copyright/software-license-2023/) |
| `selection-api.webidl` | [Selection API](https://w3c.github.io/selection-api/) | W3C, [W3C Software and Document License](https://www.w3.org/copyright/software-license-2023/) |
| `hr-time.webidl` | [High Resolution Time](https://w3c.github.io/hr-time/) | W3C, [W3C Software and Document License](https://www.w3.org/copyright/software-license-2023/) |

Only the interfaces listed in `crates/engine/bindings/build.rs` are exposed
to scripts; the rest of each file is parsed (and type-checked) but not
installed.
