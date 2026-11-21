//! Running untrusted code: no host capabilities, a step budget, a heap
//! limit, a stack budget and a watchdog thread that interrupts long scripts.
//!
//! ```sh
//! cargo run -p oxide-js --example sandboxed_eval
//! ```

use std::sync::atomic::Ordering;
use std::time::Duration;

use oxide_js::{JsError, Runtime};

/// Evaluates `source` in a fresh, locked-down runtime and returns the result
/// as a string.
fn run_untrusted(source: &str) -> Result<String, JsError> {
    // Only the ECMAScript built-ins: no `print`, no module loader, no I/O.
    let mut rt = Runtime::builder()
        .print(false)
        .step_limit(Some(50_000_000)) // instruction budget
        .heap_limit(Some(200_000)) // live heap cells
        .stack_limit(512 * 1024) // native stack for recursion
        .build();

    // Wall-clock watchdog: interrupts the script after 500 ms.
    let interrupt = rt.interrupt_handle();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let watchdog = std::thread::spawn(move || {
        if done_rx.recv_timeout(Duration::from_millis(500)).is_err() {
            interrupt.store(true, Ordering::Relaxed);
        }
    });

    let result = rt.eval(source).and_then(|v| v.to_js_string(&mut rt));
    let _ = done_tx.send(());
    let _ = watchdog.join();
    result
}

fn main() {
    let scripts = [
        ("arithmetic", "6 * 7"),
        ("infinite loop", "for (;;) {}"),
        ("memory bomb", "const a = []; for (;;) a.push([1, 2, 3])"),
        (
            "deep recursion",
            "function f(n) { return f(n + 1) + 1 } f(0)",
        ),
        (
            "host access",
            "[typeof print, typeof require, typeof fetch].join()",
        ),
        ("thrown error", "throw new TypeError('nope')"),
    ];
    for (name, source) in scripts {
        match run_untrusted(source) {
            Ok(v) => println!("{name:>15}: ok -> {v}"),
            Err(e) if e.is_halted() => println!("{name:>15}: stopped ({})", e.message()),
            Err(e) => println!("{name:>15}: error -> {}: {}", e.name(), e.message()),
        }
    }
}
