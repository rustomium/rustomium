//! IntersectionObserver and ResizeObserver lifetimes and the observation
//! steps without layout (the default view host renders nothing): the
//! steps cost nothing without observers; observers are kept alive by the
//! nodes they observe, not by the registry, so dropped observers of
//! unreachable targets are collected (also under GC stress); notifications
//! are delivered from the rendering steps (resize: synchronously;
//! intersection: in a queued task).

use rustomium_script::{Page, PageOptions};

fn page(script: &str) -> Page {
    let mut page = Page::new(PageOptions {
        url: "https://site.test/".into(),
        ..PageOptions::default()
    });
    page.set_step_limit(Some(500_000_000));
    page.feed(&format!(
        "<!doctype html><body><div id=t></div><script>{script}</script>"
    ));
    page.finish();
    page.run_until_idle();
    page
}

fn observers(page: &Page) -> usize {
    page.env().state.borrow().layout_observers.len()
}

fn logs(page: &mut Page) -> Vec<String> {
    page.take_console()
        .into_iter()
        .filter(|m| m.level == "log")
        .map(|m| m.text)
        .collect()
}

/// One rendering opportunity: animation frame callbacks, the resize
/// steps, the intersection steps, then the queued tasks.
fn frame(page: &mut Page, t: f64) {
    page.set_time(t);
    page.run_animation_frame(t);
    page.update_resize_observations();
    page.update_intersection_observations();
    page.run_until_idle();
}

#[test]
fn pages_without_observers_have_no_observation_steps() {
    let mut p = page("");
    assert!(!p.has_layout_observers());
    assert!(!p.observations_due());
    frame(&mut p, 16.0);
    assert!(!p.observations_due());
}

#[test]
fn observers_notify_from_the_rendering_steps() {
    let mut p = page(
        "var t = document.getElementById('t');\
         new IntersectionObserver(function (es, o) {\
           console.log('io ' + es.length + ' ' + es[0].isIntersecting + ' ' + es[0].intersectionRatio + ' ' + (es[0].target === t) + ' ' + (this === o));\
         }).observe(t);\
         new ResizeObserver(function (es) {\
           console.log('ro ' + es.length + ' ' + es[0].contentRect.width + ' ' + es[0].borderBoxSize[0].inlineSize);\
           Promise.resolve().then(function () { console.log('ro microtask'); });\
         }).observe(t);\
         console.log('observed');",
    );
    assert!(p.has_layout_observers());
    assert!(p.observations_due(), "observe() makes the steps due");
    assert_eq!(logs(&mut p), ["observed"]);
    frame(&mut p, 16.0);
    // Nothing is rendered: 0 x 0 (first notification), not intersecting.
    assert_eq!(
        logs(&mut p),
        ["ro 1 0 0", "ro microtask", "io 1 false 0 true true"]
    );
    assert!(!p.observations_due());
    // Nothing changed: no new notifications.
    frame(&mut p, 32.0);
    assert!(logs(&mut p).is_empty());
}

#[test]
fn observer_lifetimes_follow_their_targets() {
    // Two observers the page drops: one observes a detached element that
    // nothing else refers to, the other an element of the document.
    let mut p = page(
        "new IntersectionObserver(function () {}).observe(document.createElement('div'));\
         new ResizeObserver(function () {}).observe(document.createElement('span'));\
         new IntersectionObserver(function (es) { console.log('alive ' + es.length); })\
           .observe(document.getElementById('t'));",
    );
    assert_eq!(observers(&p), 3);
    p.collect_garbage();
    // The detached targets and their observers are gone; the observer of
    // the connected element is kept by it, and still works.
    assert_eq!(observers(&p), 1);
    frame(&mut p, 16.0);
    assert_eq!(logs(&mut p), ["alive 1"]);
    // Removing the element (and dropping it) frees its observer too.
    p.eval("document.getElementById('t').remove();").unwrap();
    p.run_until_idle();
    p.collect_garbage();
    assert_eq!(observers(&p), 0);
}

#[test]
fn observers_survive_gc_stress() {
    let mut p = page("");
    p.with_vm(|vm| vm.set_gc_stress(true));
    p.eval(
        "var t = document.getElementById('t');\
         (function () {\
           new IntersectionObserver(function (es) { console.log('io ' + es[0].target.id); }).observe(t);\
           var ro = new ResizeObserver(function (es) { console.log('ro ' + es[0].target.id); });\
           ro.observe(t, { box: 'device-pixel-content-box' });\
           new IntersectionObserver(function () {}).observe(document.createElement('p'));\
         })();",
    )
    .unwrap();
    p.collect_garbage();
    frame(&mut p, 16.0);
    p.with_vm(|vm| vm.set_gc_stress(false));
    assert_eq!(logs(&mut p), ["ro t", "io t"]);
    assert_eq!(observers(&p), 2);
}

#[test]
fn constructor_and_option_errors() {
    let mut p = page(
        "function e(f) { try { f(); return 'ok'; } catch (x) { return x.name; } }\
         console.log([\
           e(function () { new IntersectionObserver(); }),\
           e(function () { new IntersectionObserver(function () {}, { threshold: 2 }); }),\
           e(function () { new IntersectionObserver(function () {}, { threshold: ['x'] }); }),\
           e(function () { new IntersectionObserver(function () {}, { rootMargin: '1em' }); }),\
           e(function () { new IntersectionObserver(function () {}, { root: {} }); }),\
           e(function () { new IntersectionObserver(function () {}, { trackVisibility: true }); }),\
           e(function () { new ResizeObserver(function () {}).observe(document.body, { box: 'x' }); }),\
           e(function () { new IntersectionObserver(function () {}).observe(null); })\
         ].join(' '));\
         var o = new IntersectionObserver(function () {}, { rootMargin: '10px 5%', threshold: [1, 0, 0.5] });\
         console.log(o.rootMargin + ' / ' + o.thresholds.join(',') + ' / ' + o.root + ' / ' + o.takeRecords().length);\
         var v = new IntersectionObserver(function () {}, { trackVisibility: true, delay: 100 });\
         console.log(v.trackVisibility + ' ' + v.delay);",
    );
    assert_eq!(
        logs(&mut p),
        [
            "TypeError RangeError TypeError SyntaxError TypeError NotSupportedError TypeError TypeError",
            "10px 5% 10px 5% / 0,0.5,1 / null / 0",
            "true 100",
        ]
    );
}
