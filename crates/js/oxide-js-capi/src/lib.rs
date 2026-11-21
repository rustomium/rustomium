//! C API for the [`oxide-js`](oxide_js) JavaScript engine.
//!
//! The header is `include/oxide_js.h` (hand-written; keep it in sync with
//! this file). The API uses opaque handles: [`OxjsRuntime`] for an engine
//! instance and [`OxjsInterrupt`] for the thread-safe interrupt flag.
//! Values cross the boundary as UTF-8 strings (script results with
//! `String(value)` or JSON, native callback arguments and results as JSON).
//!
//! This is the only oxide-js crate with `unsafe` code: every function
//! dereferences pointers supplied by C callers; each `unsafe` block states
//! the caller contract it relies on. Rust panics never unwind into C: every
//! entry point catches them and reports `OXJS_INVALID` (or `NULL`).

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use oxide_js::{Context, Function, JsError, Object, Runtime, Value};

/// Success.
pub const OXJS_OK: c_int = 0;
/// A JavaScript exception or syntax error.
pub const OXJS_ERROR: c_int = 1;
/// Execution stopped by a limit or an interrupt.
pub const OXJS_HALTED: c_int = 2;
/// Invalid argument (null pointer, invalid UTF-8, …) or internal error.
pub const OXJS_INVALID: c_int = 3;

/// An engine instance (opaque to C).
#[derive(Debug)]
pub struct OxjsRuntime {
    rt: Runtime,
}

/// A thread-safe interrupt handle (opaque to C).
#[derive(Debug)]
pub struct OxjsInterrupt {
    flag: Arc<AtomicBool>,
}

/// A native function implemented in C (see `oxjs_native_fn` in the header).
pub type OxjsNativeFn = unsafe extern "C" fn(
    user_data: *mut c_void,
    args_json: *const c_char,
    result_json: *mut *mut c_char,
) -> c_int;

/// Runs `f`, turning a panic into `fallback`.
fn guard<T>(fallback: T, f: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(fallback)
}

/// Converts Rust text to a library-owned C string (interior NULs become
/// U+FFFD so the text is never truncated silently).
fn to_c_string(s: &str) -> *mut c_char {
    let s = if s.contains('\0') {
        s.replace('\0', "\u{FFFD}")
    } else {
        s.to_owned()
    };
    CString::new(s).map_or(std::ptr::null_mut(), CString::into_raw)
}

/// Writes `s` to `*out` if `out` is not null.
///
/// # Safety
///
/// `out` must be null or valid for writing a pointer.
unsafe fn write_out(out: *mut *mut c_char, s: &str) {
    if !out.is_null() {
        // SAFETY: the caller guarantees `out` is valid for writes.
        unsafe { *out = to_c_string(s) };
    }
}

fn error_code(e: &JsError) -> c_int {
    if e.is_halted() {
        OXJS_HALTED
    } else {
        OXJS_ERROR
    }
}

fn error_text(e: &JsError) -> String {
    match e {
        JsError::Syntax(m) => format!("SyntaxError: {m}"),
        e if e.is_halted() => format!("halted: {}", e.message()),
        e if e.name().is_empty() => e.message().to_owned(),
        e => format!("{}: {}", e.name(), e.message()),
    }
}

/// `JSON.stringify(value)` in `cx`'s realm (`None` when there is no JSON
/// form).
fn json_stringify(cx: &mut impl Context, value: Value) -> Result<Option<String>, JsError> {
    let json: Object = cx.global().get_as(cx, "JSON")?;
    match json.call_method(cx, "stringify", &[value])? {
        Value::String(s) => Ok(Some(s.to_string_lossy())),
        _ => Ok(None),
    }
}

/// `JSON.parse(text)`.
fn json_parse(cx: &mut impl Context, text: &str) -> Result<Value, JsError> {
    let json: Object = cx.global().get_as(cx, "JSON")?;
    json.call_method(cx, "parse", &[text.into()])
}

/// Reads `len` bytes of UTF-8 at `source`.
///
/// # Safety
///
/// `source` must be valid for reading `len` bytes (or null).
unsafe fn read_source<'a>(source: *const c_char, len: usize) -> Option<&'a str> {
    if source.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees `source` points to `len` readable bytes
    // that stay valid during the call.
    let bytes = unsafe { std::slice::from_raw_parts(source.cast::<u8>(), len) };
    std::str::from_utf8(bytes).ok()
}

/// The library version (a static string).
#[unsafe(no_mangle)]
pub extern "C" fn oxjs_version() -> *const c_char {
    static VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "\0");
    VERSION.as_ptr().cast()
}

/// Creates a runtime with the ECMAScript built-ins only.
#[unsafe(no_mangle)]
pub extern "C" fn oxjs_runtime_new() -> *mut OxjsRuntime {
    guard(std::ptr::null_mut(), || {
        Box::into_raw(Box::new(OxjsRuntime {
            rt: Runtime::new_bare(),
        }))
    })
}

/// Frees a runtime.
///
/// # Safety
///
/// `rt` must be null or a pointer returned by [`oxjs_runtime_new`] that was
/// not freed yet.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oxjs_runtime_free(rt: *mut OxjsRuntime) {
    if rt.is_null() {
        return;
    }
    guard((), || {
        // SAFETY: `rt` came from `Box::into_raw` in `oxjs_runtime_new` and
        // ownership returns to Rust exactly once (caller contract).
        drop(unsafe { Box::from_raw(rt) });
    });
}

/// Shared body of the eval functions.
///
/// # Safety
///
/// Same contract as [`oxjs_eval`].
unsafe fn eval_with(
    rt: *mut OxjsRuntime,
    source: *const c_char,
    len: usize,
    out: *mut *mut c_char,
    format: fn(&mut Runtime, Value) -> Result<String, JsError>,
) -> c_int {
    // SAFETY: the caller guarantees `rt` is null or a live runtime used by
    // this thread only.
    let Some(rt) = (unsafe { rt.as_mut() }) else {
        return OXJS_INVALID;
    };
    // SAFETY: the caller guarantees `source` points to `len` readable bytes.
    let Some(source) = (unsafe { read_source(source, len) }) else {
        return OXJS_INVALID;
    };
    let result = guard(Err(JsError::error("internal error")), || {
        let v = rt.rt.eval(source)?;
        rt.rt.run_jobs()?;
        format(&mut rt.rt, v)
    });
    match result {
        Ok(s) => {
            // SAFETY: the caller guarantees `out` is null or writable.
            unsafe { write_out(out, &s) };
            OXJS_OK
        }
        Err(e) => {
            // SAFETY: as above.
            unsafe { write_out(out, &error_text(&e)) };
            error_code(&e)
        }
    }
}

/// Evaluates a script; `*out` receives `String(result)` or the error
/// message.
///
/// # Safety
///
/// `rt` must be a live runtime (only used on this thread), `source` must
/// point to `len` readable bytes, and `out` must be null or valid for
/// writing a pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oxjs_eval(
    rt: *mut OxjsRuntime,
    source: *const c_char,
    len: usize,
    out: *mut *mut c_char,
) -> c_int {
    // SAFETY: same contract as this function.
    unsafe { eval_with(rt, source, len, out, |rt, v| v.to_js_string(rt)) }
}

/// Evaluates a script; `*out` receives `JSON.stringify(result)` (or
/// `undefined`) or the error message.
///
/// # Safety
///
/// Same contract as [`oxjs_eval`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oxjs_eval_json(
    rt: *mut OxjsRuntime,
    source: *const c_char,
    len: usize,
    out: *mut *mut c_char,
) -> c_int {
    // SAFETY: same contract as this function.
    unsafe {
        eval_with(rt, source, len, out, |rt, v| {
            Ok(json_stringify(rt, v)?.unwrap_or_else(|| "undefined".into()))
        })
    }
}

/// Defines a global function backed by a C callback.
///
/// # Safety
///
/// `rt` must be a live runtime, `name` a NUL-terminated string, `f` a valid
/// function pointer, and `user_data` whatever `f` expects; `f` and
/// `user_data` must remain valid for the runtime's lifetime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oxjs_register_function(
    rt: *mut OxjsRuntime,
    name: *const c_char,
    f: Option<OxjsNativeFn>,
    user_data: *mut c_void,
) -> c_int {
    // SAFETY: the caller guarantees `rt` is null or a live runtime.
    let Some(rt) = (unsafe { rt.as_mut() }) else {
        return OXJS_INVALID;
    };
    let Some(f) = f else { return OXJS_INVALID };
    if name.is_null() {
        return OXJS_INVALID;
    }
    // SAFETY: `name` is a NUL-terminated string (caller contract).
    let Ok(name) = unsafe { CStr::from_ptr(name) }.to_str() else {
        return OXJS_INVALID;
    };
    let name = name.to_owned();
    guard(OXJS_INVALID, || {
        let func = Function::new(&mut rt.rt, &name, move |cx| {
            let args = cx.rest(0);
            let args_json = json_stringify(cx, args.into())?.unwrap_or_else(|| "[]".into());
            let args_c =
                CString::new(args_json).map_err(|_| JsError::type_error("NUL in arguments"))?;
            let mut result: *mut c_char = std::ptr::null_mut();
            // SAFETY: `f` and `user_data` are valid for the runtime's
            // lifetime (contract of `oxjs_register_function`); `args_c`
            // outlives the call and `result` is a valid out pointer.
            let code = unsafe { f(user_data, args_c.as_ptr(), &raw mut result) };
            let text = if result.is_null() {
                None
            } else {
                // SAFETY: callbacks allocate results with `oxjs_string_new`
                // (a `CString`), whose ownership passes back to us here.
                let s = unsafe { CString::from_raw(result) };
                Some(s.to_string_lossy().into_owned())
            };
            if code != OXJS_OK {
                return Err(JsError::error(
                    text.unwrap_or_else(|| "native function failed".into()),
                ));
            }
            match text {
                None => Ok(Value::Undefined),
                Some(t) => json_parse(cx, &t),
            }
        });
        match rt.rt.set_global(&name, func) {
            Ok(()) => OXJS_OK,
            Err(e) => error_code(&e),
        }
    })
}

/// Sets the step budget (0 = unlimited).
///
/// # Safety
///
/// `rt` must be null or a live runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oxjs_set_step_limit(rt: *mut OxjsRuntime, steps: u64) {
    // SAFETY: the caller guarantees `rt` is null or a live runtime.
    if let Some(rt) = unsafe { rt.as_mut() } {
        rt.rt.set_step_limit((steps != 0).then_some(steps));
    }
}

/// Sets the heap limit in cells (0 = unlimited).
///
/// # Safety
///
/// `rt` must be null or a live runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oxjs_set_heap_limit(rt: *mut OxjsRuntime, cells: usize) {
    // SAFETY: the caller guarantees `rt` is null or a live runtime.
    if let Some(rt) = unsafe { rt.as_mut() } {
        rt.rt.set_heap_limit((cells != 0).then_some(cells));
    }
}

/// Sets the native stack budget in bytes.
///
/// # Safety
///
/// `rt` must be null or a live runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oxjs_set_stack_limit(rt: *mut OxjsRuntime, bytes: usize) {
    // SAFETY: the caller guarantees `rt` is null or a live runtime.
    if let Some(rt) = unsafe { rt.as_mut() } {
        rt.rt.set_stack_limit(bytes);
    }
}

/// Runs a garbage collection.
///
/// # Safety
///
/// `rt` must be null or a live runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oxjs_collect_garbage(rt: *mut OxjsRuntime) {
    // SAFETY: the caller guarantees `rt` is null or a live runtime.
    if let Some(rt) = unsafe { rt.as_mut() } {
        guard((), || rt.rt.collect_garbage());
    }
}

/// Returns a new interrupt handle for `rt`.
///
/// # Safety
///
/// `rt` must be null or a live runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oxjs_interrupt_handle(rt: *const OxjsRuntime) -> *mut OxjsInterrupt {
    // SAFETY: the caller guarantees `rt` is null or a live runtime.
    let Some(rt) = (unsafe { rt.as_ref() }) else {
        return std::ptr::null_mut();
    };
    Box::into_raw(Box::new(OxjsInterrupt {
        flag: rt.rt.interrupt_handle(),
    }))
}

/// Requests that execution stop.
///
/// # Safety
///
/// `handle` must be null or a live interrupt handle (any thread).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oxjs_interrupt(handle: *const OxjsInterrupt) {
    // SAFETY: the caller guarantees `handle` is null or live; the flag is
    // an atomic shared through `Arc`, so any thread may set it.
    if let Some(h) = unsafe { handle.as_ref() } {
        h.flag.store(true, Ordering::Relaxed);
    }
}

/// Clears an interrupt request.
///
/// # Safety
///
/// `handle` must be null or a live interrupt handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oxjs_interrupt_reset(handle: *const OxjsInterrupt) {
    // SAFETY: as for `oxjs_interrupt`.
    if let Some(h) = unsafe { handle.as_ref() } {
        h.flag.store(false, Ordering::Relaxed);
    }
}

/// Frees an interrupt handle.
///
/// # Safety
///
/// `handle` must be null or a pointer from [`oxjs_interrupt_handle`] that
/// was not freed yet.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oxjs_interrupt_free(handle: *mut OxjsInterrupt) {
    if !handle.is_null() {
        // SAFETY: `handle` came from `Box::into_raw` and is freed once.
        drop(unsafe { Box::from_raw(handle) });
    }
}

/// Copies a NUL-terminated string into library-owned memory.
///
/// # Safety
///
/// `s` must be null or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oxjs_string_new(s: *const c_char) -> *mut c_char {
    if s.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: `s` is a NUL-terminated string (caller contract).
    unsafe { CStr::from_ptr(s) }.to_owned().into_raw()
}

/// Frees a string returned by the library.
///
/// # Safety
///
/// `s` must be null or a string returned by this library (from an `out`
/// parameter or [`oxjs_string_new`]) that was not freed yet.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oxjs_string_free(s: *mut c_char) {
    if !s.is_null() {
        // SAFETY: `s` came from `CString::into_raw` and is freed once.
        drop(unsafe { CString::from_raw(s) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" fn add(_: *mut c_void, args: *const c_char, out: *mut *mut c_char) -> c_int {
        // SAFETY: the engine passes a NUL-terminated JSON string.
        let args = unsafe { CStr::from_ptr(args) }.to_str().unwrap_or_default();
        let nums: Vec<f64> = args
            .trim_matches(['[', ']'])
            .split(',')
            .filter_map(|s| s.trim().parse().ok())
            .collect();
        if nums.is_empty() {
            // SAFETY: `out` is a valid out pointer.
            unsafe { *out = to_c_string("add() needs numbers") };
            return OXJS_ERROR;
        }
        // SAFETY: `out` is a valid out pointer.
        unsafe { *out = to_c_string(&nums.iter().sum::<f64>().to_string()) };
        OXJS_OK
    }

    fn eval(rt: *mut OxjsRuntime, src: &str) -> (c_int, String) {
        let mut out: *mut c_char = std::ptr::null_mut();
        // SAFETY: `rt` is live, `src` is valid for its length, `out` is a
        // valid out pointer; the result string is freed below.
        unsafe {
            let code = oxjs_eval(rt, src.as_ptr().cast(), src.len(), &raw mut out);
            let s = CStr::from_ptr(out).to_string_lossy().into_owned();
            oxjs_string_free(out);
            (code, s)
        }
    }

    #[test]
    fn c_api_round_trip() {
        let rt = oxjs_runtime_new();
        assert_eq!(eval(rt, "6 * 7"), (OXJS_OK, "42".into()));
        assert_eq!(eval(rt, "null.x").0, OXJS_ERROR);
        // SAFETY: `rt` is live; the name is NUL-terminated; `add` matches
        // the callback signature and ignores `user_data`.
        unsafe {
            assert_eq!(
                oxjs_register_function(rt, c"add".as_ptr(), Some(add), std::ptr::null_mut()),
                OXJS_OK
            );
        }
        assert_eq!(eval(rt, "add(1, 2, 3.5)"), (OXJS_OK, "6.5".into()));
        let (code, msg) = eval(rt, "try { add() } catch (e) { e.message }");
        assert_eq!((code, msg.as_str()), (OXJS_OK, "add() needs numbers"));
        // SAFETY: `rt` is live.
        unsafe { oxjs_set_step_limit(rt, 10_000) };
        assert_eq!(eval(rt, "for (;;) {}").0, OXJS_HALTED);
        // SAFETY: `rt` is live and freed once.
        unsafe { oxjs_runtime_free(rt) };
    }
}
