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
          console.log(f.contentDocument.body.textContent, f.contentWindow.document === f.contentDocument,
                      f.contentDocument.createElement('p') instanceof f.contentWindow.HTMLElement,
                      f.contentDocument.createElement('p') instanceof HTMLElement);
        </script>",
        0.0,
    );
    assert_eq!(log(&mut p), ["child true true false", "1 childList"]);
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
