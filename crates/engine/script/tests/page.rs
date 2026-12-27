use std::collections::HashMap;

use rustomium_script::{FetchId, FetchResponse, Host, Page, PageOptions};

#[derive(Debug, Default)]
struct MapHost {
    files: HashMap<String, String>,
    pending: Vec<String>,
}

impl Host for MapHost {
    fn fetch(&mut self, url: &str, id: FetchId) -> FetchResponse {
        if self.pending.iter().any(|p| url.ends_with(p.as_str())) {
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

fn page_with(files: &[(&str, &str)]) -> Page {
    let host = MapHost {
        files: files
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        pending: Vec::new(),
    };
    let mut p = Page::new(PageOptions {
        url: "http://test/dir/page.html".into(),
        host: Box::new(host),
        ..PageOptions::default()
    });
    p.set_step_limit(Some(50_000_000));
    p
}

fn log(page: &mut Page) -> Vec<String> {
    page.take_console()
        .into_iter()
        .filter(|m| m.level == "log")
        .map(|m| m.text)
        .collect()
}

#[test]
fn document_write_inserts_at_the_insertion_point() {
    let mut p = page_with(&[]);
    p.load(
        "<p id=a>1<script>document.write('<b>2</b>'); console.log(document.body.innerHTML)</script>3</p>",
        1000.0,
    );
    let html = p.with_dom(rustomium_dom::serialize_children);
    assert!(html.contains("<p id=\"a\">1<script>"), "{html}");
    assert!(html.contains("</script><b>2</b>3</p>"), "{html}");
    // When the script ran, the written markup was parsed but "3" was not.
    let out = log(&mut p);
    assert!(out[0].ends_with("</script><b>2</b></p>"), "{out:?}");
}

#[test]
fn script_ordering_defer_async_and_load_events() {
    let mut p = page_with(&[
        ("d.js", "console.log('defer')"),
        ("a.js", "console.log('async')"),
        (
            "b.js",
            "console.log('blocking', document.getElementById('x') === null)",
        ),
    ]);
    p.load(
        r#"<script>
            document.addEventListener('DOMContentLoaded', () => console.log('DOMContentLoaded'));
            addEventListener('load', () => console.log('load', document.readyState));
            Promise.resolve().then(() => console.log('microtask'));
           </script>
           <script defer src="d.js"></script>
           <script async src="a.js"></script>
           <script src="b.js"></script>
           <p id=x></p>
           <script>console.log('inline', document.readyState)</script>"#,
        1000.0,
    );
    assert_eq!(
        log(&mut p),
        [
            "microtask",
            "blocking true",
            "inline loading",
            "defer",
            "DOMContentLoaded",
            "async",
            "load complete"
        ]
    );
}

#[test]
fn body_onload_attribute_runs_on_window_load() {
    let mut p = page_with(&[]);
    p.load(
        r#"<head><script>function init() { console.log('init', this === window, document.readyState) }</script></head>
           <body onload="init()" onclick="console.log('click')"><p>x</p></body>"#,
        1000.0,
    );
    assert_eq!(log(&mut p), ["init true complete"]);
}

#[test]
fn parser_blocking_script_delivered_later() {
    let host = MapHost {
        files: HashMap::new(),
        pending: vec!["slow.js".into()],
    };
    let mut p = Page::new(PageOptions {
        url: "http://test/".into(),
        host: Box::new(host),
        ..PageOptions::default()
    });
    p.feed("<p id=a></p><script src=slow.js></script><p id=b></p>");
    p.finish();
    assert_eq!(p.pending_fetches(), 1);
    assert_eq!(p.ready_state(), "loading");
    p.fetch_complete(
        FetchId(1),
        Some("console.log(!!document.getElementById('a'), !!document.getElementById('b'))".into()),
    );
    p.run_until_idle();
    assert_eq!(log(&mut p), ["true false"]);
    assert_eq!(p.ready_state(), "complete");
}

/// What `import()` needs is requested while the page goes on, and only once;
/// a module script does not wait for what it only imports with `import()`.
#[test]
fn an_import_waits_for_its_modules_without_blocking_the_page() {
    let host = MapHost {
        files: HashMap::new(),
        pending: vec![".js".into()],
    };
    let mut p = Page::new(PageOptions {
        url: "http://test/".into(),
        host: Box::new(host),
        ..PageOptions::default()
    });
    p.load(
        "<script type=module>const load = (u) => import(u);
           load('./a.js').then((m) => console.log('a', m.sum));
           load('./b.js').then((m) => console.log('b', m.b));
           import('./missing.js').catch((e) => console.log(e.name));
           setTimeout(() => console.log('timer'));
         </script>
         <script>addEventListener('load', () => console.log('load'))</script>",
        1000.0,
    );
    // (`missing.js` was found by the scan of the inline module.)
    assert_eq!(log(&mut p), ["load", "timer"]);
    p.fetch_complete(FetchId(1), None);
    p.run_until_idle();
    assert_eq!(log(&mut p), ["TypeError"]);
    p.fetch_complete(
        FetchId(2),
        Some(
            "import { b } from './b.js'; import { c } from './c.js'; export const sum = b + c;"
                .into(),
        ),
    );
    p.run_until_idle();
    assert_eq!(log(&mut p), Vec::<String>::new());
    p.fetch_complete(FetchId(3), Some("export const b = 2;".into()));
    p.run_until_idle();
    assert_eq!(log(&mut p), ["b 2"]);
    p.fetch_complete(FetchId(4), Some("export const c = 3;".into()));
    p.run_until_idle();
    assert_eq!(log(&mut p), ["a 5"]);
}

/// While nothing was painted, each deferred script and `DOMContentLoaded`
/// are tasks of their own, in the same order, unless they are all short.
#[test]
fn deferred_scripts_are_tasks_of_their_own_before_the_first_paint() {
    let long = format!("console.log('a') //{}", "x".repeat(300_000));
    let files = [
        ("a.js", long.as_str()),
        ("b.js", "console.log('b', document.readyState)"),
    ];
    let html =
        "<script>document.addEventListener('DOMContentLoaded', () => console.log('dcl'));</script>
        <script defer src=a.js></script><script defer src=b.js></script>
        <script type=module>console.log('module')</script>";
    let mut p = page_with(&files);
    p.set_unpainted(Some(std::time::Instant::now()));
    p.feed(html);
    p.finish();
    let mut steps = vec![log(&mut p)];
    for _ in 0..4 {
        p.run_for(std::time::Duration::from_secs(5));
        steps.push(log(&mut p));
    }
    assert_eq!(
        steps,
        [
            vec![],
            vec!["a"],
            vec!["b interactive"],
            vec!["module"],
            vec!["dcl"]
        ]
    );
    // Short ones: all in one go.
    let mut p = page_with(&[("a.js", "console.log('a')"), files[1]]);
    p.set_unpainted(Some(std::time::Instant::now()));
    p.feed(html);
    p.finish();
    assert_eq!(log(&mut p), ["a", "b interactive", "module", "dcl"]);
    // Painted: likewise.
    let mut p = page_with(&files);
    p.feed(html);
    p.finish();
    assert_eq!(log(&mut p), ["a", "b interactive", "module", "dcl"]);
}

/// All the scripts of a frame's document keep the thread in one go: they
/// make one long task, although each is short.
#[test]
fn a_frame_document_with_its_scripts_is_one_long_task() {
    let host = MapHost {
        files: HashMap::new(),
        pending: vec!["frame.html".into()],
    };
    let mut p = Page::new(PageOptions {
        url: "http://test/".into(),
        host: Box::new(host),
        ..PageOptions::default()
    });
    p.load(
        "<script>
          new PerformanceObserver((list) => {
            for (const e of list.getEntries()) console.log(e.name, e.duration >= 60);
          }).observe({ entryTypes: ['longtask'] });
        </script><iframe src=frame.html></iframe>",
        0.0,
    );
    // (Making the page may have taken long itself.)
    log(&mut p);
    let busy =
        "<script>{ const t = performance.now(); while (performance.now() - t < 30); }</script>";
    let html = format!("{busy}{busy}");
    let doc = rustomium_script::FrameDocument::new("http://test/frame.html", html);
    p.frame_complete(FetchId(1), Some(doc));
    p.run_until_idle();
    assert_eq!(log(&mut p), ["self true"]);
}

#[test]
fn timers_microtasks_and_animation_frames() {
    let mut p = page_with(&[]);
    p.load(
        r#"<script>
          setTimeout(() => console.log('t20'), 20);
          setTimeout(() => { console.log('t10'); queueMicrotask(() => console.log('m')); }, 10);
          let n = 0; const id = setInterval(() => { if (++n == 3) { clearInterval(id); console.log('i3'); } }, 4);
          requestAnimationFrame(t => console.log('raf', t));
        </script>"#,
        0.0,
    );
    assert!(log(&mut p).is_empty());
    p.set_time(10.0);
    p.run_until_idle();
    assert_eq!(log(&mut p), ["t10", "m"]);
    p.run_virtual(100.0);
    assert_eq!(log(&mut p), ["i3", "t20"]);
    p.run_animation_frame(16.0);
    assert_eq!(log(&mut p), ["raf 16"]);
}

/// `setInterval(f, 0)` settles at one run every 4 ms, as nested timers do;
/// longer intervals keep their period.
#[test]
fn repeated_runs_of_an_interval_have_the_minimum_delay_of_nested_timers() {
    let mut p = page_with(&[]);
    p.load(
        "<script>
          let zero = 0, ten = 0;
          setInterval(() => { zero++; }, 0);
          setInterval(() => { ten++; }, 10);
        </script>",
        0.0,
    );
    for now in 1..=400 {
        p.set_time(f64::from(now));
        p.run_until_idle();
    }
    p.eval("console.log(zero, ten)").unwrap();
    // The first runs come 1 ms apart, then 4 ms: about 100 in 400 ms.
    let out = log(&mut p);
    let counts: Vec<u32> = out[0].split(' ').map(|n| n.parse().unwrap()).collect();
    assert!((100..=106).contains(&counts[0]), "{out:?}");
    assert_eq!(counts[1], 40);
}

#[test]
fn errors_are_reported_and_budget_halts() {
    let mut p = page_with(&[]);
    p.load(
        "<script>addEventListener('error', e => console.log('caught', e.message)); null.x</script>\
         <script>console.log('next')</script><script>while(true){}</script><script>console.log('never')</script>",
        0.0,
    );
    let out = log(&mut p);
    assert_eq!(
        out[0],
        "caught TypeError: Cannot read properties of null (reading 'x')"
    );
    assert_eq!(out[1], "next");
    assert!(p.is_halted());
    assert!(!out.iter().any(|l| l == "never"));
}

#[test]
fn wrappers_keep_identity_and_nodes_are_collected() {
    let mut p = page_with(&[]);
    p.load(
        "<div id=a></div><script>
          var a = document.getElementById('a');
          a.expando = 42;
          var detached = document.createElement('span');
          for (var i = 0; i < 1000; i++) document.createElement('i');
        </script>",
        0.0,
    );
    let before = p.with_dom(|d, _| d.len());
    p.collect_garbage();
    let after = p.with_dom(|d, _| d.len());
    assert!(after + 900 < before, "{before} -> {after}");
    p.eval("console.log(document.getElementById('a') === a, document.getElementById('a').expando, detached.tagName)")
        .unwrap();
    assert_eq!(log(&mut p), ["true 42 SPAN"]);
}

#[test]
fn garbage_nodes_of_animation_frames_are_reclaimed() {
    // Content rebuilt in animation frame callbacks (no tasks in between,
    // little JS garbage) is collected once enough nodes were created, so
    // the arena does not keep growing.
    let mut p = page_with(&[]);
    p.load(
        "<div id=list></div><script>
          var list = document.getElementById('list');
          var html = '';
          for (var i = 0; i < 1000; i++) html += '<p><b>x</b> <i>y</i></p>';
          function frame() {
            for (var k = 0; k < 4; k++) list.innerHTML = html;
            requestAnimationFrame(frame);
          }
          requestAnimationFrame(frame);
        </script>",
        0.0,
    );
    let mut most = 0;
    for f in 1..60 {
        p.run_animation_frame(f64::from(f) * 16.0);
        most = most.max(p.with_dom(|d, _| d.slot_count()));
    }
    // About 24,000 nodes per frame, 1.4 million in all.
    assert!(p.with_dom(|d, _| d.allocated()) > 1_000_000);
    assert!(most < 200_000, "{most} slots");
}

#[test]
fn dynamically_inserted_and_inner_html_scripts() {
    let mut p = page_with(&[]);
    p.load(
        "<div id=d></div><script>
          var s = document.createElement('script');
          s.textContent = 'console.log(\"dynamic\")';
          document.body.appendChild(s);
          document.getElementById('d').innerHTML = '<script>console.log(\"never\")<\\/script>';
          console.log('after');
        </script>",
        0.0,
    );
    assert_eq!(log(&mut p), ["dynamic", "after"]);
}

#[test]
fn mutation_observers_and_iframes() {
    let mut p = page_with(&[("frame.html", "<p>child</p>")]);
    p.load(
        "<iframe id=f src=frame.html></iframe><div id=t></div><script>
          new MutationObserver(r => console.log(r.length, r[0].type)).observe(t, {childList: true});
          t.append('x', 'y');
          // The frame's document arrives in a later task (before `load`).
          onload = () => console.log(f.contentDocument.body.textContent,
                      f.contentWindow.document === f.contentDocument,
                      f.contentDocument.createElement('p') instanceof f.contentWindow.HTMLElement,
                      f.contentDocument.createElement('p') instanceof HTMLElement);
        </script>",
        0.0,
    );
    p.run_until_idle();
    assert_eq!(log(&mut p), ["1 childList", "child true true false"]);
}

#[test]
fn prelude_installs_web_apis() {
    let mut p = page_with(&[]);
    p.load(
        "<body><p id=x style='margin: 1px 2px; color: red'>hi</p><script>
        const x = document.getElementById('x');
        console.log(typeof fetch, typeof XMLHttpRequest, typeof URL, typeof matchMedia, typeof DOMRect);
        console.log(x.style.color, x.style.marginLeft, x.style.cssText);
        x.style.backgroundColor = 'blue';
        x.style.color = '';
        console.log(x.getAttribute('style'));
        console.log(JSON.stringify(x.getBoundingClientRect()));
        const u = new URL('../a/b?c=1#d', 'https://example.com/x/y/z');
        u.searchParams.append('e', 'f g');
        console.log(u.href, u.origin, u.pathname);
        console.log(new Headers({'X-A': '1'}).get('x-a'), matchMedia('(min-width: 1px)').matches);
        fetch('nope').catch(e => console.log('rejected', e.name));
        history.pushState({a: 1}, '', '#q');
        console.log(location.href, history.state.a, history.length);
        console.log(new TextDecoder().decode(new TextEncoder().encode('hé\u{1F600}')));
        </script>",
        1000.0,
    );
    let all: Vec<String> = p
        .take_console()
        .into_iter()
        .map(|m| format!("{}: {}", m.level, m.text))
        .collect();
    let joined = all.join("\n");
    assert!(!joined.contains("prelude failed"), "{joined}");
    assert!(
        joined.contains("log: function function function function function"),
        "{joined}"
    );
    assert!(
        joined.contains("log: red 2px margin: 1px 2px; color: red;"),
        "{joined}"
    );
    assert!(
        joined.contains("log: margin: 1px 2px; background-color: blue;"),
        "{joined}"
    );
    assert!(
        joined.contains("https://example.com/x/a/b?c=1&e=f+g#d https://example.com /x/a/b"),
        "{joined}"
    );
    assert!(joined.contains("log: 1 false"), "{joined}");
    assert!(joined.contains("rejected TypeError"), "{joined}");
    assert!(
        joined.contains("http://test/dir/page.html#q 1 2"),
        "{joined}"
    );
    assert!(joined.contains("h\u{e9}\u{1F600}"), "{joined}");
}

#[test]
fn module_scripts_import_and_run_deferred() {
    let mut p = page_with(&[
        (
            "lib/math.js",
            "export const add = (a, b) => a + b; export default 'math';",
        ),
        (
            "lib/main.js",
            "import name, { add } from './math.js'; console.log('main ' + name + ' ' + add(2, 3) + ' ' + document.readyState);",
        ),
        ("lazy.js", "export const lazy = 'lazy loaded';"),
    ]);
    p.load(
        "<script type=module src='lib/main.js'></script>         <script type=module>import { add } from './lib/math.js'; console.log('inline ' + add(1, 1));          import('./lazy.js').then(m => console.log(m.lazy));</script>         <script>console.log('classic first');</script>         <script type=module>import x from 'bare-specifier';</script>\
         <script type=importmap>{\"imports\": {\"mathlib\": \"./lib/math.js\", \"pkg/\": \"./lib/\"}}</script>\
         <script type=module>import { add } from 'mathlib'; import m from 'pkg/math.js'; console.log('mapped ' + add(4, 4) + ' ' + m);</script>",
        1000.0,
    );
    let out: Vec<String> = p
        .take_console()
        .into_iter()
        .map(|m| format!("{}: {}", m.level, m.text))
        .collect();
    let joined = out.join(
        "
",
    );
    assert!(
        joined.starts_with(
            "log: classic first
log: main math 5 interactive
log: inline 2"
        ),
        "{joined}"
    );
    assert!(joined.contains("log: lazy loaded"), "{joined}");
    assert!(joined.contains("bare module specifier"), "{joined}");
    assert!(joined.contains("log: mapped 8 math"), "{joined}");
}

/// A module script whose graph cannot be fetched gets an `error` event and
/// no exception is reported (`window.onerror`), also the second time; other
/// errors in the graph are exceptions.
#[test]
fn module_scripts_with_missing_imports_fire_error() {
    let mut p = page_with(&[
        ("a.js", "import './b.js'; console.log('a ran');"),
        ("b.js", "import './missing.js';"),
        ("other.js", "import './b.js';"),
        ("bad.js", "import './syntax.js';"),
        ("syntax.js", "let let = 1;"),
        ("good.js", "console.log('good ran');"),
    ]);
    p.load(
        "<script>onerror = (m) => console.log('reported ' + m);\
           const on = (e) => console.log(e.type + ' ' + e.target.id);\
           document.addEventListener('load', on, true); document.addEventListener('error', on, true);</script>\
         <script type=module id=a src='a.js'></script>\
         <script type=module id=again src='a.js'></script>\
         <script type=module id=other src='other.js'></script>\
         <script type=module id=inline>import './b.js';</script>\
         <script type=module id=bad src='bad.js'></script>\
         <script type=module id=good src='good.js'></script>\
         <script type=module id=dyn>import('./a.js').catch((e) => console.log('rejected ' + e.name));</script>",
        1000.0,
    );
    let out: Vec<String> = p.take_console().into_iter().map(|m| m.text).collect();
    for id in ["a", "again", "other", "inline"] {
        assert!(out.contains(&format!("error {id}")), "{id}: {out:?}");
        assert!(!out.contains(&format!("load {id}")), "{id}: {out:?}");
    }
    for line in ["load bad", "good ran", "load good", "rejected TypeError"] {
        assert!(out.iter().any(|l| l == line), "{line}: {out:?}");
    }
    let reported: Vec<_> = out.iter().filter(|l| l.starts_with("reported")).collect();
    assert_eq!(reported.len(), 1, "{out:?}");
    assert!(reported[0].contains("SyntaxError"), "{out:?}");
    assert!(!out.iter().any(|l| l == "a ran"), "{out:?}");
}

/// The module map is keyed by URL: a module script whose `src` was
/// already imported (or used by another module script) is not evaluated
/// again. es-module-shims imports the module scripts it sees; www.amd.com
/// then ran its analytics module twice, loading OneTrust twice.
#[test]
fn module_scripts_with_the_same_url_run_once() {
    let mut p = page_with(&[(
        "once.js",
        "globalThis.runs = (globalThis.runs || 0) + 1; console.log('once ran ' + runs); export const n = runs;",
    )]);
    p.load(
        "<script type=module>import('./once.js').then((m) => {\
           console.log('imported ' + m.n);\
           const s = document.createElement('script'); s.type = 'module'; s.src = 'once.js';\
           s.onload = () => console.log('element loaded ' + runs);\
           document.head.appendChild(s);\
         });</script>\
         <script type=module src='once.js'></script>\
         <script type=module src='once.js'></script>",
        1000.0,
    );
    p.run_until_idle();
    let out = log(&mut p);
    assert_eq!(
        out.iter().filter(|l| l.starts_with("once ran")).count(),
        1,
        "{out:?}"
    );
    assert!(out.contains(&"once ran 1".to_owned()), "{out:?}");
    assert!(out.contains(&"imported 1".to_owned()), "{out:?}");
    assert!(out.contains(&"element loaded 1".to_owned()), "{out:?}");
}

#[test]
fn run_for_returns_while_a_page_keeps_queueing_tasks() {
    // A MessageChannel loop never lets the event loop go idle; `run_for`
    // must hand control back to the embedder (to render and take input).
    let mut p = page_with(&[]);
    p.feed(
        "<script>let n = 0; const ch = new MessageChannel();
         ch.port1.onmessage = () => { n++; ch.port2.postMessage(0); };
         ch.port2.postMessage(0);
         addEventListener('load', () => console.log('load'));</script>",
    );
    p.finish();
    let mut loaded = false;
    for _ in 0..20 {
        let start = std::time::Instant::now();
        assert!(
            p.run_for(std::time::Duration::from_millis(20)),
            "tasks remain"
        );
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
        loaded |= log(&mut p).iter().any(|m| m == "load");
    }
    assert!(loaded, "the load event fired between the messages");
    p.eval("console.log(String(n > 20))").unwrap();
    assert_eq!(log(&mut p), ["true"]);
}

#[test]
fn run_for_unless_gives_way_to_input_between_tasks() {
    // Input arriving while the page's tasks run ends the run after the
    // current task (input is handled before the remaining tasks).
    let mut p = page_with(&[]);
    p.feed(
        "<script>let n = 0, shown = Infinity; const ch = new MessageChannel();
         ch.port1.onmessage = () => { n++; ch.port2.postMessage(0); };
         ch.port2.postMessage(0);
         onpageshow = () => { shown = n; };</script>",
    );
    p.finish();
    // Until the tasks of loading the page are done: only messages are left.
    let start = std::time::Instant::now();
    loop {
        p.run_for(std::time::Duration::from_millis(5));
        p.eval("console.log(String(n > shown + 10))").unwrap();
        if log(&mut p) == ["true"] {
            break;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(30),
            "the page never finished loading"
        );
    }
    p.eval("globalThis.before = n").unwrap();
    let checks = std::cell::Cell::new(0);
    let start = std::time::Instant::now();
    assert!(p.run_for_unless(std::time::Duration::from_secs(10), &|| {
        checks.set(checks.get() + 1);
        checks.get() > 3
    }));
    assert!(start.elapsed() < std::time::Duration::from_secs(2));
    p.eval("console.log(String(n - before))").unwrap();
    assert_eq!(log(&mut p), ["3"], "three tasks ran before the input");
}

#[test]
fn current_script_is_visible_to_the_scripts_microtasks() {
    // "Execute the script element" restores `currentScript` only after
    // the microtask checkpoint of "clean up after running script": promise
    // jobs queued by a script still see it (bundlers rely on it), while
    // timers and later tasks do not.
    let mut p = page_with(&[]);
    p.load(
        "<script id=s>Promise.resolve().then(() => console.log('micro', document.currentScript && document.currentScript.id));
         setTimeout(() => console.log('timer', document.currentScript));</script>
         <script>console.log('next', document.currentScript.id || 'anon')</script>",
        1000.0,
    );
    assert_eq!(log(&mut p), ["micro s", "next anon", "timer null"]);
}

/// Each document has its own `currentScript`: a script running in a
/// frame's document (written into it, or inserted into it) sees itself,
/// and the parent's script that made it run still sees its own (ad
/// verification scripts read `document.currentScript.src` in a frame).
#[test]
fn current_script_is_per_document() {
    let mut p = page_with(&[]);
    p.load(
        r#"<body><script id=outer>
         const f = document.createElement('iframe'); document.body.appendChild(f);
         const d = f.contentDocument;
         d.open(); d.write('<script id=written>parent.console.log(\'written\', document.currentScript && document.currentScript.id)<\/script>'); d.close();
         console.log('outer', document.currentScript && document.currentScript.id);
         const s = d.createElement('script'); s.id = 'inserted';
         s.textContent = 'parent.console.log(\'inserted\', document.currentScript && document.currentScript.id, parent.document.currentScript && parent.document.currentScript.id)';
         d.body.appendChild(s);
         </script>"#,
        1000.0,
    );
    assert_eq!(
        log(&mut p),
        ["written written", "outer outer", "inserted inserted outer"]
    );
}

/// Named access on the window keeps its cache across DOM changes that
/// cannot affect it and notices the ones that do.
#[test]
fn window_named_properties_follow_dom_changes() {
    let mut p = page_with(&[]);
    p.load(
        "<div id=a>x</div><img name=pic><p id=dup class=first></p><p id=dup></p><script>\
         const show = (...v) => console.log(v.map(x => x === undefined ? 'undefined' : x && x.tagName ? x.tagName + (x.className ? '.' + x.className : '') : String(x)).join(' '));\
         show(window.a, window.pic, window.dup, typeof window.missing);\
         a.className = 'k'; a.firstChild.data = 'y'; show(window.a);\
         const b = document.createElement('span'); b.id = 'later'; document.body.append(b); show(window.later);\
         b.id = 'renamed'; show(typeof window.later, window.renamed);\
         a.remove(); show(typeof window.a);\
         document.querySelector('.first').remove(); show(window.dup);\
         const c = document.createElement('em'); c.className = 'front'; c.id = 'dup'; document.body.prepend(c); show(window.dup);\
         document.body.insertAdjacentHTML('beforeend', '<i><b id=deep></b></i>'); show(window.deep);\
         document.querySelector('img').name = 'pic2'; show(typeof window.pic, window.pic2);\
         b.textContent = 'text'; b.setAttribute('data-x', '1'); show(window.renamed, typeof window.missing);\
         </script>",
        1000.0,
    );
    assert_eq!(
        log(&mut p),
        [
            "DIV IMG P.first undefined",
            "DIV.k",
            "SPAN",
            "undefined SPAN",
            "undefined",
            "P",
            "EM.front",
            "B",
            "undefined IMG",
            "SPAN undefined",
        ]
    );
}

/// Pages that follow each other on a thread do not see each other's names
/// and base URL, even when their documents went through the same number of
/// changes.
#[test]
fn lookup_caches_belong_to_their_page() {
    let mut out = Vec::new();
    for (tag, id) in [("meta", "one"), ("base", "two")] {
        let mut p = page_with(&[]);
        p.load(
            &format!(
                "<head><{tag} href='http://{id}/'></head><body><img id=i{id} name=n{id}><a id=l href=x></a><script>\
                 console.log(typeof window.i{id}, typeof document.n{id}, document.getElementById('l').href);\
                 </script></body>"
            ),
            1000.0,
        );
        out.extend(log(&mut p));
    }
    assert_eq!(
        out,
        [
            "object object http://test/dir/x",
            "object object http://two/x"
        ]
    );
}

/// The document base URL follows `base` elements as they are added,
/// changed and removed (it is cached across unrelated DOM changes).
#[test]
fn base_url_follows_base_elements() {
    let mut p = page_with(&[]);
    p.load(
        "<head></head><body><a id=l href='x.html'></a><script>\
         const l = document.getElementById('l'); const out = [];\
         out.push(l.href);\
         const b = document.createElement('base'); b.href = 'http://other/p/'; document.head.append(b); out.push(l.href);\
         b.href = 'http://third/'; out.push(l.href);\
         l.className = 'c'; document.body.append(document.createElement('div')); out.push(l.href);\
         b.remove(); out.push(l.href);\
         const b2 = document.createElement('base'); document.head.append(b2); out.push(l.href);\
         b2.setAttribute('href', 'http://fourth/'); out.push(l.href);\
         const wrap = document.createElement('div'); wrap.innerHTML = '<base href=\"http://fifth/\">'; document.head.prepend(wrap); out.push(l.href);\
         console.log(out.join(' '));\
         </script></body>",
        1000.0,
    );
    assert_eq!(
        log(&mut p),
        [
            "http://test/dir/x.html http://other/p/x.html http://third/x.html http://third/x.html \
          http://test/dir/x.html http://test/dir/x.html http://fourth/x.html http://fifth/x.html"
        ]
    );
}

/// Live collections over tag names keep their items across attribute
/// changes of their elements and still see insertions and removals.
#[test]
fn live_collections_survive_attribute_changes() {
    let mut p = page_with(&[]);
    p.load(
        "<p>a</p><p>b</p><p class=x>c</p><script>\
         const ps = document.getElementsByTagName('p'); const xs = document.getElementsByClassName('x');\
         const kids = document.body.children; const out = [];\
         for (let i = 0; i < ps.length; i++) { ps[i].className = 'x'; ps[i].setAttribute('data-i', i); }\
         out.push(ps.length, xs.length, kids.length);\
         ps[0].remove(); out.push(ps.length, xs.length, ps[0].textContent);\
         document.body.append(document.createElement('p')); out.push(ps.length, kids.length);\
         ps[1].className = ''; out.push(xs.length, ps.length);\
         console.log(out.join(' '));\
         </script>",
        1000.0,
    );
    assert_eq!(log(&mut p), ["3 3 4 2 2 b 3 4 1 3"]);
}

/// `getElementById` keeps its index across unrelated DOM changes and
/// notices id changes, insertions before the current match and removals.
#[test]
fn get_element_by_id_follows_dom_changes() {
    let mut p = page_with(&[]);
    p.load(
        "<div id=a class=one></div><div id=a class=two></div><script>\
         const g = (id) => { const e = document.getElementById(id); return e ? e.className || e.tagName : 'null'; };\
         const out = [g('a')];\
         document.getElementById('a').title = 't'; out.push(g('a'));\
         document.querySelector('.one').remove(); out.push(g('a'));\
         const s = document.createElement('span'); s.className = 'front'; s.id = 'a'; document.body.prepend(s); out.push(g('a'));\
         s.id = 'b'; out.push(g('a'), g('b'));\
         const t = document.createElement('i'); t.innerHTML = '<b id=c class=deep></b>'; out.push(g('c')); document.body.append(t); out.push(g('c'));\
         t.textContent = 'x'; out.push(g('c'));\
         console.log(out.join(' '));\
         </script>",
        1000.0,
    );
    assert_eq!(log(&mut p), ["one one two front two front null deep null"]);
}

/// Characters split between the chunks of a stream, and `encodeInto`.
#[test]
fn text_decoder_streams_and_encode_into() {
    let mut p = page_with(&[]);
    p.load(
        r#"<script>
        const chunks = (label, bytes, size, options) => {
          const d = new TextDecoder(label, options), out = [];
          for (let i = 0; i < bytes.length; i += size) out.push(d.decode(new Uint8Array(bytes.slice(i, i + size)), { stream: true }));
          out.push(d.decode());
          return out.join('');
        };
        const text = '\u{FEFF}h\u00e9\u20ac\u{1F600}!\u{FEFF}';
        const utf8 = [0xef, 0xbb, 0xbf, ...new TextEncoder().encode(text)];
        const utf16 = [0xff, 0xfe, ...new Uint8Array(new Uint16Array([...text].flatMap((c) => c.split('')).map((c) => c.charCodeAt(0))).buffer)];
        let ok = true;
        for (let size = 1; size < 8; size++) {
          ok = ok && chunks('utf-8', utf8, size) === text && chunks('utf-16le', utf16, size) === text;
          ok = ok && chunks('utf-8', utf8, size, { ignoreBOM: true }) === '\u{FEFF}' + text;
          // One U+FFFD for the start of a character, one each for what cannot be in one.
          ok = ok && chunks('utf-8', [0x61, 0xf0, 0x9f, 0x98], size) === 'a\ufffd';
          ok = ok && chunks('utf-8', [0xed, 0xa0, 0x80, 0xc3, 0x28], size) === '\ufffd\ufffd\ufffd\ufffd(';
        }
        console.log(ok);
        const fatal = new TextDecoder('utf-8', { fatal: true });
        fatal.decode(new Uint8Array([0xe2, 0x82]), { stream: true });
        try { fatal.decode(); } catch (e) { console.log(e.name, fatal.decode(new Uint8Array([0x41]))); }
        console.log(new TextDecoder().decode(new DataView(new Uint8Array([0x41, 0x42, 0x43]).buffer, 1)) + new TextDecoder().decode());
        const shared = new Uint8Array(new SharedArrayBuffer(3));
        shared.set([0x64, 0xc3, 0xa9]);
        console.log(new TextDecoder().decode(shared.subarray(1)) === '\u00e9');
        const into = (s, n) => { const d = new Uint8Array(n), r = new TextEncoder().encodeInto(s, d); return `${r.read}/${r.written}:${[...d]}`; };
        console.log(into('ab', 4), into('a\u20acb', 3), into('\u{1F600}x', 5), into('\u{1F600}', 3), into('\ud800', 3), into('x', 0));
        </script>"#,
        1000.0,
    );
    assert_eq!(
        log(&mut p),
        [
            "true",
            "TypeError A",
            "BC",
            "true",
            "2/2:97,98,0,0 1/1:97,0,0 3/5:240,159,152,128,120 0/0:0,0,0 1/3:239,191,189 0/0:",
        ]
    );
}

/// `TextDecoder` decodes UTF-16 (Emscripten output, e.g. JetStream's
/// tsf-wasm, creates `new TextDecoder('utf-16le')` at startup).
#[test]
fn text_decoder_utf16() {
    let mut p = page_with(&[]);
    p.load(
        r"<script>
        const le = new TextDecoder('utf-16le');
        const bytes = new Uint8Array([0xff, 0xfe, 0x68, 0x00, 0xe9, 0x00, 0x3d, 0xd8, 0x00, 0xde, 0x00, 0xd8, 0x41]);
        console.log(le.encoding, JSON.stringify(le.decode(bytes)));
        const be = new TextDecoder('UTF-16BE');
        console.log(be.encoding, be.decode(new Uint8Array([0x00, 0x68, 0x00, 0x69])), new TextDecoder('utf-16').encoding);
        try { new TextDecoder('utf-16le', { fatal: true }).decode(new Uint8Array([0x00, 0xdc])); } catch (e) { console.log(e.name); }
        try { new TextDecoder('latin2'); } catch (e) { console.log(e.name); }
        </script>",
        1000.0,
    );
    assert_eq!(
        log(&mut p),
        [
            "utf-16le \"hé\u{1F600}\u{FFFD}\u{FFFD}\"",
            "utf-16be hi utf-16le",
            "TypeError",
            "RangeError"
        ]
    );
}

#[test]
fn inline_style_and_style_attribute_stay_in_sync() {
    let mut p = page_with(&[]);
    p.load(
        "<body><p id=x style='color: red; width: .5px'>hi</p><script>
        const x = document.getElementById('x');
        const recs = [];
        new MutationObserver(l => {
          for (const r of l) recs.push(r.attributeName + '|' + r.oldValue);
          console.log(recs.join(' / '));
        }).observe(x, {attributes: true, attributeOldValue: true});
        x.style.transform = 'rotate(.5deg)';
        x.style.color = 'nonsense';
        x.style.width = '0.5px';
        x.style.setProperty('opacity', '0.25', 'important');
        console.log(x.getAttribute('style'));
        x.setAttribute('style', 'margin: 1px 2px; --A: x; opacity: 0.75');
        console.log(x.style.marginLeft, x.style.getPropertyValue('--A'), x.style.length);
        x.style.cssText = 'top: 1px; left: 3px !important';
        console.log(x.style.cssText, x.style.getPropertyPriority('left'));
        x.style.removeProperty('top');
        x.style.removeProperty('top');
        console.log(x.getAttribute('style'));
        x.removeAttribute('style');
        console.log(JSON.stringify(x.style.cssText), x.style.length);
        x.style.setProperty('--b', ' 2px ');
        x.style.opacity = '0.5';
        const y = x.cloneNode();
        y.style.width = '2px';
        console.log(x.getAttribute('style'), '/', y.getAttribute('style'));
        </script>",
        1000.0,
    );
    p.run_until_idle();
    assert_eq!(
        log(&mut p),
        [
            "color: red; width: 0.5px; transform: rotate(0.5deg); opacity: 0.25 !important;",
            "2px x 3",
            "top: 1px; left: 3px !important; important",
            "left: 3px !important;",
            "\"\" 0",
            "--b: 2px; opacity: 0.5; / --b: 2px; opacity: 0.5; width: 2px;",
            "style|color: red; width: .5px / style|color: red; width: 0.5px; transform: rotate(0.5deg); \
             / style|color: red; width: 0.5px; transform: rotate(0.5deg); opacity: 0.25 !important; \
             / style|margin: 1px 2px; --A: x; opacity: 0.75 / style|top: 1px; left: 3px !important; \
             / style|left: 3px !important; / style|null / style|--b: 2px;",
        ]
    );
}

/// Scripts with `integrity` metadata run only if they match it: classic
/// ones, modules, imports the import map has metadata for, and scripts of
/// frame documents.
#[test]
fn scripts_run_only_if_they_match_their_integrity() {
    const A: &str = "console.log('a');";
    const A_DIGEST: &str = "sha256-QJJcQK34rjFk0UdgeQE9PuJZrZ6J/G1S25Vzk9HRKdU=";
    const WRONG: &str = "sha256-DA60MzBixCYjqVk0k/qdi/IBsFekns6En1L2q5wvNCs=";
    let mut p = page_with(&[
        ("a.js", A),
        ("m.js", "import './dep.js'; console.log('m');"),
        ("dep.js", "console.log('dep');"),
        ("other.js", "import './free.js'; console.log('other');"),
        ("free.js", "console.log('free');"),
        ("lazy.js", "console.log('lazy');"),
    ]);
    let html = r#"
        <script type=importmap>{"integrity": {"./dep.js": "WRONG", "./lazy.js": "WRONG", "free.js": "WRONG"}}</script>
        <script src=a.js integrity="GOOD" onload="console.log('good load')"></script>
        <script src=a.js integrity="WRONG" onerror="console.log('bad error')"></script>
        <script src=a.js integrity="md5-x" onload="console.log('unknown load')"></script>
        <script type=module src=m.js onerror="console.log('m error')"></script>
        <script type=module src=other.js onload="console.log('other load')"></script>
        <script type=module>import('./lazy.js').catch(() => console.log('lazy refused'));</script>
        <iframe srcdoc="<script>console.log = parent.console.log</script>
          <script src=a.js integrity='WRONG' onerror=&quot;console.log('frame error')&quot;></script>"></iframe>"#;
    p.load(
        &html.replace("GOOD", A_DIGEST).replace("WRONG", WRONG),
        1000.0,
    );
    let mut out = log(&mut p);
    let classic: Vec<String> = out.drain(..5).collect();
    assert_eq!(
        classic,
        ["a", "good load", "bad error", "a", "unknown load"]
    );
    out.sort();
    assert_eq!(
        out,
        [
            "frame error",
            "free",
            "lazy refused",
            "m error",
            "other",
            "other load"
        ]
    );
}

/// An SVG script of an HTML page runs, as an HTML one; an inline script
/// with a `signature` only if a key of its `integrity` made it (what is no
/// signature is ignored).
#[test]
fn inline_scripts_with_a_signature_need_its_key() {
    let mut p = page_with(&[("a.js", "console.log('a');")]);
    // (A well-formed signature, of nothing here.)
    let signature = format!("ed25519-{}==", "A".repeat(86));
    let html = r#"
        <svg><script>console.log('svg');</script><script href=a.js /><script xlink:href=a.js></script></svg>
        <script signature="nonsense">console.log('no signature');</script>
        <script signature="SIGNATURE">console.log('no key');</script>
        <script signature="SIGNATURE" integrity="ed25519-JrQLj5P/89iXES9+vFgrIy29clF9CC/oPPsw3c5D0bs=">
          console.log('another signature');</script>
        <svg><script signature="SIGNATURE">console.log('svg no key');</script></svg>
        <iframe srcdoc="<script>parent.console.log('frame')</script>
          <script signature=SIGNATURE>parent.console.log('frame no key')</script>"></iframe>"#;
    p.load(&html.replace("SIGNATURE", &signature), 1000.0);
    assert_eq!(log(&mut p), ["svg", "a", "a", "no signature", "frame"]);
}

/// `Integrity-Policy`: scripts without integrity metadata (or requested
/// without CORS) are blocked and reported, in the document of the policy
/// and those that inherit it.
#[test]
fn integrity_policies_block_and_report_scripts() {
    use rustomium_bindings::integrity::{Policies, set_policies};
    let mut p = page_with(&[
        ("a.js", "console.log('a');"),
        ("a.js?2", "console.log('a');"),
        ("lazy.js", "console.log('lazy');"),
    ]);
    let document = p.with_dom(|_, d| d);
    let policies = Policies::from_headers("http://test/dir/page.html", &|name| match name {
        "integrity-policy" => Some("blocked-destinations=(script)".into()),
        "integrity-policy-report-only" => Some("blocked-destinations=(script style)".into()),
        _ => None,
    });
    assert!(!policies.is_empty());
    set_policies(p.env(), Some(document), policies);
    let digest = "sha256-QJJcQK34rjFk0UdgeQE9PuJZrZ6J/G1S25Vzk9HRKdU=";
    let html = r#"
        <script>
          const show = (name) => (reports) => {
            for (const r of reports) {
              console.log([name, r.type, r.url, r.body.documentURL === r.url, r.body.blockedURL,
                r.body.destination, r.body.reportOnly].join(' '));
            }
          };
          new ReportingObserver(show('now')).observe();
          new ReportingObserver(show('other type'), { types: ['deprecation'] }).observe();
        </script>
        <script src=a.js?1#x onload="console.log('bare load')" onerror="console.log('bare error')"></script>
        <script src=a.js?2 crossorigin integrity="DIGEST" onload="console.log('good load')"></script>
        <script src=a.js?3 integrity="DIGEST" onerror="console.log('no cors error')"></script>
        <script type=module>import('./lazy.js').catch(() => console.log('lazy refused'));</script>
        <iframe srcdoc="<script src=a.js?4 onerror=&quot;parent.console.log('frame error')&quot;></script>"></iframe>
        <script>
          setTimeout(() => new ReportingObserver(show('buffered'), { buffered: true }).observe(), 100);
        </script>"#;
    p.load(&html.replace("DIGEST", digest), 1000.0);
    let out = log(&mut p);
    let (mut reports, mut rest): (Vec<_>, Vec<_>) = out
        .into_iter()
        .partition(|l| l.contains("integrity-violation"));
    rest.sort();
    assert_eq!(
        rest,
        [
            "a",
            "bare error",
            "frame error",
            "good load",
            "lazy refused",
            "no cors error"
        ]
    );
    reports.sort();
    let mut expected = Vec::new();
    for name in ["buffered", "now"] {
        for blocked in ["a.js?1", "a.js?3", "lazy.js"] {
            for report_only in [false, true] {
                expected.push(format!(
                    "{name} integrity-violation http://test/dir/page.html true \
                     http://test/dir/{blocked} script {report_only}"
                ));
            }
        }
    }
    assert_eq!(reports, expected);
}

/// The scripts of a frame document are requested from its origin, not from
/// the page's.
#[test]
fn scripts_are_requested_from_the_origin_of_their_document() {
    use rustomium_script::{FrameDocument, ScriptOptions};
    type Seen = std::rc::Rc<std::cell::RefCell<Vec<String>>>;
    #[derive(Debug)]
    struct OriginHost(Seen);
    impl OriginHost {
        fn see(&self, url: &str, options: ScriptOptions<'_>) -> String {
            let name = url.rsplit('/').next().unwrap_or(url);
            self.0
                .borrow_mut()
                .push(format!("{name} {} {:?}", options.origin, options.cors));
            match name {
                "m.js" => "import './dep.js';".to_owned(),
                "dep.js" => "import './deeper.js';".to_owned(),
                _ => String::new(),
            }
        }
    }
    impl Host for OriginHost {
        fn fetch(&mut self, _url: &str, _id: FetchId) -> FetchResponse {
            FetchResponse::Failed
        }
        fn fetch_script(
            &mut self,
            url: &str,
            _id: FetchId,
            options: ScriptOptions<'_>,
        ) -> FetchResponse {
            FetchResponse::Ready(self.see(url, options))
        }
        fn fetch_script_sync(&mut self, url: &str, options: ScriptOptions<'_>) -> Option<String> {
            Some(self.see(url, options))
        }
        fn fetch_frame(&mut self, url: &str, _id: FetchId) -> FetchResponse {
            let html = "<script src=c.js></script><script type=module src=m.js></script>";
            FetchResponse::Document(Box::new(FrameDocument::new(url, html)))
        }
    }
    let seen = Seen::default();
    let mut p = Page::new(PageOptions {
        url: "https://a.test/page.html".into(),
        host: Box::new(OriginHost(seen.clone())),
        ..PageOptions::default()
    });
    p.load(
        "<script src=page.js></script><iframe src=https://b.test/frame.html></iframe>\
         <iframe srcdoc='<script src=srcdoc.js></script>'></iframe>",
        1000.0,
    );
    let mut seen = seen.borrow().clone();
    seen.sort();
    assert_eq!(
        seen,
        [
            "c.js https://b.test NoCors",
            "deeper.js https://b.test Anonymous",
            "dep.js https://b.test Anonymous",
            "m.js https://b.test Anonymous",
            "page.js https://a.test NoCors",
            "srcdoc.js https://a.test NoCors",
        ]
    );
}

/// A module another document loaded already is still checked against the
/// policy of the one that imports it.
#[test]
fn integrity_policies_apply_to_modules_loaded_before() {
    use rustomium_bindings::integrity::{Policies, set_policies};
    let mut p = page_with(&[
        ("static.js", "import './dep.js';"),
        ("dep.js", "console.log('dep');"),
    ]);
    let document = p.with_dom(|_, d| d);
    let policies = Policies::from_headers("http://test/dir/page.html", &|name| {
        (name == "integrity-policy-report-only").then(|| "blocked-destinations=(script)".into())
    });
    set_policies(p.env(), Some(document), policies);
    p.load(
        "<script>
          new ReportingObserver((reports) => {
            for (const r of reports) console.log(r.body.blockedURL);
          }).observe();
        </script>
        <script type=module src=static.js></script>
        <script type=module>import './dep.js';</script>",
        1000.0,
    );
    let mut out = log(&mut p);
    out.sort();
    assert_eq!(
        out,
        ["dep", "http://test/dir/dep.js", "http://test/dir/static.js"]
    );
}

/// JSON modules are requested as such, apart from the script at the same
/// URL.
#[test]
fn json_modules_are_requested_as_json() {
    use rustomium_script::ScriptOptions;
    type Seen = std::rc::Rc<std::cell::RefCell<Vec<String>>>;
    #[derive(Debug)]
    struct JsonHost(Seen);
    impl JsonHost {
        fn see(&self, url: &str, json: bool) -> String {
            let name = url.rsplit('/').next().unwrap_or(url);
            self.0.borrow_mut().push(format!("{name} {json}"));
            if json {
                "{\"a\": 1}".to_owned()
            } else {
                "export default 'script';".to_owned()
            }
        }
    }
    impl Host for JsonHost {
        fn fetch(&mut self, _url: &str, _id: FetchId) -> FetchResponse {
            FetchResponse::Failed
        }
        fn fetch_script(
            &mut self,
            url: &str,
            _id: FetchId,
            options: ScriptOptions<'_>,
        ) -> FetchResponse {
            FetchResponse::Ready(self.see(url, options.kind == rustomium_script::ModuleType::Json))
        }
        fn fetch_script_sync(&mut self, url: &str, options: ScriptOptions<'_>) -> Option<String> {
            Some(self.see(url, options.kind == rustomium_script::ModuleType::Json))
        }
    }
    let seen = Seen::default();
    let mut p = Page::new(PageOptions {
        url: "https://a.test/page.html".into(),
        host: Box::new(JsonHost(seen.clone())),
        ..PageOptions::default()
    });
    p.load(
        "<script type=module>
          import data from './x' with { type: 'json' };
          import code from './x';
          const late = await import('./y', { with: { type: \"json\" } });
          console.log(data.a, code, late.default.a);
        </script>",
        1000.0,
    );
    assert_eq!(log(&mut p), ["1 script 1"]);
    let mut seen = seen.borrow().clone();
    seen.sort();
    assert_eq!(seen, ["x false", "x true", "y true"]);
}

/// `about:blank` gets the origin of the script that navigates to it;
/// `about:srcdoc` shows the frame's `srcdoc` again.
#[test]
fn about_blank_gets_the_origin_of_its_initiator() {
    let mut p = Page::new(PageOptions {
        url: "https://a.test/page.html".into(),
        host: Box::new(FramesOfOthers),
        ..PageOptions::default()
    });
    p.load(
        "<iframe id=f src=https://b.test/outer.html></iframe><script>
          const wait = (ms) => new Promise((r) => setTimeout(r, ms));
          const reach = (w) => { try { return w.document.body.textContent || 'empty'; } catch (e) { return e.name; } };
          (async () => {
            await wait(50);
            const inner = f.contentWindow[0];
            console.log(reach(inner));
            inner.location = 'about:blank';
            await wait(50);
            console.log(reach(inner));
            inner.location = 'about:srcdoc';
            await wait(50);
            console.log(reach(inner));
          })();
        </script>",
        1000.0,
    );
    let out = log(&mut p);
    assert_eq!(
        out,
        [
            "inner loaded",
            "SecurityError",
            "inner loaded",
            "empty",
            "inner loaded",
            "SecurityError"
        ]
    );
}

#[derive(Debug)]
struct FramesOfOthers;

impl Host for FramesOfOthers {
    fn fetch(&mut self, _url: &str, _id: FetchId) -> FetchResponse {
        FetchResponse::Failed
    }
    fn fetch_frame(&mut self, url: &str, _id: FetchId) -> FetchResponse {
        let html = "<iframe srcdoc='text' onload=\"console.log('inner loaded')\"></iframe>";
        FetchResponse::Document(Box::new(rustomium_script::FrameDocument::new(url, html)))
    }
}

/// A script inserted empty runs when it gets its text or its source, but
/// not because `moveBefore()` brings the text.
#[test]
fn scripts_run_when_they_get_their_source() {
    let mut page = Page::new(PageOptions {
        url: "https://a.test/".into(),
        ..PageOptions::default()
    });
    page.load(
        r#"<p id=p>console.log('moved')</p><script>
          const add = () => document.body.appendChild(document.createElement('script'));
          add().append("console.log('text')");
          add().moveBefore(p.firstChild, null);
          const s = add();
          s.src = 'data:text/javascript,1';
          s.onerror = s.onload = () => console.log('source');
        </script>"#,
        5000.0,
    );
    let log: Vec<String> = page
        .take_console()
        .into_iter()
        .filter(|m| m.level == "log")
        .map(|m| m.text)
        .collect();
    assert_eq!(log, ["text", "source"]);
}
