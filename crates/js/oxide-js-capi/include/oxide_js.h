/*
 * oxide_js.h - C API of the oxide-js JavaScript engine.
 *
 * Link against the `oxide_js_capi` library (cdylib: oxide_js_capi.dll /
 * liboxide_js_capi.so / liboxide_js_capi.dylib, or the static library).
 *
 * Conventions
 * - All strings are UTF-8. Strings passed in are not retained.
 * - Strings returned by the library (`char **out`) are owned by the caller
 *   and must be released with oxjs_string_free(). Strings returned by a
 *   native callback must be allocated with oxjs_string_new().
 * - Functions returning `int` return OXJS_OK (0) on success.
 * - A runtime is single-threaded: create, use and free it on one thread.
 *   Only oxjs_interrupt() may be called from another thread.
 * - Licensed under MIT OR Apache-2.0.
 */
#ifndef OXIDE_JS_H
#define OXIDE_JS_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Result codes. */
#define OXJS_OK 0
/* A JavaScript exception or syntax error; the message is in `*out`. */
#define OXJS_ERROR 1
/* Execution was stopped by a limit or oxjs_interrupt(). */
#define OXJS_HALTED 2
/* Invalid argument (NULL pointer, invalid UTF-8, ...). */
#define OXJS_INVALID 3

/* An engine instance (opaque). */
typedef struct OxjsRuntime OxjsRuntime;

/* A thread-safe handle that stops a runtime's execution (opaque). */
typedef struct OxjsInterrupt OxjsInterrupt;

/*
 * A native function. `args_json` is a JSON array of the call's arguments
 * (values that JSON cannot represent become null). Return OXJS_OK and set
 * `*result_json` to a JSON text (or leave it NULL for `undefined`), or
 * return OXJS_ERROR and set `*result_json` to an error message (thrown as
 * a JavaScript Error). Allocate `*result_json` with oxjs_string_new().
 */
typedef int (*oxjs_native_fn)(void *user_data, const char *args_json, char **result_json);

/* Library version, e.g. "0.1.0-alpha.1" (static string, do not free). */
const char *oxjs_version(void);

/* Creates a runtime with the ECMAScript built-ins (no I/O, no `print`). */
OxjsRuntime *oxjs_runtime_new(void);

/* Frees a runtime (NULL is ignored). */
void oxjs_runtime_free(OxjsRuntime *rt);

/*
 * Evaluates a classic script (`len` bytes of UTF-8) and runs pending
 * promise jobs. On OXJS_OK, `*out` (if `out` is not NULL) receives the
 * completion value converted with String(value); on OXJS_ERROR /
 * OXJS_HALTED it receives the error message.
 */
int oxjs_eval(OxjsRuntime *rt, const char *source, size_t len, char **out);

/*
 * Evaluates a script and converts the completion value with
 * JSON.stringify (`*out` is "undefined" when the value has no JSON form).
 */
int oxjs_eval_json(OxjsRuntime *rt, const char *source, size_t len, char **out);

/*
 * Defines a global function `name` that calls `fn(user_data, ...)`.
 * `user_data` must stay valid as long as the runtime exists.
 */
int oxjs_register_function(OxjsRuntime *rt, const char *name, oxjs_native_fn fn, void *user_data);

/* Interpreter step budget for the following execution (0 = unlimited). */
void oxjs_set_step_limit(OxjsRuntime *rt, uint64_t steps);

/* Maximum number of live heap cells (0 = unlimited). */
void oxjs_set_heap_limit(OxjsRuntime *rt, size_t cells);

/* Native stack budget in bytes (keep well below the thread's stack size). */
void oxjs_set_stack_limit(OxjsRuntime *rt, size_t bytes);

/* Runs a garbage collection. */
void oxjs_collect_garbage(OxjsRuntime *rt);

/* An interrupt handle for `rt`; free it with oxjs_interrupt_free(). */
OxjsInterrupt *oxjs_interrupt_handle(const OxjsRuntime *rt);

/*
 * Requests that execution stop (from any thread); evaluation returns
 * OXJS_HALTED. oxjs_interrupt_reset() re-arms the runtime.
 */
void oxjs_interrupt(const OxjsInterrupt *handle);
void oxjs_interrupt_reset(const OxjsInterrupt *handle);
void oxjs_interrupt_free(OxjsInterrupt *handle);

/* Copies a NUL-terminated string into memory owned by the library. */
char *oxjs_string_new(const char *s);

/* Frees a string returned by the library (NULL is ignored). */
void oxjs_string_free(char *s);

#ifdef __cplusplus
}
#endif

#endif /* OXIDE_JS_H */
