//! The per-task time budget: slow-script notices, stopping a slow task on
//! request, and the hard limit.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustomium_script::{Page, PageOptions, SlowScriptNotice};

fn page() -> Page {
    Page::new(PageOptions {
        url: "https://example.com/".into(),
        ..PageOptions::default()
    })
}

type Events = Arc<Mutex<Vec<bool>>>;

fn notice(after: Duration) -> (SlowScriptNotice, Events, Arc<AtomicBool>) {
    let events: Events = Arc::default();
    let stop = Arc::new(AtomicBool::new(false));
    let e = events.clone();
    let n = SlowScriptNotice {
        after,
        callback: Arc::new(move |running| e.lock().unwrap().push(running)),
        stop: stop.clone(),
    };
    (n, events, stop)
}

fn errors(p: &Page) -> Vec<String> {
    p.env()
        .state
        .borrow()
        .console
        .iter()
        .filter(|m| m.level == "error")
        .map(|m| m.text.clone())
        .collect()
}

#[test]
fn slow_task_is_reported_and_finishes() {
    let mut p = page();
    let (n, events, _) = notice(Duration::from_millis(100));
    p.set_slow_script_notice(Some(n));
    p.set_time_budget(Some(Duration::from_secs(20)));
    p.feed("<script>var t = Date.now(); while (Date.now() - t < 400) {} var done = 1;</script>");
    p.finish();
    assert_eq!(*events.lock().unwrap(), vec![true, false]);
    assert!(!p.is_halted());
    assert!(errors(&p).is_empty(), "{:?}", errors(&p));
}

#[test]
fn fast_tasks_are_not_reported() {
    let mut p = page();
    let (n, events, _) = notice(Duration::from_millis(500));
    p.set_slow_script_notice(Some(n));
    p.set_time_budget(Some(Duration::from_secs(20)));
    p.feed("<script>var x = 1;</script>");
    p.finish();
    assert!(events.lock().unwrap().is_empty());
}

#[test]
fn stop_request_stops_the_running_task() {
    let mut p = page();
    let (n, events, stop) = notice(Duration::from_millis(50));
    p.set_slow_script_notice(Some(n));
    p.set_time_budget(Some(Duration::from_secs(60)));
    // A stale request (no task running) does not stop the next task.
    stop.store(true, Ordering::Relaxed);
    let s = stop.clone();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        s.store(true, Ordering::Relaxed);
    });
    let start = Instant::now();
    p.feed("<script>for (;;) {}</script>");
    let took = start.elapsed();
    stopper.join().unwrap();
    assert!(took < Duration::from_secs(10), "took {took:?}");
    assert!(
        took >= Duration::from_millis(250),
        "stale stop applied: {took:?}"
    );
    assert!(errors(&p).iter().any(|e| e.contains("ran too long")));
    assert_eq!(*events.lock().unwrap(), vec![true, false]);
}

#[test]
fn hard_limit_stops_runaway_loops() {
    let mut p = page();
    p.set_time_budget(Some(Duration::from_millis(200)));
    let start = Instant::now();
    p.feed("<script>for (;;) {}</script>");
    assert!(start.elapsed() < Duration::from_secs(10));
    assert!(errors(&p).iter().any(|e| e.contains("ran too long")));
    assert!(!p.is_halted());
}

#[test]
fn the_report_names_where_the_script_was_stopped() {
    let mut p = page();
    p.set_time_budget(Some(Duration::from_millis(200)));
    p.feed("<script>\nfunction spin() {\n  for (;;) {}\n}\nsetTimeout(spin, 0);\n</script>");
    p.finish();
    p.run_virtual(100.0);
    let errors = errors(&p);
    assert!(
        errors
            .iter()
            .any(|e| e.contains("ran too long") && e.contains("(at https://example.com/:3:")),
        "{errors:?}"
    );
}

#[test]
fn long_budgets_halt_after_two_overruns() {
    let mut p = page();
    let (n, _, stop) = notice(Duration::from_millis(10));
    p.set_slow_script_notice(Some(n));
    p.set_time_budget(Some(Duration::from_secs(10)));
    for _ in 0..2 {
        let s = stop.clone();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            s.store(true, Ordering::Relaxed);
        });
        p.feed("<script>for (;;) {}</script>");
        stopper.join().unwrap();
    }
    assert!(p.is_halted());
}

/// A loop that runs as baseline-JIT machine code once it is hot (compiled
/// in the background while the interpreter keeps running it).
const COMPILED_LOOP: &str = "<script>function spin(n) { var s = 0; for (var i = 0; i < n; i++) { s = (s + i * 3) | 0; } return s; } var t = 0; for (;;) { t = (t + spin(1000)) | 0; }</script>";

#[test]
fn page_runtimes_use_the_jit() {
    let p = page();
    if oxide_js::jit_available() {
        assert!(p.jit_enabled());
    }
    rustomium_script::set_jit_enabled(false);
    let off = page();
    rustomium_script::set_jit_enabled(true);
    assert!(!off.jit_enabled());
}

#[test]
fn stop_request_stops_a_compiled_loop() {
    let mut p = page();
    let (n, events, stop) = notice(Duration::from_millis(50));
    p.set_slow_script_notice(Some(n));
    p.set_time_budget(Some(Duration::from_secs(60)));
    let s = stop.clone();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        s.store(true, Ordering::Relaxed);
    });
    let start = Instant::now();
    p.feed(COMPILED_LOOP);
    let took = start.elapsed();
    stopper.join().unwrap();
    assert!(took < Duration::from_secs(10), "took {took:?}");
    assert!(errors(&p).iter().any(|e| e.contains("ran too long")));
    assert_eq!(*events.lock().unwrap(), vec![true, false]);
    // The page keeps working (and its compiled code with it).
    p.feed("<script>var after = spin(10);</script>");
    assert!(errors(&p).iter().all(|e| !e.contains("after")));
}

#[test]
fn hard_limit_stops_a_compiled_loop() {
    let mut p = page();
    p.set_time_budget(Some(Duration::from_millis(400)));
    let start = Instant::now();
    p.feed(COMPILED_LOOP);
    assert!(start.elapsed() < Duration::from_secs(10));
    assert!(errors(&p).iter().any(|e| e.contains("ran too long")));
}

#[test]
fn interrupt_handle_stops_a_compiled_loop() {
    let mut p = page();
    let flag = p.interrupt_handle();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        flag.store(true, Ordering::Relaxed);
    });
    let start = Instant::now();
    p.feed(COMPILED_LOOP);
    stopper.join().unwrap();
    assert!(start.elapsed() < Duration::from_secs(10));
    assert!(p.is_halted());
}

/// A wasm module whose export `spin` loops forever (`loop br 0 end`).
const WASM_LOOP: &str = "<script>var m = new WebAssembly.Module(new Uint8Array([0,97,115,109,1,0,0,0,1,4,1,96,0,0,3,2,1,0,7,8,1,4,115,112,105,110,0,0,10,9,1,7,0,3,64,12,0,11,11])); new WebAssembly.Instance(m).exports.spin();</script>";

#[test]
fn stop_request_stops_a_wasm_loop() {
    let mut p = page();
    let (n, events, stop) = notice(Duration::from_millis(50));
    p.set_slow_script_notice(Some(n));
    p.set_time_budget(Some(Duration::from_secs(60)));
    let s = stop.clone();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        s.store(true, Ordering::Relaxed);
    });
    let start = Instant::now();
    p.feed(WASM_LOOP);
    let took = start.elapsed();
    stopper.join().unwrap();
    assert!(took < Duration::from_secs(10), "took {took:?}");
    assert!(errors(&p).iter().any(|e| e.contains("ran too long")));
    assert_eq!(*events.lock().unwrap(), vec![true, false]);
    p.feed("<script>var after = 1;</script>");
    assert!(errors(&p).iter().all(|e| !e.contains("after")));
}

#[test]
fn hard_limit_stops_a_wasm_loop() {
    let mut p = page();
    p.set_time_budget(Some(Duration::from_millis(400)));
    let start = Instant::now();
    p.feed(WASM_LOOP);
    assert!(start.elapsed() < Duration::from_secs(10));
    assert!(errors(&p).iter().any(|e| e.contains("ran too long")));
}

#[test]
fn interrupt_handle_stops_a_wasm_loop() {
    let mut p = page();
    let flag = p.interrupt_handle();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        flag.store(true, Ordering::Relaxed);
    });
    let start = Instant::now();
    p.feed(WASM_LOOP);
    stopper.join().unwrap();
    assert!(start.elapsed() < Duration::from_secs(10));
    assert!(p.is_halted());
}

/// A timer counts from the call that sets it, not from the start of the
/// task it is set in.
#[test]
fn timers_count_from_when_they_are_set() {
    let due = |real: bool| {
        let mut page = page();
        if real {
            page.use_real_time_timers();
        }
        // (The tasks of a new page run first.)
        page.run_virtual(1000.0);
        page.set_time(1000.0);
        page.eval(
            "const t = performance.now(); while (performance.now() - t < 30); setTimeout(() => {}, 10);",
        )
        .expect("runs");
        page.next_timer_due().expect("a timer")
    };
    // (`performance.now()` is coarse.)
    let d = due(true);
    assert!(d >= 1039.0, "{d}");
    assert_eq!(due(false), 1010.0);
}
