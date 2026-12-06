//! Prototype shapes over many window realms in one VM (the JetStream
//! browser run: one fresh iframe realm per subtest,
//! `docs/design-js-perf-plan.md` "W0 result"). A window realm's interface
//! prototypes, interface objects, intrinsics and prelude classes must not
//! leave thousands of emptied prototype shapes behind when it dies, and no
//! later realm's objects may be sent to dictionary mode by the shape
//! guards for that.

use oxide_js::Runtime;
use rustomium_dom::{Dom, ParseOptions, parse_document};

#[test]
fn dropped_iframe_realms_leave_few_prototype_shapes() {
    let mut rt = Runtime::new_bare();
    let mut dom = Dom::new();
    let doc = parse_document(&mut dom, "<!doctype html><body>", ParseOptions::default());
    let env = rustomium_bindings::install(rt.vm_mut(), dom, "https://example.test/");
    rustomium_bindings::set_document(rt.vm_mut(), &env, doc);
    rt.set_step_limit(Some(500_000_000));
    // No `visibilitychange` task for the removed frames' documents (it
    // would keep each frame's realm until timers run).
    env.state.borrow_mut().hidden = true;
    // A low limit: 40 window realms leave far more emptied shapes than
    // this, which the guard must not count (they died with their realm).
    rt.vm_mut().shapes.set_guard_limits(10_000, 40_000);
    rt.vm_mut().collect_garbage();
    let (live0, _) = rt.vm().shapes.proto_shape_counts();
    let mut rows = Vec::new();
    for i in 0..40 {
        // A subtest's frame: classes, objects with prototypes, DOM wrappers.
        let js = format!(
            "var f = document.createElement('iframe');
             f.srcdoc = 'x';
             document.body.appendChild(f);
             var w = f.contentWindow;
             w.eval(\"class P {{ constructor(x) {{ this.x = x; }} m() {{ return this.x; }} }} \
                     var s = 0; for (var i = 0; i < 20; i++) s += new P(i).m(); \
                     var d = document.createElement('div'); d.id = 'd'; document.body.appendChild(d); \
                     var o = Object.create({{ a: 1 }}); o.b = s;\");
             var r = w.o.b + w.document.getElementById('d').id;
             f.remove();
             f = w = null;
             if (r !== '190d') throw new Error('frame {i}: ' + r);"
        );
        if let Err(e) = rt.eval_script(&js, "test.js") {
            panic!("frame {i}: {e}");
        }
        let _ = rt.run_jobs();
        rt.vm_mut().collect_garbage();
        assert_eq!(rt.vm().live_realm_count(), 1, "frame {i}: realm kept");
        let (_, dead) = rt.vm().shapes.proto_shape_counts();
        rows.push((dead, rt.vm().shapes.len()));
    }
    let (dead, n) = rows[39];
    let (dead10, n10) = rows[9];
    let dead_per = (dead - dead10) / 30;
    let shapes_per = (n - n10) / 30;
    let shapes = &rt.vm().shapes;
    eprintln!(
        "top window: {live0} live prototype shapes; per dropped frame: {dead_per} emptied \
         prototype shapes, {shapes_per} new shapes; guard: {} counted, {} dictionaries, \
         churn guard: {} dictionaries",
        shapes.guard_dead(),
        shapes.guard_dicts(),
        shapes.churn_dicts()
    );
    // 5 366 before realm setup was built in batches.
    assert!(
        dead_per < 2500,
        "{dead_per} emptied prototype shapes per frame"
    );
    assert!(
        dead > 40_000,
        "the test should pass the guard's limits ({dead})"
    );
    assert_eq!(
        shapes.guard_dicts(),
        0,
        "objects sent to dictionary mode by the guard"
    );
    assert_eq!(
        shapes.churn_dicts(),
        0,
        "objects sent to dictionary mode by the churn guard"
    );
}
