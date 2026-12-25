//! `unhandledrejection` and `rejectionhandled` (HTML §8.1.4.7 "Unhandled
//! promise rejections").

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustomium_script::workers::MemoryEnvironment;
use rustomium_script::{FetchId, FetchResponse, Host, Page, PageOptions};

#[derive(Debug)]
struct Files(HashMap<String, String>);

impl Host for Files {
    fn fetch(&mut self, url: &str, _id: FetchId) -> FetchResponse {
        self.0
            .get(url)
            .map_or(FetchResponse::Failed, |f| FetchResponse::Ready(f.clone()))
    }

    fn fetch_sync(&mut self, url: &str) -> Option<String> {
        self.0.get(url).cloned()
    }
}

/// The console lines of `https://a.test/` with the document `html`; the
/// ones of other levels than `log` are preceded by it.
fn run(html: &str, files: &[(&str, &str)]) -> Vec<String> {
    let files = files
        .iter()
        .map(|&(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    let mut page = Page::new(PageOptions {
        url: "https://a.test/".into(),
        host: Box::new(Files(files)),
        ..PageOptions::default()
    });
    page.set_step_limit(Some(200_000_000));
    page.load(html, 1000.0);
    page.take_console().into_iter().map(line).collect()
}

fn line(m: rustomium_bindings::ConsoleMessage) -> String {
    if m.level == "log" {
        m.text
    } else {
        let first = m.text.lines().next().unwrap_or_default().to_owned();
        format!("{}: {first}", m.level)
    }
}

const LISTEN: &str = "<script>\
    addEventListener('unhandledrejection', (e) => console.log('unhandled ' + e.reason));\
    addEventListener('rejectionhandled', (e) => console.log('handled ' + e.reason));</script>";

#[test]
fn the_event_comes_as_a_task_after_the_microtasks() {
    let out = run(
        "<script>
        const p = Promise.reject('why');
        onunhandledrejection = (e) => {
          console.log(e.type, e.constructor.name, e.promise === p, e.reason, e.isTrusted,
            e.cancelable, e.bubbles, e.target === window);
          queueMicrotask(() => console.log('microtask of the listener'));
        };
        Promise.resolve().then(() => console.log('microtask'));
        console.log('script');
        </script><script>console.log('next script')</script>",
        &[],
    );
    assert_eq!(
        out,
        [
            "script",
            "microtask",
            "next script",
            "unhandledrejection PromiseRejectionEvent true why true true false true",
            "error: Uncaught (in promise) why",
            "microtask of the listener",
        ]
    );
}

#[test]
fn handled_promises_are_not_told_about() {
    let out = run(
        &format!(
            "{LISTEN}<script>
        Promise.reject(1).catch(() => {{}});
        const p = Promise.reject(2);
        Promise.resolve().then(() => 0).then(() => p.catch(() => {{}}));
        const q = Promise.reject(3);
        q.then(() => {{}});       // (the derived promise is told about)
        Promise.all([Promise.reject(4)]).catch(() => {{}});
        (async () => {{ try {{ await Promise.reject(5); }} catch {{}} }})();
        </script>"
        ),
        &[],
    );
    assert_eq!(out, ["unhandled 3", "error: Uncaught (in promise) 3"]);
}

#[test]
fn a_cancelled_event_logs_nothing() {
    let out = run(
        "<script>
        addEventListener('unhandledrejection', (e) => { if (e.reason === 1) e.preventDefault(); });
        Promise.reject(1);
        Promise.reject(2);
        </script>",
        &[],
    );
    assert_eq!(out, ["error: Uncaught (in promise) 2"]);
}

#[test]
fn a_late_handler_brings_rejectionhandled() {
    let out = run(
        &format!(
            "{LISTEN}<script>
        const p = Promise.reject('late');
        onrejectionhandled = (e) => console.log(e.promise === p, e.cancelable, e.constructor.name);
        setTimeout(() => {{
          p.catch(() => console.log('caught'));
          p.catch(() => {{}});
          console.log('added');
        }}, 20);
        </script>"
        ),
        &[],
    );
    assert_eq!(
        out,
        [
            "unhandled late",
            "error: Uncaught (in promise) late",
            "added",
            "caught",
            "handled late",
            "true false PromiseRejectionEvent",
        ]
    );
}

/// A handler that an earlier listener adds keeps a promise from being told
/// about; one its own listener adds brings no `rejectionhandled`.
#[test]
fn handlers_added_by_listeners() {
    let out = run(
        "<script>
        const a = Promise.reject('a'), b = Promise.reject('b');
        onrejectionhandled = (e) => console.log('handled ' + e.reason);
        onunhandledrejection = (e) => {
          console.log('unhandled ' + e.reason);
          e.preventDefault();
          a.catch(() => {});
          b.catch(() => {});
        };
        </script>",
        &[],
    );
    assert_eq!(out, ["unhandled a"]);
}

#[test]
fn frames_get_the_events_of_their_own_promises() {
    let out = run(
        &format!("{LISTEN}<iframe src=https://a.test/f.html></iframe>"),
        &[(
            "https://a.test/f.html",
            "<script>const log = parent.console.log;
            onunhandledrejection = (e) => {
              log('frame', e.reason, e instanceof PromiseRejectionEvent, e.promise instanceof Promise);
              e.preventDefault();
            };
            Promise.reject('inner');</script>",
        )],
    );
    assert_eq!(out, ["frame inner true true"]);
}

/// Those of a frame that went away are not told to the page.
#[test]
fn removed_frames_are_silent() {
    let out = run(
        &format!(
            "{LISTEN}<iframe id=f></iframe><script>
        const reject = f.contentWindow.eval('(() => {{ Promise.reject(\"gone\"); }})');
        f.remove();
        reject();
        setTimeout(() => console.log('end'), 50);
        </script>"
        ),
        &[],
    );
    assert_eq!(out, ["end"]);
}

#[test]
fn scripts_of_other_origins_are_muted() {
    let files = [
        (
            "https://b.test/x.js",
            "Promise.reject('muted'); (async () => { throw 'muted too'; })(); \
             var later = () => Promise.reject('muted later');",
        ),
        ("https://b.test/cors.js", "Promise.reject('cors');"),
        ("https://a.test/own.js", "Promise.reject('own');"),
    ];
    let out = run(
        &format!(
            "{LISTEN}<script src=https://b.test/x.js></script>\
             <script src=https://b.test/cors.js crossorigin></script>\
             <script src=https://a.test/own.js></script><script>later()</script>"
        ),
        &files,
    );
    let mut unhandled: Vec<&String> = out.iter().filter(|l| l.starts_with("unhandled")).collect();
    unhandled.sort();
    assert_eq!(unhandled, ["unhandled cors", "unhandled own"], "{out:?}");
}

/// What a module throws is an error, not an unhandled rejection.
#[test]
fn a_module_that_throws_fires_error_alone() {
    let out = run(
        &format!(
            "{LISTEN}<script>onerror = (m) => {{ console.log('onerror ' + m); return true; }};</script>\
             <script type=module>throw new Error('module')</script>\
             <script type=module>await 0; throw new Error('later')</script>"
        ),
        &[],
    );
    assert_eq!(out, ["onerror Error: module", "onerror Error: later"]);
}

#[test]
fn workers_fire_them_too() {
    let mut page = Page::new(PageOptions {
        url: "https://a.test/".into(),
        ..PageOptions::default()
    });
    page.set_agent_wait_limit(Duration::from_secs(3));
    let env = Arc::new(MemoryEnvironment::new());
    env.insert(
        "https://a.test/w.js",
        "text/javascript",
        b"onunhandledrejection = (e) => { postMessage('unhandled ' + e.reason + ' ' \
          + (e instanceof PromiseRejectionEvent)); setTimeout(() => e.promise.catch(() => {}), 1); };
          onrejectionhandled = (e) => { postMessage('handled ' + e.reason); postMessage('DONE'); };
          Promise.reject('w');",
    );
    page.set_worker_environment(Some(env));
    page.load(
        "<script>new Worker('w.js').onmessage = (e) => console.log(e.data)</script>",
        60_000.0,
    );
    let mut out = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !out.iter().any(|l| l == "DONE") && Instant::now() < deadline {
        page.agent().inbox.wait(Some(Duration::from_millis(20)));
        page.run_virtual(60_000.0);
        out.extend(
            page.take_console()
                .into_iter()
                .filter(|m| m.level == "log")
                .map(line),
        );
    }
    assert_eq!(out, ["unhandled w true", "handled w", "DONE"]);
}

/// A promise told about is not kept alive for its `rejectionhandled`.
#[test]
fn reported_promises_are_collected() {
    let mut page = Page::new(PageOptions {
        url: "https://a.test/".into(),
        ..PageOptions::default()
    });
    page.load(
        "<script>onunhandledrejection = (e) => e.preventDefault();
        const refs = [];
        for (let i = 0; i < 50; i++) refs.push(new WeakRef(Promise.reject(i)));
        </script>",
        1000.0,
    );
    page.collect_garbage();
    page.eval("console.log(refs.filter((r) => r.deref()).length)")
        .expect("eval");
    let left: usize = page.take_console()[0].text.parse().expect("a number");
    assert!(left <= 1, "{left} promises are kept");
}
