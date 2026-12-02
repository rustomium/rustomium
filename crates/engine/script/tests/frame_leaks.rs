//! Discarded frames leave nothing behind: pages that create and remove (or
//! navigate) iframes in a loop return to the same JS heap, realm count and
//! DOM arena after a full collection, whatever the frames' documents did
//! (custom elements, listeners, timers, observers, pending fetches, nested
//! frames, workers).
//!
//! When a realm stays alive the failure message contains its retaining
//! path (`Vm::detached_realms_report`).

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use rustomium_script::workers::MemoryEnvironment;
use rustomium_script::{FetchId, FetchResponse, Host, NetRequest, Page, PageOptions, ViewHost};

const ORIGIN: &str = "https://a.test";

#[derive(Debug, Default)]
struct MapHost {
    files: HashMap<String, String>,
}

impl Host for MapHost {
    fn fetch(&mut self, url: &str, id: FetchId) -> FetchResponse {
        // Never answered: a fetch still pending when its frame goes away.
        if url.contains("/slow") {
            return FetchResponse::Pending(id);
        }
        match self.files.iter().find(|(k, _)| url.ends_with(k.as_str())) {
            Some((_, v)) => FetchResponse::Ready(v.clone()),
            None => FetchResponse::Failed,
        }
    }

    fn fetch_sync(&mut self, url: &str) -> Option<String> {
        self.files
            .iter()
            .find(|(k, _)| url.ends_with(k.as_str()))
            .map(|(_, v)| v.clone())
    }
}

/// Accepts the page's network requests and never answers them.
#[derive(Debug, Default)]
struct SilentNetwork {
    requests: Cell<usize>,
}

impl ViewHost for SilentNetwork {
    fn net_request(&self, _id: u64, _request: NetRequest) -> bool {
        self.requests.set(self.requests.get() + 1);
        true
    }
}

/// The parent page: `removeCycle(n)` creates a frame showing `/app.html`,
/// removes it a little after it reported `ready`, `n` times in a row;
/// `navigateCycle(n)` navigates one frame `n` times and removes it (as
/// Speedometer does with its suites).
const PARENT: &str = r#"<body><script>
  window.loads = 0;
  window.onready = null;
  addEventListener('message', (e) => {
    if (e.data !== 'ready') return;
    window.loads++;
    const f = window.onready; window.onready = null;
    if (f) setTimeout(f, 30);
  });
  function removeCycle(n) {
    let i = 0;
    const next = () => {
      const f = document.createElement('iframe');
      document.body.appendChild(f);
      window.onready = () => { f.remove(); if (++i < n) next(); };
      f.src = '/app.html?r' + i;
    };
    next();
  }
  function navigateCycle(n) {
    const f = document.createElement('iframe');
    document.body.appendChild(f);
    let i = 0;
    const next = () => {
      window.onready = () => { if (++i < n) next(); else f.remove(); };
      f.src = '/app.html?n' + i;
    };
    next();
  }
</script>"#;

struct Sample {
    live: usize,
    nodes: usize,
    realms: usize,
}

/// Runs `rounds` rounds of `script` (which starts frame cycles that end
/// with `loads_per_round` more `ready` messages) and samples the heap
/// after each.
fn run_rounds(
    files: &[(&str, &str)],
    worker_files: &[(&str, &str)],
    script: &str,
    loads_per_round: usize,
    rounds: usize,
) -> (Page, Vec<Sample>) {
    let mut p = Page::new(PageOptions {
        url: format!("{ORIGIN}/"),
        host: Box::new(MapHost {
            files: files
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        }),
        view: Some(Rc::new(SilentNetwork::default()) as Rc<dyn ViewHost>),
        ..PageOptions::default()
    });
    p.set_step_limit(Some(200_000_000));
    p.set_agent_wait_limit(Duration::from_secs(3));
    let env = Arc::new(MemoryEnvironment::new());
    for (path, body) in worker_files {
        env.insert(
            &format!("{ORIGIN}/{path}"),
            "text/javascript",
            body.as_bytes(),
        );
    }
    p.set_worker_environment(Some(env));
    p.load(PARENT, 1000.0);
    p.run_until_idle();
    let mut clock = 1000.0;
    let mut samples = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for round in 0..rounds {
        p.eval(script).unwrap();
        let want = (round + 1) * loads_per_round;
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            clock += 100.0;
            p.run_virtual(clock);
            p.eval("console.log('loads ' + loads + ' ' + (onready === null))")
                .unwrap();
            let console = p.take_console();
            let done = console
                .iter()
                .any(|m| m.text == format!("loads {want} true"));
            seen.extend(
                console
                    .into_iter()
                    .map(|m| m.text)
                    .filter(|t| !t.starts_with("loads ")),
            );
            if done {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "round {round}: the frames did not finish: {seen:?}"
            );
            p.agent().inbox.wait(Some(Duration::from_millis(5)));
        }
        // Let the last removal's tasks run.
        for _ in 0..5 {
            clock += 100.0;
            p.run_virtual(clock);
        }
        p.run_until_idle();
        p.collect_garbage();
        p.collect_garbage();
        let s = Sample {
            live: p.with_vm(|vm| vm.heap_stats().live),
            nodes: p.with_dom(|d, _| d.len()),
            realms: p.with_vm(|vm| vm.live_realm_count()),
        };
        // The retention walk reaches exactly the cells the collection kept
        // (wrappers report their nodes from their payload; the hooks mark
        // the wrappers of the node roots themselves), and it disturbs
        // nothing: the next collection frees no more and no less.
        let reached = p.with_vm(|vm| vm.retention().cell_count());
        assert_eq!(
            reached, s.live,
            "round {round}: the walk and the collector differ"
        );
        p.collect_garbage();
        assert_eq!(
            p.with_vm(|vm| vm.heap_stats().live),
            s.live,
            "round {round}"
        );
        assert_eq!(p.with_dom(|d, _| d.len()), s.nodes, "round {round}");
        eprintln!(
            "round {round}: live cells {}, DOM nodes {}, realms {}",
            s.live, s.nodes, s.realms
        );
        samples.push(s);
    }
    (p, samples)
}

/// Asserts that the heap after the last round is the heap after the
/// second one (the first round warms caches up).
fn assert_flat(mut p: Page, samples: &[Sample]) {
    let series: Vec<(usize, usize, usize)> = samples
        .iter()
        .map(|s| (s.live, s.nodes, s.realms))
        .collect();
    let (a, b) = (&samples[1], &samples[samples.len() - 1]);
    let report = p.with_vm(|vm| vm.detached_realms_report(&|_| false));
    assert!(b.realms == 1, "realms accumulate: {series:?}\n{report}");
    assert!(
        b.nodes <= a.nodes + 20,
        "DOM nodes accumulate: {series:?}\n{report}"
    );
    assert!(
        b.live <= a.live + a.live / 50 + 200,
        "JS heap accumulates: {series:?}\n{report}"
    );
}

fn check(app: &str) {
    check_with(&[("/app.html", app)], &[]);
}

fn check_with(files: &[(&str, &str)], worker_files: &[(&str, &str)]) {
    let mut all: Vec<(&str, &str)> = files.to_vec();
    // Every `/app.html?…` URL shows the app.
    let app = files[0].1;
    for q in ["?r0", "?r1", "?r2", "?n0", "?n1", "?n2"] {
        all.push((Box::leak(format!("/app.html{q}").into_boxed_str()), app));
    }
    let (p, samples) = run_rounds(&all, worker_files, "removeCycle(3);", 3, 5);
    assert_flat(p, &samples);
    let (p, samples) = run_rounds(&all, worker_files, "navigateCycle(3);", 3, 5);
    assert_flat(p, &samples);
}

#[test]
fn plain_frames_are_released() {
    check(
        r#"<!doctype html><title>app</title><ul id=list></ul><script>
        window.cache = [];
        for (let i = 0; i < 50; i++) {
          const li = document.createElement('li');
          li.textContent = 'item ' + i;
          list.appendChild(li);
          window.cache.push({ i, li, data: new Array(20).fill(i) });
        }
        parent.postMessage('ready', '*');
      </script>"#,
    );
}

/// Definitions, `whenDefined()` promises that never resolve, upgraded
/// elements with shadow trees and `ElementInternals`, and elements held
/// by reaction callbacks (TodoMVC-WebComponents and TodoMVC-Lit kept one
/// realm per Speedometer suite run alive through their definitions'
/// registry).
#[test]
fn frames_with_custom_elements_are_released() {
    check(
        r#"<!doctype html><title>ce</title><x-list id=l></x-list><x-item></x-item><script>
        const log = [];
        class Item extends HTMLElement {
          static formAssociated = true;
          static observedAttributes = ['done'];
          constructor() {
            super();
            this.internals = this.attachInternals();
            this.attachShadow({ mode: 'open' }).innerHTML = '<slot></slot><b>x</b>';
          }
          connectedCallback() { log.push(this); }
          disconnectedCallback() { log.push('gone'); }
          attributeChangedCallback(n, o, v) { log.push([n, o, v]); }
        }
        class List extends HTMLElement {
          constructor() { super(); this.items = []; }
          connectedCallback() {
            for (let i = 0; i < 20; i++) {
              const it = document.createElement('x-item');
              it.setAttribute('done', i % 2);
              this.appendChild(it);
              this.items.push(it);
            }
          }
        }
        customElements.define('x-item', Item);
        customElements.define('x-list', List);
        window.pending = customElements.whenDefined('x-never').then(() => log.push('never'));
        customElements.whenDefined('x-item').then((c) => log.push(c));
        // Elements that are no longer in the document, and a registry
        // lookup from a late task.
        const loose = new Item();
        l.firstChild.remove();
        setTimeout(() => { log.push(customElements.get('x-item')); }, 10000);
        parent.postMessage('ready', '*');
      </script>"#,
    );
}

/// What a page leaves registered with the embedder: listeners, timers,
/// intervals, animation frame callbacks, the three observers, message
/// channels, broadcast channels, performance entries, fetches that are
/// never answered, promises that never settle.
#[test]
fn frames_with_registrations_are_released() {
    check(
        r#"<!doctype html><title>reg</title><div id=box style="width:10px;height:10px"></div><script>
        window.keep = [];
        const box = document.getElementById('box');
        for (const type of ['click', 'keydown', 'scroll', 'resize', 'message', 'visibilitychange',
                            'pagehide', 'unload', 'beforeunload', 'hashchange', 'popstate', 'storage']) {
          window.addEventListener(type, (e) => keep.push(e));
          document.addEventListener(type, (e) => keep.push(e), { capture: true });
          box.addEventListener(type, (e) => keep.push(e), { passive: true });
        }
        setInterval(() => keep.push(document.createElement('p')), 7);
        setTimeout(() => keep.push('late'), 1e7);
        const raf = () => { keep.push(1); requestAnimationFrame(raf); };
        requestAnimationFrame(raf);
        if (window.requestIdleCallback) requestIdleCallback(() => keep.push('idle'));
        new MutationObserver((r) => keep.push(r)).observe(document, { childList: true, subtree: true, attributes: true });
        new ResizeObserver((r) => keep.push(r)).observe(box);
        new IntersectionObserver((r) => keep.push(r)).observe(box);
        if (window.PerformanceObserver) {
          try { new PerformanceObserver((l) => keep.push(l)).observe({ entryTypes: ['mark', 'measure'] }); } catch (e) {}
        }
        performance.mark('a'); performance.mark('b'); performance.measure('m', 'a', 'b');
        const mc = new MessageChannel();
        mc.port1.onmessage = (e) => keep.push(e);
        mc.port2.postMessage({ big: new Array(100).fill('x') });
        mc.port2.start();
        const bc = new BroadcastChannel('frames');
        bc.onmessage = (e) => keep.push(e);
        bc.postMessage('hello');
        fetch('/slow.json').then((r) => keep.push(r), (e) => keep.push(e));
        const xhr = new XMLHttpRequest();
        xhr.onload = xhr.onerror = () => keep.push(xhr);
        xhr.open('GET', '/slow.txt'); xhr.send();
        new Promise((resolve) => { window.never = resolve; }).then(() => keep.push('never'));
        (async () => { await new Promise(() => {}); keep.push('unreachable'); })();
        box.setAttribute('data-x', '1');
        document.body.appendChild(document.createElement('span'));
        const img = new Image(); img.onload = img.onerror = () => keep.push(img); img.src = '/slow.png';
        matchMedia('(min-width: 100px)').addEventListener('change', (e) => keep.push(e));
        history.pushState({ a: 1 }, '', '#x');
        console.log({ kept: keep });
        parent.postMessage('ready', '*');
      </script>"#,
    );
}

/// Frames inside the frame (srcdoc, src, a grandchild), which talk to
/// their parents and hold each other's windows and documents.
#[test]
fn nested_frames_are_released() {
    let inner = r#"<!doctype html><title>inner</title><p id=p>inner</p><script>
        window.data = new Array(200).fill({ a: 1 });
        setInterval(() => parent.postMessage('tick', '*'), 5);
        addEventListener('message', (e) => { window.last = e; });
        window.top_ = top; window.parent_ = parent; window.parentDoc = parent.document;
        const f = document.createElement('iframe');
        f.srcdoc = '<p>grandchild</p><script>parent.kid = window; window.up = parent.parent;<\/script>';
        document.body.appendChild(f);
        parent.innerReady();
      </script>"#;
    // (The frames are made by script: a parsed frame's document runs
    // before the scripts of the document that contains it here.)
    let app = r#"<!doctype html><title>outer</title><script>
        window.frames_ = [];
        let n = 0;
        window.innerReady = () => { if (++n === 2) parent.postMessage('ready', '*'); };
        addEventListener('message', (e) => { window.lastTick = e.source; });
        const a = document.createElement('iframe');
        const b = document.createElement('iframe');
        document.documentElement.append(a, b);
        a.src = '/inner.html';
        b.srcdoc = '<script>parent.fromSrcdoc = window; parent.innerReady();<\/script>';
        window.frames_.push(a.contentWindow, b.contentWindow, a.contentDocument);
        a.contentWindow.addEventListener('message', () => {});
      </script>"#;
    check_with(&[("/app.html", app), ("/inner.html", inner)], &[]);
}

/// Dedicated workers (running, with pending messages), their ports and
/// object URLs.
#[test]
fn frames_with_workers_are_released() {
    let app = r#"<!doctype html><title>workers</title><script>
        window.got = [];
        const w = new Worker('/w.js');
        w.onmessage = (e) => { got.push(e.data); if (got.length === 1) parent.postMessage('ready', '*'); };
        w.onerror = (e) => got.push(e);
        w.postMessage(21);
        const idle = new Worker('/w.js');
        idle.addEventListener('message', (e) => got.push(e));
        const mc = new MessageChannel();
        w.postMessage('port', [mc.port2]);
        mc.port1.onmessage = (e) => got.push(e);
        const url = URL.createObjectURL(new Blob(['postMessage(1)'], { type: 'text/javascript' }));
        window.blobWorker = new Worker(url);
      </script>"#;
    check_with(
        &[("/app.html", app)],
        &[(
            "w.js",
            "onmessage = (e) => { if (typeof e.data === 'number') { postMessage(e.data * 2); setInterval(() => postMessage('tick'), 3); } };",
        )],
    );
}

/// A discarded window whose code still runs (another window kept one of
/// its functions) and registers things then: nothing it registers stays
/// once the function is dropped.
#[test]
fn late_registrations_of_a_discarded_window_are_released() {
    let app = r#"<!doctype html><title>late</title><x-a></x-a><script>
        customElements.define('x-a', class extends HTMLElement {});
        parent.late = () => {
          const out = [typeof customElements.get('x-a'), customElements === window.customElements];
          try { customElements.define('x-late', class extends HTMLElement {}); } catch (e) { out.push(e.name); }
          customElements.whenDefined('x-other').then(() => {});
          out.push(typeof customElements.get('x-late'));
          const el = document.createElement('x-b');
          new MutationObserver(() => {}).observe(el, { attributes: true });
          el.setAttribute('a', 1);
          return out.join();
        };
        parent.postMessage('ready', '*');
      </script>"#;
    let files = [("/app.html?r0", app)];
    let (mut p, samples) = run_rounds(
        &files,
        &[],
        "{ const before = window.late; window.late = null;
           if (before) console.log('late: ' + before());
           removeCycle(1); }",
        1,
        6,
    );
    // The last frame's function is still held: its realm lives until the
    // function is dropped.
    assert_eq!(samples[5].realms, 2);
    p.eval("console.log('late: ' + late()); late = null;")
        .unwrap();
    let log: Vec<String> = p.take_console().into_iter().map(|m| m.text).collect();
    assert!(
        log.iter().any(|l| l.starts_with("late: ")),
        "the discarded window's function ran: {log:?}"
    );
    p.run_until_idle();
    p.collect_garbage();
    p.collect_garbage();
    let report = p.with_vm(|vm| vm.detached_realms_report(&|_| false));
    assert_eq!(p.with_vm(|vm| vm.live_realm_count()), 1, "{report}");
    assert!(
        samples[5].live <= samples[2].live + samples[2].live / 50 + 200,
        "JS heap accumulates: {:?}",
        samples.iter().map(|s| s.live).collect::<Vec<_>>()
    );
}

/// The observers a discarded frame's page left registered do not keep its
/// realm through collections that run inside scripts (not at a quiescent
/// point), which keep every observer of a window's document: the frame's
/// document is in no window any more. Observers of the page's own
/// document, and of a document a script still holds, stay.
#[test]
fn observers_of_a_discarded_frame_do_not_survive_collections_inside_scripts() {
    let app = r#"<!doctype html><title>observed</title><div id=box></div><script>
        const box = document.getElementById('box');
        new MutationObserver(() => {}).observe(document, { childList: true, subtree: true });
        new ResizeObserver(() => {}).observe(box);
        new IntersectionObserver(() => {}).observe(box);
        parent.postMessage('ready', '*');
      </script>"#;
    let files = [("/app.html?r0", app)];
    let (mut p, _) = run_rounds(&files, &[], "0", 0, 1);
    p.eval(
        "window.seen = [];
         new MutationObserver((r) => seen.push('page ' + r.length)).observe(document.body, { childList: true });
         window.other = document.implementation.createHTMLDocument('other');
         new MutationObserver((r) => seen.push('other ' + r.length)).observe(other.body, { childList: true });
         removeCycle(1);",
    )
    .unwrap();
    let mut clock = 2000.0;
    for _ in 0..10 {
        clock += 100.0;
        p.run_virtual(clock);
    }
    p.run_until_idle();
    // As inside a script: not quiescent, DOM nodes are not reclaimed.
    p.with_vm(|vm| vm.collect_garbage());
    let report = p.with_vm(|vm| vm.detached_realms_report(&|_| false));
    assert_eq!(p.with_vm(|vm| vm.live_realm_count()), 1, "{report}");
    p.eval(
        "document.body.appendChild(document.createElement('i'));
         other.body.appendChild(other.createElement('i'));",
    )
    .unwrap();
    p.run_until_idle();
    p.eval("console.log(seen.join())").unwrap();
    let log: Vec<String> = p.take_console().into_iter().map(|m| m.text).collect();
    // (The page's observer also saw the frame come and go.)
    assert!(log.iter().any(|l| l.ends_with("page 1,other 1")), "{log:?}");
}

/// `ElementInternals` and custom element state under DOM (minor)
/// collections, now that neither the elements with internals nor their
/// internals objects are roots: an element in the document keeps its
/// wrapper's state and refuses a second `attachInternals()`; an internals
/// object alone keeps its element; an element parsed before its
/// definition is upgraded after collections; elements nothing refers to
/// are freed.
#[test]
fn internals_and_custom_element_state_survive_dom_collections() {
    for verify in [false, true] {
        let mut p = Page::new(PageOptions {
            url: format!("{ORIGIN}/"),
            ..PageOptions::default()
        });
        p.set_step_limit(Some(200_000_000));
        p.set_dom_gc_verify(verify);
        p.load(
            r#"<body><x-late id=late></x-late><form id=f></form><script>
              class XI extends HTMLElement {
                static formAssociated = true;
                constructor() { super(); this.secret = { n: 42 }; this.internals_ = this.attachInternals(); }
              }
              customElements.define('x-i', XI);
              // In the document; no script reference to it or its internals.
              (() => { const e = new XI(); e.id = 'kept'; f.appendChild(e); e.internals_.setFormValue('v'); })();
              // Only the internals object is referenced.
              window.alone = (() => {
                const e = new XI(); e.id = 'alone';
                e.appendChild(document.createElement('b'));
                const i = e.internals_; e.internals_ = null; return i;
              })();
              // Referenced by nothing.
              (() => { for (let i = 0; i < 50; i++) { const e = new XI(); e.appendChild(document.createElement('u')); } })();
            </script>"#,
            1000.0,
        );
        p.run_until_idle();
        let before = p.with_dom(|d, _| d.len());
        for _ in 0..3 {
            p.collect_dom_garbage();
            p.with_vm(|vm| vm.collect_garbage_of(oxide_js::vm::vm::CollectionKind::Minor));
        }
        p.collect_garbage();
        p.collect_dom_garbage();
        let after = p.with_dom(|d, _| d.len());
        // The 50 unreferenced elements and their children are gone (they
        // may have gone before `before` when collections are forced).
        assert!(
            after <= before && after < 40,
            "verify {verify}: {before} -> {after}"
        );
        p.eval(
            r#"const out = [];
               const k = document.getElementById('kept');
               out.push(k instanceof XI, k.secret.n, k.internals_.form === f, k.internals_ instanceof ElementInternals);
               try { k.attachInternals(); out.push('attached twice'); } catch (e) { out.push(e.name); }
               out.push(alone.form === null, typeof alone.setFormValue, alone.willValidate);
               class Late extends HTMLElement { constructor() { super(); this.upgraded = true; } }
               customElements.define('x-late', Late);
               out.push(document.getElementById('late').upgraded, late instanceof Late);
               console.log(out.join());"#,
        )
        .unwrap();
        let log: Vec<String> = p.take_console().into_iter().map(|m| m.text).collect();
        assert_eq!(
            log,
            ["true,42,true,true,NotSupportedError,true,function,true,true,true"],
            "verify {verify}"
        );
        p.eval("alone = null").unwrap();
        p.collect_garbage();
        assert!(p.with_dom(|d, _| d.len()) < after, "verify {verify}");
    }
}
