//! Nested browsing contexts: frame documents with scripts, load events,
//! `postMessage`, cross-origin restrictions and `sandbox`.

use std::collections::HashMap;

use rustomium_script::{FetchId, FetchResponse, Host, Page, PageOptions};

#[derive(Debug, Default)]
struct MapHost {
    files: HashMap<String, String>,
    /// Frame documents delivered later (`Pending`).
    deferred: Vec<String>,
}

impl Host for MapHost {
    fn fetch(&mut self, url: &str, id: FetchId) -> FetchResponse {
        if self.deferred.iter().any(|p| url.ends_with(p.as_str())) {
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

fn page(url: &str, files: &[(&str, &str)], deferred: &[&str]) -> Page {
    let mut p = Page::new(PageOptions {
        url: url.into(),
        host: Box::new(MapHost {
            files: files
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            deferred: deferred.iter().map(|s| (*s).to_owned()).collect(),
        }),
        ..PageOptions::default()
    });
    p.set_step_limit(Some(50_000_000));
    p
}

fn log(page: &mut Page) -> Vec<String> {
    page.take_console()
        .into_iter()
        .filter(|m| m.level == "log" || m.level == "error")
        .map(|m| m.text)
        .collect()
}

/// `performance.timeOrigin` is the Unix time of the browsing context's
/// creation (high resolution, constant); a frame's is not before its
/// parent's, and `timeOrigin + now()` is about `Date.now()`.
#[test]
fn performance_time_origin_is_unix_time_of_the_browsing_context() {
    let mut p = page("https://a.test/", &[], &[]);
    p.load(
        r#"<!doctype html>
        <script>
          const t0 = performance.timeOrigin;
          console.log('top', t0 > 1.6e12, t0 === performance.timeOrigin, performance.toJSON().timeOrigin === t0,
            Math.abs(t0 + performance.now() - Date.now()) < 1000);
        </script>
        <iframe id=f srcdoc="<script>
            const p = parent.performance.timeOrigin, t = performance.timeOrigin;
            parent.console.log('frame', t >= p, t - p < 1000, Math.abs(t + performance.now() - Date.now()) < 1000);
          </script>"></iframe>"#,
        1000.0,
    );
    assert_eq!(
        log(&mut p),
        ["top true true true true", "frame true true true"]
    );
}

/// A frame's `requestAnimationFrame` callbacks get the frame's start time
/// on the frame's own clock (its time origin is when it was created), as
/// its `performance.now()` does: the top document's time stamp minus the
/// frame's origin.
#[test]
fn animation_frame_time_stamps_are_relative_to_each_document() {
    let mut p = page("https://a.test/", &[], &[]);
    p.load(
        r#"<!doctype html>
        <script>
          setTimeout(() => {
            const f = document.createElement('iframe');
            f.srcdoc = `<script>
              requestAnimationFrame(t => parent.console.log('frame', t <= performance.now(),
                Math.abs(performance.now() - t - parent.behind) < 5, performance.timeOrigin > parent.performance.timeOrigin + 200));
            <\/script>`;
            document.body.appendChild(f);
          }, 300);
          requestAnimationFrame(function wait(t) {
            if (!frames[0] || !frames[0].document.scripts.length) { requestAnimationFrame(wait); return; }
            // How far the clock is past the frame's start (both documents
            // see the same).
            window.behind = performance.now() - t;
            console.log('top', t <= performance.now(), t > 300);
          });
        </script>"#,
        1000.0,
    );
    let now = p.time();
    p.run_animation_frame(now + 16.0);
    p.run_animation_frame(now + 32.0);
    assert_eq!(log(&mut p), ["top true true", "frame true true true"]);
}

#[test]
fn srcdoc_scripts_run_in_the_frame_realm_and_post_messages() {
    let mut p = page("https://a.test/", &[], &[]);
    p.load(
        r#"<!doctype html>
        <iframe id=f name=kid srcdoc="<script>
            window.x = 1;
            parent.postMessage({hello: 'from child', n: [1, 2]}, '*');
            addEventListener('message', (e) => {
              parent.console.log('child got ' + e.data + ' from ' + e.origin + ' ' + (e.source === parent));
            });
            document.body.textContent = 'child body';
          </script>"></iframe>
        <script>
          addEventListener('message', (e) => {
            console.log('parent got ' + e.data.hello + ' ' + e.data.n.length + ' ' + e.origin + ' ' +
              (e.source === f.contentWindow) + ' ' + (e instanceof MessageEvent) + ' ' + e.isTrusted);
            e.source.postMessage('reply', '*');
          });
          f.addEventListener('load', () => {
            const w = f.contentWindow;
            console.log('load', w.x, typeof w.Array, w.Array !== Array, f.contentDocument.body.textContent,
              w.parent === window, w.top === window, w.frameElement === f, window.frames[0] === w,
              window.length, window.kid === w, w.name, w.document === f.contentDocument);
          });
        </script>"#,
        1000.0,
    );
    assert_eq!(
        log(&mut p),
        [
            "load 1 function true child body true true true true 1 true kid true",
            "parent got from child 2 https://a.test true true true",
            "child got reply from https://a.test true",
        ]
    );
}

#[test]
fn src_frames_load_asynchronously_and_cross_origin_access_is_restricted() {
    let mut p = page(
        "https://a.test/",
        &[
            (
                "/same.html",
                "<script>window.secret = 42; parent.console.log('same loaded ' + location.href);</script>",
            ),
            (
                "/other.html",
                "<script>parent.postMessage('hi from ' + location.origin, 'https://a.test');\
                 try { parent.document; } catch (e) { parent.postMessage('parent blocked ' + e.name, '*'); }\
                 parent.postMessage('lost', 'https://elsewhere.test');</script>",
            ),
        ],
        &[],
    );
    p.load(
        r#"<!doctype html>
        <iframe id=a src="/same.html"></iframe>
        <iframe id=b src="https://b.test/other.html"></iframe>
        <script>
          addEventListener('message', (e) => console.log('message ' + e.data + ' origin=' + e.origin));
          onload = () => {
            console.log('same', a.contentWindow.secret, a.contentDocument !== null);
            const w = b.contentWindow;
            console.log('cross', b.contentDocument, typeof w.postMessage, w.length, w.top === window, w.window === w);
            for (const k of ['document', 'secret', 'alert']) {
              try { w[k]; console.log('leak', k); } catch (e) { console.log('blocked', k, e.name); }
            }
            try { w.foo = 1; } catch (e) { console.log('set blocked', e.name); }
            try { w.location.href; } catch (e) { console.log('location blocked', e.name); }
          };
        </script>"#,
        1000.0,
    );
    assert_eq!(
        log(&mut p),
        [
            "same loaded https://a.test/same.html",
            "same 42 true",
            "cross null function 0 true true",
            "blocked document SecurityError",
            "blocked secret SecurityError",
            "blocked alert SecurityError",
            "set blocked SecurityError",
            "location blocked SecurityError",
            "message hi from https://b.test origin=https://b.test",
            "message parent blocked SecurityError origin=https://b.test",
        ]
    );
}

#[test]
fn cross_origin_windows_expose_child_frames_by_name() {
    // reCAPTCHA's challenge frame finds its sibling anchor frame (same
    // origin, www.google.com) through the cross-origin embedding page as
    // `parent.frames[name]`.
    let mut p = page(
        "https://a.test/",
        &[
            ("/anchor.html", "<script>window.secret = 7;</script>"),
            (
                "/challenge.html",
                "<script>onmessage = () => {                 const out = [];                 const s = parent.frames['anchor-1'];                 out.push(s === parent[0], s.secret, 'anchor-1' in parent, parent['anchor-1'] === s);                 try { parent.nope; out.push('leak'); } catch (e) { out.push(e.name); }                 parent.postMessage(out.join(' '), '*');                 };</script>",
            ),
        ],
        &[],
    );
    p.load(
        r#"<!doctype html>
        <iframe name="anchor-1" src="https://b.test/anchor.html"></iframe>
        <iframe id=c src="https://b.test/challenge.html"></iframe>
        <script>
          addEventListener('message', (e) => console.log(e.data));
          onload = () => c.contentWindow.postMessage('go', '*');
        </script>"#,
        1000.0,
    );
    assert_eq!(log(&mut p), ["true 7 true true SecurityError"]);
}

#[test]
fn deferred_frame_documents_and_navigation() {
    let mut p = page(
        "https://a.test/",
        &[
            (
                "/one.html",
                "<title>one</title><script>parent.console.log('one ran')</script>",
            ),
            (
                "/two.html",
                "<title>two</title><script>parent.console.log('two ran')</script>",
            ),
        ],
        &["/one.html"],
    );
    p.load(
        r#"<iframe id=f src="one.html"></iframe>
        <script>
          let loads = 0;
          f.onload = () => {
            loads++;
            console.log('load ' + loads + ' ' + f.contentDocument.title);
            if (loads === 1) f.src = 'two.html';
          };
        </script>"#,
        1000.0,
    );
    // one.html is still in flight; the page's own load waits for nothing.
    assert!(log(&mut p).is_empty());
    p.fetch_complete(
        FetchId(1),
        Some("<title>one</title><script>parent.console.log('one ran')</script>".into()),
    );
    p.run_virtual(1000.0);
    assert_eq!(
        log(&mut p),
        ["one ran", "load 1 one", "two ran", "load 2 two"]
    );
}

#[test]
fn sandboxed_frames() {
    let mut p = page("https://a.test/", &[], &[]);
    p.load(
        r#"<iframe id=n sandbox srcdoc="<script>parent.console.log('must not run')</script><p>static</p>"></iframe>
        <iframe id=s sandbox="allow-scripts" srcdoc="<script>
            try { parent.document; } catch (e) { parent.postMessage('opaque ' + e.name + ' ' + origin, '*'); }
          </script>"></iframe>
        <iframe id=o sandbox="allow-scripts allow-same-origin" srcdoc="<script>parent.console.log('same-origin sandbox ' + origin)</script>"></iframe>
        <script>
          addEventListener('message', (e) => console.log(e.data + ' from ' + e.origin));
          onload = () => console.log(n.contentDocument, s.contentDocument, o.contentDocument.body.textContent === '');
        </script>"#,
        1000.0,
    );
    assert_eq!(
        log(&mut p),
        [
            "same-origin sandbox https://a.test",
            "null null true",
            "opaque SecurityError null from null",
        ]
    );
}

#[test]
fn structured_clone_and_nesting_limits() {
    let mut p = page("https://a.test/", &[], &[]);
    p.load(
        r#"<script>
          const o = { a: [1, 'x', new Date(5)], m: new Map([[1, 'one']]), s: new Set([2]), b: new Uint8Array([7, 8]) };
          o.self = o;
          const c = structuredClone(o);
          console.log(c !== o, c.self === c, c.a[2].getTime(), c.m.get(1), c.s.has(2), c.b[1], c.b instanceof Uint8Array);
          try { structuredClone(() => 1); } catch (e) { console.log(e.name); }
          try { structuredClone(document.documentElement); } catch (e) { console.log(e.name); }
          // Deeply nested frames stop at the depth limit instead of recursing forever.
          let html = 'x';
          for (let i = 0; i < 40; i++) html = '<iframe srcdoc="' + html.replace(/&/g, '&amp;').replace(/"/g, '&quot;') + '"></iframe>';
          document.documentElement.insertAdjacentHTML('beforeend', html);
          let w = window, depth = 0;
          while (w.length) { w = w[0]; depth++; }
          console.log('depth', depth);
        </script>"#,
        1000.0,
    );
    assert_eq!(
        log(&mut p),
        [
            "true true 5 one true 8 true",
            "DataCloneError",
            "DataCloneError",
            "depth 16",
        ]
    );
}

#[test]
fn dynamically_inserted_cross_origin_frame_loads() {
    let mut p = page("http://a.test/", &[("/common/blank.html", "<p>blank")], &[]);
    p.load(
        r#"<body><script>
          const f = document.createElement('iframe');
          f.src = 'https://not-web-platform.test:8443/common/blank.html';
          document.body.appendChild(f);
          f.addEventListener('load', () => {
            const w = f.contentWindow;
            try { window.addEventListener('click', w); console.log('added'); } catch (e) { console.log('threw ' + e.name); }
          });
        </script>"#,
        1000.0,
    );
    assert_eq!(log(&mut p), ["added"]);
}

/// `frameDocument.open()` / `write()` / `close()` from the parent (the
/// JetStream harness writes each benchmark into a nested `about:blank`
/// frame): the written scripts run synchronously in the frame's realm,
/// external ones included, and `document.write()` from a written script
/// lands after it.
#[test]
fn writing_a_frame_document_from_the_parent_runs_its_scripts() {
    let mut p = page(
        "https://a.test/",
        &[(
            "/ext.js",
            "var ext = 'external'; parent.console.log('ext ' + (window !== parent))",
        )],
        &[],
    );
    p.load(
        r#"<body><iframe id=outer></iframe><script>
          const outer = document.getElementById('outer');
          outer.contentDocument.body.innerHTML = '<iframe id="inner" frameborder="0">';
          const inner = outer.contentDocument.getElementById('inner');
          var results = [];
          inner.contentDocument.open();
          inner.contentDocument.write('<!DOCTYPE html><head><title>payload</title></head><body>\n'
            + '<script>top.results.push("first " + (window !== top))<\/script>'
            + '<script src="/ext.js"><\/script>'
            + '<script>top.results.push(ext); document.write("<p id=w>written</p>")<\/script>'
            + '<p id=after>after</p></body></html>');
          const d = inner.contentDocument;
          console.log(results.join(), d.title, !!d.getElementById('w'), !!d.getElementById('after'));
          let loaded = false;
          inner.contentWindow.addEventListener('load', () => { loaded = true; });
          d.close();
          console.log('closed', loaded, [...d.body.children].map((e) => e.localName + (e.id ? '#' + e.id : '')).join());
        </script>"#,
        1000.0,
    );
    assert_eq!(
        log(&mut p),
        [
            "ext true",
            "first true,external payload true true",
            "closed true script,script,script,p#w,p#after"
        ]
    );
}

/// Navigating a frame away from a document other than the initial
/// about:blank gives the new document a new Window: the old document's
/// globals and `load` listeners must not see it (Speedometer navigates one
/// iframe through all its suites).
#[test]
fn navigating_a_frame_again_creates_a_new_window() {
    let mut p = page(
        "https://a.test/",
        &[
            (
                "/one.html",
                "<title>one</title><script>var fromOne = 1; addEventListener('load', () => parent.console.log('one load in ' + document.title));</script>",
            ),
            (
                "/two.html",
                "<title>two</title><script>parent.console.log('two sees fromOne: ' + typeof fromOne); addEventListener('load', () => parent.console.log('two load in ' + document.title));</script>",
            ),
        ],
        &[],
    );
    p.load(
        r#"<body><script>
          const f = document.createElement('iframe');
          let n = 0;
          f.onload = () => {
            n++;
            console.log('frame load ' + n + ' ' + f.contentDocument.title + ' same window ' + (f.contentWindow === window.first));
            if (n === 1) { window.first = f.contentWindow; f.src = '/two.html'; }
          };
          f.src = '/one.html';
          document.body.appendChild(f);
        </script>"#,
        1000.0,
    );
    p.run_until_idle();
    assert_eq!(
        log(&mut p),
        [
            "one load in one",
            "frame load 1 one same window false",
            "two sees fromOne: undefined",
            "two load in two",
            "frame load 2 two same window false"
        ]
    );
}

/// fetch() and XMLHttpRequest in a frame resolve relative URLs against the
/// frame's document (Speedometer's Perf-Dashboard fetches `../data/...`
/// from `perf.webkit.org/public/v3/`).
#[test]
fn frame_requests_resolve_against_the_frame_document() {
    let mut p = page(
        "https://a.test/top/index.html",
        &[(
            "/top/sub/dir/kid.html",
            "<script>const x = new XMLHttpRequest(); x.open('GET', '../data/x.json'); parent.console.log(new URL('../data/x.json', document.baseURI).href); fetch('../data/x.json').catch((e) => parent.console.log('fetch: ' + e.message)); x.onerror = () => parent.console.log('xhr: ' + x.responseURL); x.send();</script>",
        )],
        &[],
    );
    p.load(
        r#"<body><iframe src="sub/dir/kid.html"></iframe><script>
          window.addEventListener('message', () => {});
        </script>"#,
        1000.0,
    );
    p.run_until_idle();
    let out = log(&mut p).join(
        "
",
    );
    assert!(
        out.contains("Failed to fetch https://a.test/top/sub/data/x.json"),
        "{out}"
    );
    assert!(
        out.contains("XMLHttpRequest cannot load https://a.test/top/sub/data/x.json"),
        "{out}"
    );
}

/// Each window has its own module map: a frame's next document evaluates
/// the modules it imports again, in its own realm (Speedometer's
/// TodoMVC-WebComponents adopts module-level `new CSSStyleSheet()`s and
/// failed with "not a CSSStyleSheet" from its second iteration on).
#[test]
fn a_frames_next_document_gets_fresh_module_instances() {
    let mut p = page(
        "https://a.test/",
        &[
            (
                "/m.js",
                "parent.console.log('module evaluated'); export const sheet = new CSSStyleSheet(); export const o = {};",
            ),
            (
                "/one.html",
                "<script type=module>import { o, sheet } from '/m.js'; parent.console.log('one ' + (o instanceof Object) + ' ' + (sheet instanceof CSSStyleSheet));</script>",
            ),
            (
                "/two.html",
                "<script type=module>import { o, sheet } from '/m.js'; parent.console.log('two ' + (o instanceof Object) + ' ' + (sheet instanceof CSSStyleSheet));</script>",
            ),
        ],
        &[],
    );
    p.load(
        r#"<body><script>
          const f = document.createElement('iframe');
          let n = 0;
          f.onload = () => { if (++n === 1) f.src = '/two.html'; };
          f.src = '/one.html';
          document.body.appendChild(f);
        </script>"#,
        1000.0,
    );
    p.run_until_idle();
    assert_eq!(
        log(&mut p),
        [
            "module evaluated",
            "one true true",
            "module evaluated",
            "two true true"
        ]
    );
}

/// Navigating a frame many times (Speedometer runs every suite in the same
/// iframe, then removes it and starts over) must not keep the earlier
/// documents' windows alive: their realms, globals, listeners, timers and
/// DOM trees become garbage, so the heap, the DOM arena and the time per
/// navigation stay flat.
#[test]
fn navigated_away_frame_windows_are_released() {
    // A page that builds a large DOM with listeners, keeps big JS
    // structures in globals and closures, and leaves timers, an interval,
    // an animation frame and a MutationObserver behind.
    let app = r#"<!doctype html><title>app</title><ul id=list></ul><script>
        window.cache = [];
        const list = document.getElementById('list');
        for (let i = 0; i < 300; i++) {
          const li = document.createElement('li');
          li.textContent = 'item ' + i;
          li.addEventListener('click', () => window.cache.push(li));
          list.appendChild(li);
          window.cache.push({ i, li, data: new Array(20).fill(i) });
        }
        document.addEventListener('keyup', () => {});
        setInterval(() => { window.cache.push(document.createElement('p')); }, 5);
        setTimeout(() => { parent.console.log('late timer of a discarded window ran'); }, 100000);
        requestAnimationFrame(() => {});
        new MutationObserver(() => {}).observe(document.body, { childList: true, subtree: true });
        parent.postMessage('ready', '*');
      </script>"#;
    let mut p = page("https://a.test/", &[("/app.html", app)], &[]);
    p.load(
        r#"<body><script>
          window.loads = 0;
          addEventListener('message', () => { window.loads++; });
          function cycle(n) {
            // Like Speedometer: one iframe navigated n times, then removed.
            const f = document.createElement('iframe');
            document.body.appendChild(f);
            let i = 0;
            f.onload = () => { if (++i < n) f.src = '/app.html'; else f.remove(); };
            f.src = '/app.html';
          }
        </script>"#,
        1000.0,
    );
    p.run_until_idle();
    let mut samples = Vec::new();
    for round in 0..6 {
        p.eval("cycle(5)").unwrap();
        for _ in 0..50 {
            p.run_virtual(50.0);
        }
        p.run_until_idle();
        p.collect_garbage();
        p.collect_garbage();
        let live = p.with_vm(|vm| vm.heap_stats().live);
        let nodes = p.with_dom(|d, _| d.len());
        let realms = p.with_vm(|vm| vm.live_realm_count());
        eprintln!("round {round}: live cells {live}, DOM nodes {nodes}, realms {realms}");
        samples.push((live, nodes, realms));
    }
    let console = log(&mut p);
    assert!(
        !console.iter().any(|m| m.contains("discarded window")),
        "{console:?}"
    );
    p.eval("console.log('loads ' + loads)").unwrap();
    assert_eq!(log(&mut p), ["loads 30"]);
    let (live1, nodes1, realms1) = samples[1];
    let (live5, nodes5, realms5) = samples[5];
    assert_eq!(realms1, realms5, "realms accumulate: {samples:?}");
    assert!(realms5 <= 2, "{samples:?}");
    assert!(nodes5 <= nodes1 + 50, "DOM nodes accumulate: {samples:?}");
    assert!(
        live5 <= live1 + live1 / 10,
        "JS heap accumulates: {samples:?}"
    );
}

/// What other windows still hold of a discarded window keeps working: its
/// functions run in its (still alive) realm and see its document, which
/// does not change ("There is no document." was thrown by CodeMirror's
/// timers after Speedometer navigated its frame away; such timers no
/// longer run at all).
#[test]
fn objects_of_a_discarded_window_stay_usable() {
    let one = r#"<!doctype html><title>one</title><p id=p>first</p><script>
        window.make = () => {
          const a = [1, 2, 3].map((x) => x * 2);
          const m = new Map([[1, { s: 'x'.repeat(3) }]]);
          return a.join(',') + ' ' + m.get(1).s + ' ' + document.title + ' ' +
            document.getElementById('p').textContent + ' ' + (a instanceof Array);
        };
        setTimeout(() => parent.console.log('timer of one ran'), 50);
        parent.postMessage('one', '*');
      </script>"#;
    let two = "<!doctype html><title>two</title><script>parent.postMessage('two', '*');</script>";
    let mut p = page(
        "https://a.test/",
        &[("/one.html", one), ("/two.html", two)],
        &[],
    );
    p.load(
        r#"<body><iframe id=f src="/one.html"></iframe><script>
          addEventListener('message', (e) => {
            if (e.data === 'one') {
              window.make = f.contentWindow.make;
              window.oldWindow = f.contentWindow;
              f.src = '/two.html';
            } else {
              console.log('two loaded');
            }
          });
        </script>"#,
        1000.0,
    );
    p.run_until_idle();
    for _ in 0..10 {
        p.run_virtual(20.0);
    }
    p.collect_garbage();
    p.collect_garbage();
    p.eval("console.log(make(), oldWindow.document.title, oldWindow === f.contentWindow)")
        .unwrap();
    p.collect_garbage();
    p.eval("console.log(make())").unwrap();
    // Dropping the references frees the realm.
    let before = p.with_vm(|vm| vm.live_realm_count());
    p.eval("make = null; oldWindow = null;").unwrap();
    p.collect_garbage();
    p.collect_garbage();
    let after = p.with_vm(|vm| vm.live_realm_count());
    assert_eq!(
        log(&mut p),
        [
            "two loaded",
            "2,4,6 xxx one first true one false",
            "2,4,6 xxx one first true",
        ]
    );
    assert_eq!((before, after), (3, 2));
}

/// A second navigation started before the frame's first document fired
/// `load` replaces it in the same Window (only one `load` event); a
/// fragment navigation stays in the document.
#[test]
fn frame_navigations_replace_pending_ones_and_fragments_stay() {
    let page_src = "<!doctype html><title>t</title><script>
        addEventListener('hashchange', (e) => parent.console.log('hashchange ' + location.hash + ' ' + (window === parent.firstWindow)));
        parent.postMessage('loaded ' + location.search, '*');
      </script>";
    let mut p = page(
        "https://a.test/",
        &[("/p.html?one", page_src), ("/p.html?two", page_src)],
        &[],
    );
    p.load(
        r#"<body><script>
          const f = document.createElement('iframe');
          f.src = '/p.html?one';
          document.body.appendChild(f);
          window.firstWindow = f.contentWindow;
          f.src = '/p.html?two';
          let loads = 0;
          f.onload = () => {
            loads++;
            console.log('load ' + loads + ' same window ' + (f.contentWindow === firstWindow));
            if (loads === 1) f.contentWindow.location.href = '#frag';
          };
          addEventListener('message', (e) => console.log(e.data));
        </script>"#,
        1000.0,
    );
    p.run_until_idle();
    for _ in 0..5 {
        p.run_virtual(20.0);
    }
    assert_eq!(
        log(&mut p),
        [
            "load 1 same window true",
            // The test host delivers the first document synchronously, so
            // it ran (and left its listener on the reused Window) before
            // the second navigation replaced it.
            "loaded ?one",
            "loaded ?two",
            "hashchange #frag true",
            "hashchange #frag true",
        ]
    );
}

/// A discarded window's realm stays alive while anything reachable belongs
/// to it, also when nothing reaches its prototypes or scopes: a built-in
/// function with a null prototype, a bound function of one, an object the
/// frame made (kept by the parent after the frame navigated away).
#[test]
fn a_discarded_realm_lives_while_any_of_its_cells_is_reachable() {
    let one = r#"<!doctype html><script>
        window.makeObj = () => {
          const o = Object.create(null);
          o.get = () => [1, 2, 3].map((x) => x + 1).join('-') + ' ' + typeof document;
          return o;
        };
        parent.postMessage('one', '*');
      </script>"#;
    let two = "<!doctype html><script>parent.postMessage('two', '*');</script>";
    let mut p = page(
        "https://a.test/",
        &[("/one.html", one), ("/two.html", two)],
        &[],
    );
    p.load(
        r#"<body><iframe id=f src="/one.html"></iframe><script>
          addEventListener('message', (e) => {
            if (e.data !== 'one') return;
            const w = f.contentWindow;
            // Nothing below reaches the frame's global, scopes or prototypes.
            window.native = w.Math.max;
            Object.setPrototypeOf(native, null);
            window.bound = Function.prototype.bind.call(w.Math.min, null, 5);
            Object.setPrototypeOf(bound, null);
            f.src = '/two.html';
          });
        </script>"#,
        1000.0,
    );
    p.run_until_idle();
    for _ in 0..10 {
        p.run_virtual(20.0);
    }
    p.collect_garbage();
    p.collect_garbage();
    let with_natives = p.with_vm(|vm| vm.live_realm_count());
    p.eval("console.log(Reflect.apply(native, null, [3, 9, 4]), Reflect.apply(bound, null, [7]))")
        .unwrap();
    p.eval("native = null; bound = null;").unwrap();
    p.collect_garbage();
    p.collect_garbage();
    let released = p.with_vm(|vm| vm.live_realm_count());
    assert_eq!(log(&mut p), ["9 5"]);
    assert_eq!((with_natives, released), (3, 2));

    // An object made by the frame, kept by the parent alone.
    p.eval(
        "f.onload = () => { f.onload = null; window.kept = f.contentWindow.makeObj(); f.src = '/two.html'; };
         f.src = '/one.html';",
    )
    .unwrap();
    p.run_until_idle();
    for _ in 0..10 {
        p.run_virtual(20.0);
    }
    for _ in 0..3 {
        p.collect_garbage();
    }
    p.eval("console.log(kept.get())").unwrap();
    p.collect_garbage();
    p.eval("console.log(kept.get())").unwrap();
    assert_eq!(log(&mut p), ["2-3-4 object", "2-3-4 object"]);
}

/// `document.domain`: the setter's checks (public suffixes, other hosts,
/// sandboxes, documents without a browsing context, the
/// `document-domain` permissions policy) and same origin-domain access
/// between same-site frames once both set it.
#[test]
fn document_domain_relaxes_same_site_access() {
    let mut p = page(
        "https://www.example.co.uk/",
        &[(
            "/kid.html",
            "<script>window.secret = 'kid secret';\
             addEventListener('message', (e) => { document.domain = e.data; parent.postMessage('set ' + document.domain, '*'); });\
             </script>",
        )],
        &[],
    );
    p.load(
        r#"<!doctype html>
        <iframe id=k src="https://shop.example.co.uk/kid.html"></iframe>
        <iframe id=s sandbox="allow-scripts allow-same-origin" srcdoc="<script>
            try { document.domain = document.domain; } catch (e) { parent.console.log('sandboxed ' + e.name); }
          </script>"></iframe>
        <iframe id=pp allow="document-domain 'none'" srcdoc="<script>
            try { document.domain = 'example.co.uk'; } catch (e) { parent.console.log('policy ' + e.name); }
          </script>"></iframe>
        <iframe id=sd srcdoc="<script>window.inner = 1;</script>"></iframe>
        <script>
          const tryAccess = (label) => {
            try { console.log(label, k.contentWindow.secret, k.contentDocument !== null); }
            catch (e) { console.log(label, e.name, k.contentDocument); }
          };
          const bad = (v) => { try { document.domain = v; console.log('accepted', v); } catch (e) { console.log(v, e.name); } };
          let step = 0;
          addEventListener('message', (e) => {
            console.log(e.data);
            tryAccess('after child');
            console.log('srcdoc', sd.contentDocument.domain, sd.contentWindow.inner);
          });
          onload = () => {
            console.log(document.domain, new Document().domain);
            for (const v of ['co.uk', '.example.co.uk', 'ample.co.uk', 'other.test', '', 'example.co.uk:443']) bad(v);
            try { document.implementation.createHTMLDocument().domain = 'example.co.uk'; } catch (e) { console.log('no context', e.name); }
            tryAccess('before');
            const w = k.contentWindow;
            document.domain = 'EXAMPLE.co.uk';
            console.log('parent set', document.domain);
            tryAccess('one side');
            w.postMessage('example.co.uk', '*');
          };
        </script>"#,
        1000.0,
    );
    assert_eq!(
        log(&mut p),
        [
            "sandboxed SecurityError",
            "policy SecurityError",
            "www.example.co.uk www.example.co.uk",
            "co.uk SecurityError",
            ".example.co.uk SecurityError",
            "ample.co.uk SecurityError",
            "other.test SecurityError",
            " SecurityError",
            "example.co.uk:443 SecurityError",
            "no context SecurityError",
            "before SecurityError null",
            "parent set example.co.uk",
            "one side SecurityError null",
            "set example.co.uk",
            "after child kid secret true",
            "srcdoc example.co.uk 1",
        ]
    );
}

/// The document of an object URL is of its creator's origin; that of a
/// `data:` URL is not.
#[test]
fn object_url_frames_share_the_origin_of_their_creator() {
    let mut p = page(
        "https://a.test/index.html",
        &[
            ("data:text/html;base64,PHA+aGk=", "<p>hi"),
            ("data:text/html,other", "other"),
        ],
        &[],
    );
    p.load(
        r#"<body><script>
          const add = (src) => { const f = document.createElement('iframe'); f.src = src;
            f.onload = () => console.log(src.length > 21, !!f.contentDocument); document.body.append(f); };
          add(URL.createObjectURL(new Blob(['<p>hi'], { type: 'text/html' })));
          add('data:text/html,other');
        </script>"#,
        5000.0,
    );
    let mut out = log(&mut p);
    out.sort();
    assert_eq!(out, ["false false", "true true"]);
}

/// A relative URL is relative to the document of the script, also where it
/// navigates a frame of another origin.
#[test]
fn frames_of_other_origins_navigate_to_urls_of_the_script() {
    let mut p = page(
        "https://a.test/dir/index.html",
        &[
            ("https://b.test/x.html", "x"),
            (
                "https://a.test/dir/y.html",
                "<script>parent.console.log('here')</script>",
            ),
        ],
        &[],
    );
    p.load(
        r#"<iframe id=f src="https://b.test/x.html"></iframe>
        <script>onload = () => { f.contentWindow.location = 'y.html'; };</script>"#,
        5000.0,
    );
    assert_eq!(log(&mut p), ["here"]);
}
