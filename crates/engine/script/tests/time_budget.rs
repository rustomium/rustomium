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
