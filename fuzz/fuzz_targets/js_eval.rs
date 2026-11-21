//! Evaluates arbitrary source in a fresh runtime. Must never panic or
//! misbehave memory-wise; JS exceptions are fine.
#![no_main]

use libfuzzer_sys::fuzz_target;
use oxide_js::Runtime;

fuzz_target!(|data: &[u8]| {
    let Ok(source) = std::str::from_utf8(data) else {
        return;
    };
    let mut rt = Runtime::new();
    // Bound runaway inputs so they end as `JsError::Halted`/RangeError instead
    // of libFuzzer timeouts or OOMs. The default native stack budget (4 MiB)
    // fits libFuzzer's 8 MiB main-thread stack.
    rt.set_step_limit(Some(2_000_000));
    rt.set_heap_limit(Some(1_000_000));
    let _ = rt
        .eval_script(source, "fuzz.js")
        .and_then(|()| rt.run_jobs());
});
