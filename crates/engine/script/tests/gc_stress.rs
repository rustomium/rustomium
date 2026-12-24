//! GC rooting of values the bindings keep in Rust state: pages using
//! `fetch()`, XHR, timers, promises, event listeners, `MutationObserver`,
//! custom elements and iframes with `postMessage` run in GC stress mode
//! (a collection at every safepoint, freed slots never reused, so a stale
//! handle is detected). The objects these APIs keep are deliberately not
//! reachable from page globals: only the embedder state (timers, network
//! callbacks, listeners, observers, registries, realms) keeps them alive.
//! The event loop also runs quiescent collections (which reclaim DOM nodes)
//! between rounds.
//!
//! Also checks that temporary roots do not pile up across tasks and that
//! the heap stays bounded while timers churn (WeakMap entries, observers
//! and listeners of dead objects are reclaimed).

use std::cell::RefCell;
use std::rc::Rc;

use rustomium_script::{
    FetchId, FetchResponse, Host, NetRequest, NetResponse, Page, PageOptions, ViewHost,
};

/// Records the page's network requests; the test answers them.
#[derive(Debug, Default)]
struct NetRecorder {
    requests: RefCell<Vec<(u64, NetRequest)>>,
}

impl ViewHost for NetRecorder {
    fn net_request(&self, id: u64, request: NetRequest) -> bool {
        self.requests.borrow_mut().push((id, request));
        true
    }
}

fn response(url: &str, body: &str) -> NetResponse {
    NetResponse {
        status: 200,
        status_text: "OK".into(),
        url: url.into(),
        kind: "basic".into(),
        headers: vec![("content-type".into(), "application/json".into())],
        body: body.as_bytes().to_vec(),
        ..NetResponse::default()
    }
}

/// Runs `script` (wrapped in an IIFE with a `log` helper) for 400 ms of
/// virtual time, answering requests to `/data.json` and `/xhr` (`/slow`
/// never answers), and returns the sorted console output.
fn run(script: &str, stress: bool) -> Vec<String> {
    run_with(script, stress, true)
}

/// [`run`], with GC stress enabled from the start or only once the
/// document is parsed (setting up an iframe's realm under stress is slow).
fn run_with(script: &str, stress: bool, stress_while_parsing: bool) -> Vec<String> {
    let net = Rc::new(NetRecorder::default());
    let view: Rc<dyn ViewHost> = net.clone();
    let mut page = Page::new(PageOptions {
        url: "https://site.test/".into(),
        view: Some(view),
        ..PageOptions::default()
    });
    page.set_step_limit(Some(500_000_000));
    // Stress only the page's own work (the preludes were installed above).
    page.with_vm(|vm| vm.set_gc_stress(stress && stress_while_parsing));
    page.feed(&format!(
        "<!doctype html><body><script>(function () {{\n\
         const log = (...a) => console.log(a.join(' '));\n{script}\n}})();</script>"
    ));
    page.finish();
    page.with_vm(|vm| vm.set_gc_stress(stress));
    let base_roots = page.with_vm(|vm| vm.root_stack_mark());
    let mut answered = 0;
    for round in 0..4 {
        let end = f64::from(round + 1) * 100.0;
        page.run_virtual(end);
        page.set_time(end);
        page.run_animation_frame(end);
        page.collect_garbage();
        // Nothing the bindings keep may depend on leftover temporaries.
        assert_eq!(
            page.with_vm(|vm| vm.root_stack_mark()),
            base_roots,
            "temporary roots leaked (round {round})"
        );
        let requests: Vec<(u64, NetRequest)> = net.requests.borrow().clone();
        for (id, req) in requests.iter().skip(answered) {
            match req.url.rsplit('/').next().unwrap_or("") {
                "data.json" => {
                    assert!(
                        req.headers
                            .iter()
                            .any(|(k, v)| k.eq_ignore_ascii_case("accept")
                                && v == "application/json"),
                        "{req:?}"
                    );
                    page.net_response(*id, Ok(response(&req.url, r#"{"a":7,"list":[1,2,3]}"#)));
                }
                "xhr" => page.net_response(*id, Ok(response(&req.url, "xhr body"))),
                _ => {}
            }
        }
        answered = requests.len();
    }
    let mut out: Vec<String> = page
        .take_console()
        .into_iter()
        // Prelude installation failures happen before the page runs (and
        // other tests cover them).
        .filter(|m| !(m.text.starts_with("rustomium:") && m.text.contains(" failed: ")))
        .map(|m| {
            if m.level == "log" {
                m.text
            } else {
                format!("{}: {}", m.level, m.text)
            }
        })
        .collect();
    out.sort();
    out
}

fn check(script: &str, expected: &[&str]) {
    assert_eq!(run(script, false), expected, "without GC stress");
    assert_eq!(run(script, true), expected, "with GC stress");
}

#[test]
fn fetch_and_xhr() {
    check(
        r#"
  fetch('/data.json', { headers: { Accept: 'application/json', 'X-Requested-With': 'XMLHttpRequest' } })
    .then((r) => r.json())
    .then((j) => log('fetch', j.a, j.list.length));
  const ctrl = new AbortController();
  fetch('/slow', { signal: ctrl.signal }).catch((e) => log('abort', e.name));
  setTimeout(() => ctrl.abort(), 5);
  const x = new XMLHttpRequest();
  x.open('GET', '/xhr');
  x.onload = function () { log('xhr', this.status, this.responseText); };
  x.send();
"#,
        &["abort AbortError", "fetch 7 3", "xhr 200 xhr body"],
    );
}

#[test]
fn timers_and_promises() {
    check(
        r#"
  setTimeout((a, b) => log('timeout', a.v, b), 10, { v: 1 }, 'b');
  let n = 0;
  const iv = setInterval(() => { if (++n === 3) { clearInterval(iv); log('interval', n); } }, 5);
  setTimeout(() => setTimeout(() => setTimeout(() => log('nested'), 1), 1), 1);
  Promise.resolve({ v: 2 })
    .then((o) => new Promise((resolve) => setTimeout(() => resolve({ w: o.v }), 150)))
    .then((o) => log('promise', o.w));
  queueMicrotask(() => log('microtask'));
  requestAnimationFrame(() => log('raf'));
  setTimeout(() => { for (let i = 0; i < 50; i++) ({ i, a: [i, { i }] }); log('garbage'); }, 40);
"#,
        &[
            "garbage",
            "interval 3",
            "microtask",
            "nested",
            "promise 2",
            "raf",
            "timeout 1 b",
        ],
    );
}

#[test]
fn event_listeners() {
    check(
        r#"
  const el = document.createElement('div');
  document.body.append(el);
  el.addEventListener('custom', function (e) { log('listener', e.detail.v, this === el); });
  setTimeout(() => el.dispatchEvent(new CustomEvent('custom', { detail: { v: 3 } })), 20);
  const detached = document.createElement('span');
  detached.addEventListener('poke', (e) => log('detached', e.type));
  setTimeout(() => detached.dispatchEvent(new Event('poke')), 150);
  window.addEventListener('hello', (e) => log('window', e.detail.k), { once: true });
  setTimeout(() => dispatchEvent(new CustomEvent('hello', { detail: { k: 'w' } })), 24);
  el.onclick = (e) => log('onclick', e.type);
  setTimeout(() => el.click(), 160);
  // Only reachable through the connected node's listener list.
  document.body.appendChild(document.createElement('b'))
    .addEventListener('x', () => log('connected only'));
  setTimeout(() => document.querySelector('b').dispatchEvent(new Event('x')), 170);
"#,
        &[
            "connected only",
            "detached poke",
            "listener 3 true",
            "onclick click",
            "window w",
        ],
    );
}

#[test]
fn mutation_observers() {
    check(
        r#"
  const el = document.createElement('div');
  document.body.append(el);
  // Only reachable through its registration on a connected node.
  new MutationObserver((records) => log('mo', records.length, records[0].addedNodes[0].localName))
    .observe(el, { childList: true });
  setTimeout(() => el.append(document.createElement('p')), 28);
  // After the first quiescent collection (the test collects every 100 ms).
  setTimeout(() => el.append(document.createElement('span')), 150);
  // Observing a detached node that only the timer keeps.
  const lone = document.createElement('i');
  new MutationObserver(() => log('lone')).observe(lone, { attributes: true });
  setTimeout(() => lone.setAttribute('a', '1'), 250);
"#,
        &["lone", "mo 1 p", "mo 1 span"],
    );
}

#[test]
fn custom_elements() {
    check(
        r#"
  customElements.define('x-e', class extends HTMLElement {
    static get observedAttributes() { return ['a']; }
    connectedCallback() { log('ce connected', this.localName); }
    attributeChangedCallback(name, old, value) { log('ce attr', name, value); }
  });
  customElements.whenDefined('x-e').then(() => log('ce defined'));
  customElements.whenDefined('x-later').then((c) => log('ce later', typeof c));
  setTimeout(() => customElements.define('x-later', class extends HTMLElement {}), 150);
  setTimeout(() => {
    const e = document.createElement('x-e');
    document.body.append(e);
    e.setAttribute('a', '1');
  }, 130);
"#,
        &[
            "ce attr a 1",
            "ce connected x-e",
            "ce defined",
            "ce later function",
        ],
    );
}

#[test]
fn iframes_and_post_message() {
    let script = r#"
  const f = document.createElement('iframe');
  f.srcdoc = '<script>parent.postMessage({ hi: 1 }, "*");' +
    'addEventListener("message", (e) => setTimeout(() => parent.postMessage({ echo: e.data.v }, "*"), 150));<\/script>';
  addEventListener('message', (e) => {
    log('message', JSON.stringify(e.data));
    if (e.data.hi) f.contentWindow.postMessage({ v: 42 }, '*');
  });
  document.body.append(f);
"#;
    let expected = ["message {\"echo\":42}", "message {\"hi\":1}"];
    assert_eq!(run(script, false), expected, "without GC stress");
    assert_eq!(run_with(script, true, false), expected, "with GC stress");
}

#[test]
fn heap_and_roots_stay_bounded() {
    // One page whose timers keep allocating: the live heap after each
    // quiescent collection must not grow with the number of tasks run.
    let mut page = Page::new(PageOptions {
        url: "https://site.test/".into(),
        ..PageOptions::default()
    });
    page.set_step_limit(Some(500_000_000));
    page.load(
        "<body><script>
        // (The entries of the requests are kept, up to a limit.)
        performance.setResourceTimingBufferSize(0);
        let ticks = 0;
        const tick = () => {
          ticks++;
          const d = document.createElement('div');
          d.addEventListener('click', () => {});
          document.body.append(d);
          d.remove();
          fetch('/x').catch(() => {});
          new Headers({ a: 'b' });
          Promise.resolve([ticks]).then((v) => v);
          new MutationObserver(() => {}).observe(document.createElement('i'), { attributes: true });
          new MutationObserver(() => {}).observe(d, { childList: true });
          setTimeout(tick, 1);
        };
        tick();
        </script>",
        0.0,
    );
    let mut samples = Vec::new();
    for _ in 0..8 {
        let t = page.time() + 250.0;
        page.run_virtual(t);
        page.set_time(t);
        page.collect_garbage();
        let (live, roots) = page.with_vm(|vm| (vm.heap_live(), vm.root_stack_mark()));
        let nodes = page.with_dom(|d, _| d.all_nodes().count());
        samples.push((live, roots, nodes));
    }
    eprintln!("timer churn (live cells, temp roots, DOM nodes) per 250 ms: {samples:?}");
    let (first, last) = (samples[1], samples[samples.len() - 1]);
    assert!(
        last.0 <= first.0 + first.0 / 50,
        "the heap grows with tasks: {samples:?}"
    );
    assert_eq!(first.1, last.1, "temporary roots grow: {samples:?}");
    assert_eq!(first.2, last.2, "DOM nodes leak: {samples:?}");
}

/// Answers every fetch later (records the ids).
#[derive(Debug, Default)]
struct LateHost {
    pending: Rc<RefCell<Vec<(FetchId, String)>>>,
}

impl Host for LateHost {
    fn fetch(&mut self, url: &str, id: FetchId) -> FetchResponse {
        self.pending.borrow_mut().push((id, url.to_owned()));
        FetchResponse::Pending(id)
    }
}

#[test]
fn pending_script_elements_outlive_collections() {
    // A dynamically inserted external script that is removed from the
    // document before its source arrives is only referenced by the
    // loader's queue (a bare node id in Rust state): collections, including
    // quiescent ones that reclaim DOM nodes, must keep it, and it still runs.
    for stress in [false, true] {
        let pending = Rc::new(RefCell::new(Vec::new()));
        let mut page = Page::new(PageOptions {
            url: "https://site.test/".into(),
            host: Box::new(LateHost {
                pending: pending.clone(),
            }),
            ..PageOptions::default()
        });
        page.set_step_limit(Some(500_000_000));
        page.with_vm(|vm| vm.set_gc_stress(stress));
        page.load(
            "<body><script>
            (() => {
              const s = document.createElement('script');
              s.src = '/late.js';
              s.onload = () => console.log('late loaded');
              document.body.append(s);
              s.remove();
            })();
            </script>",
            100.0,
        );
        page.collect_garbage();
        page.collect_garbage();
        let requests: Vec<(FetchId, String)> = pending.borrow().clone();
        for (id, url) in requests {
            assert!(url.ends_with("/late.js"), "{url}");
            page.fetch_complete(id, Some("console.log('late ran')".into()));
        }
        page.run_virtual(page.time() + 100.0);
        let log: Vec<String> = page
            .take_console()
            .into_iter()
            .filter(|m| m.level == "log")
            .map(|m| m.text)
            .collect();
        assert_eq!(log, ["late ran", "late loaded"], "stress {stress}");
    }
}

/// The periodic collection between tasks (the one that reclaims DOM nodes)
/// is skipped while scripts allocate little; it runs once minor
/// collections promoted (scripts kept) half as many cells as the last full
/// collection left, while short-lived garbage is left to them; and it runs
/// anyway after enough tasks. Without generational collection it runs once
/// scripts allocated as much as the live heap.
#[test]
fn periodic_collections_follow_allocation() {
    for generational in [true, false] {
        let mut page = Page::new(PageOptions {
            url: "https://site.test/".into(),
            ..PageOptions::default()
        });
        page.with_vm(|vm| vm.set_gc_generational(generational));
        page.feed(
            "<!doctype html><script>\
             window.kept = [];\
             window.queue = function (n, cells, keep) {\
               for (let i = 0; i < n; i++) setTimeout(function () {\
                 let a = []; for (let j = 0; j < cells; j++) a.push({ j });\
                 if (keep) kept.push(a);\
               }, 0);\
             };</script>",
        );
        page.finish();
        if generational {
            // A large heap (as on real pages), so that the nursery is a
            // small part of it.
            page.eval("queue(1, 300000, true)").unwrap();
        }
        page.run_virtual(10.0);
        page.collect_garbage();
        let fulls = |page: &mut Page| page.with_vm(|vm| vm.heap_stats().full_collections);
        let live = page.with_vm(|vm| vm.heap_live());

        // 200 tasks that allocate almost nothing: no collection.
        let g0 = fulls(&mut page);
        let all0 = page.with_vm(|vm| vm.heap_collections());
        page.eval("queue(200, 0, false)").unwrap();
        page.run_virtual(20.0);
        assert_eq!(fulls(&mut page), g0, "idle tasks do not collect");
        assert_eq!(page.with_vm(|vm| vm.heap_collections()), all0);

        let per_task = live * 5 / 4 / 100 + 1;
        if generational {
            // About 1.25 times the live heap of garbage over 100 tasks: the
            // VM's minor collections reclaim it, no full collection runs.
            page.eval(&format!("queue(100, {per_task}, false)"))
                .unwrap();
            page.run_virtual(30.0);
            assert_eq!(fulls(&mut page), g0, "garbage is left to minor collections");
            let s = page.with_vm(|vm| vm.heap_stats());
            assert!(s.minor_collections > 0, "{s:?}");
            // The same amount kept: minor collections promote it and the
            // periodic collection runs.
            page.eval(&format!("queue(100, {per_task}, true)")).unwrap();
            page.run_virtual(40.0);
            assert!(fulls(&mut page) > g0, "promoted cells collect");
        } else {
            // About 1.25 times the live heap over 100 tasks (below the VM's
            // own threshold of twice the live heap): the periodic
            // collection runs.
            page.eval(&format!("queue(100, {per_task}, false)"))
                .unwrap();
            page.run_virtual(30.0);
            assert!(fulls(&mut page) > g0, "allocating tasks collect");
        }

        // Many idle tasks still collect eventually.
        page.collect_garbage();
        let g1 = fulls(&mut page);
        page.eval("queue(1100, 0, false)").unwrap();
        page.run_virtual(50.0);
        assert!(fulls(&mut page) > g1, "a collection runs after 1024 tasks");
    }
}
