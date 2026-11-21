# oxide-js-capi

A C API for [`oxide-js`](https://crates.io/crates/oxide-js), an embeddable
JavaScript engine written in safe Rust.

The library builds as a shared library (`cdylib`) and a static library
(`staticlib`); the hand-written header is [`include/oxide_js.h`](include/oxide_js.h).

```c
#include "oxide_js.h"

OxjsRuntime *rt = oxjs_runtime_new();
char *out = NULL;
const char *src = "[1, 2, 3].map(x => x * 2).join()";
if (oxjs_eval(rt, src, strlen(src), &out) == OXJS_OK) {
    printf("%s\n", out); /* 2,4,6 */
}
oxjs_string_free(out);
oxjs_runtime_free(rt);
```

* Opaque handles: `OxjsRuntime` (one engine instance, single-threaded) and
  `OxjsInterrupt` (thread-safe stop flag).
* `oxjs_eval` / `oxjs_eval_json` return the completion value as text
  (`String(value)` or JSON) or the error message.
* `oxjs_register_function` exposes a C callback to scripts; arguments and
  results cross as JSON text.
* Limits: `oxjs_set_step_limit`, `oxjs_set_heap_limit`,
  `oxjs_set_stack_limit`, `oxjs_interrupt`.

Build with `cargo build --release -p oxide-js-capi` and link against
`target/release/oxide_js_capi.dll.lib` + `oxide_js_capi.dll` (Windows),
`liboxide_js_capi.so` (Linux) or `liboxide_js_capi.dylib` (macOS). A complete
example is [`examples/hello.c`](examples/hello.c); the crate's tests compile
and run it when a C compiler is available. The Cargo features `intl` and
`temporal` (default) are forwarded to `oxide-js`.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
