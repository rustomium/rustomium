//! Workers, cross-thread structured clone and transfer, message ports and
//! broadcast channels (requirement API-006).

use std::sync::Arc;
use std::time::{Duration, Instant};

use rustomium_script::workers::MemoryEnvironment;
use rustomium_script::{Page, PageOptions};

const ORIGIN: &str = "https://a.test";

fn page_with(files: &[(&str, &str)]) -> (Page, Arc<MemoryEnvironment>) {
    let mut page = Page::new(PageOptions {
        url: format!("{ORIGIN}/index.html"),
        ..PageOptions::default()
    });
    page.set_step_limit(Some(200_000_000));
    // Spinning workers keep the cluster busy; do not wait long for them.
    page.set_agent_wait_limit(Duration::from_secs(3));
    let env = Arc::new(MemoryEnvironment::new());
    for (path, body) in files {
        env.insert(
            &format!("{ORIGIN}/{path}"),
            "text/javascript",
            body.as_bytes(),
        );
    }
    page.set_worker_environment(Some(env.clone()));
    (page, env)
}

/// Loads `html` and runs until the page logged `DONE` (or a timeout);
/// returns the `log` lines.
fn run(page: &mut Page, html: &str) -> Vec<String> {
    page.load(html, 60_000.0);
    let mut out: Vec<String> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        for m in page.take_console() {
            out.push(m.text);
        }
        if out.iter().any(|l| l == "DONE") || Instant::now() > deadline {
            break;
        }
        page.agent().inbox.wait(Some(Duration::from_millis(20)));
        page.run_virtual(60_000.0);
    }
    out
}

fn lines(out: &[String]) -> String {
    out.join("\n")
}

#[test]
fn dedicated_worker_echoes_messages() {
    let (mut page, _env) = page_with(&[("w.js", "onmessage = (e) => postMessage(e.data * 2);")]);
    let out = run(
        &mut page,
        "<script>const w = new Worker('w.js'); w.onmessage = (e) => { console.log('got ' + e.data); console.log('DONE'); }; w.postMessage(21);</script>",
    );
    assert!(out.contains(&"got 42".to_owned()), "{}", lines(&out));
}

/// `URLPattern` is exposed in workers.
#[test]
fn worker_has_url_pattern() {
    let (mut page, _env) = page_with(&[(
        "p.js",
        "const p = new URLPattern({ pathname: '/books/:id' }); postMessage([typeof URLPattern, p.exec('https://x.test/books/7').pathname.groups.id, p.test('https://x.test/a')].join());",
    )]);
    let out = run(
        &mut page,
        "<script>const w = new Worker('p.js'); w.onmessage = (e) => { console.log(e.data); console.log('DONE'); };</script>",
    );
    assert!(
        out.contains(&"function,7,false".to_owned()),
        "{}",
        lines(&out)
    );
}

/// The `FontFaceSet` of a worker has no document to wait for.
#[test]
fn worker_fonts_are_ready() {
    let (mut page, _env) = page_with(&[(
        "f.js",
        "self.fonts.ready.then((s) => postMessage([s === self.fonts, s.status, s.size].join()));",
    )]);
    let out = run(
        &mut page,
        "<script>const w = new Worker('f.js'); w.onmessage = (e) => { console.log(e.data); console.log('DONE'); }; w.onerror = (e) => { console.log(e.message); console.log('DONE'); };</script>",
    );
    assert!(out.contains(&"true,loaded,0".to_owned()), "{}", lines(&out));
}

/// A worker's `performance.timeOrigin` is the Unix time of its creation:
/// not before its owner's, and `timeOrigin + now()` is about `Date.now()`.
#[test]
fn worker_performance_time_origin_is_unix_time() {
    let (mut page, _env) = page_with(&[(
        "t.js",
        "postMessage([performance.timeOrigin, Math.abs(performance.timeOrigin + performance.now() - Date.now()) < 2000]);",
    )]);
    let out = run(
        &mut page,
        "<script>const t0 = performance.timeOrigin; const w = new Worker('t.js'); w.onmessage = (e) => { const [t, near] = e.data; console.log(String([t0 > 1.6e12, t >= t0, t - t0 < 20000, near])); console.log('DONE'); };</script>",
    );
    assert!(
        out.contains(&"true,true,true,true".to_owned()),
        "{}",
        lines(&out)
    );
}

#[test]
fn worker_global_scope_has_no_dom() {
    let (mut page, _env) = page_with(&[(
        "scope.js",
        r#"
        postMessage([
          typeof document, typeof window, typeof Node, typeof HTMLElement, typeof localStorage,
          self === globalThis, self instanceof DedicatedWorkerGlobalScope, self instanceof WorkerGlobalScope,
          self instanceof EventTarget, Object.prototype.toString.call(self), location.href, location.pathname,
          typeof navigator.userAgent, name, typeof importScripts, typeof fetch, typeof setTimeout,
          typeof crypto.getRandomValues, typeof TextEncoder, typeof URL, typeof Blob, typeof structuredClone,
          typeof indexedDB, typeof caches, typeof performance.now, typeof queueMicrotask, typeof XMLHttpRequest,
          String(location), typeof MessageChannel, typeof BroadcastChannel, 'onmessage' in self,
        ].join('|'));
        "#,
    )]);
    let out = run(
        &mut page,
        "<script>const w = new Worker('scope.js', { name: 'nm' }); w.onmessage = (e) => { console.log(e.data); console.log('DONE'); };</script>",
    );
    let expected = [
        "undefined",
        "undefined",
        "undefined",
        "undefined",
        "undefined",
        "true",
        "true",
        "true",
        "true",
        "[object DedicatedWorkerGlobalScope]",
        "https://a.test/scope.js",
        "/scope.js",
        "string",
        "nm",
        "function",
        "function",
        "function",
        "function",
        "function",
        "function",
        "function",
        "function",
        "object",
        "object",
        "function",
        "function",
        "function",
        "https://a.test/scope.js",
        "function",
        "function",
        "true",
    ]
    .join("|");
    assert!(out.contains(&expected), "{}", lines(&out));
}

/// Posting a message does not load the worker's lazily loaded preludes
/// (the serializer asks whether `Blob` or `ImageData` exist without
/// loading them), so window-only canvas interfaces stay unexposed; their
/// stubs still read as the data properties they stand for.
#[test]
fn posting_messages_loads_no_lazy_prelude() {
    let (mut page, _env) = page_with(&[(
        "lazy.js",
        r#"
        postMessage({ a: [{ b: 1 }], s: 'x' });
        const d = Object.getOwnPropertyDescriptor(self, 'WebSocket');
        postMessage(['CanvasRenderingContext2D' in self, 'ImageData' in self, typeof d.value, d.writable].join('|'));
        "#,
    )]);
    let out = run(
        &mut page,
        "<script>const w = new Worker('lazy.js'); let n = 0; w.onmessage = (e) => { if (++n === 2) { console.log(e.data); console.log('DONE'); } };</script>",
    );
    assert!(
        out.iter().any(|l| l == "false|true|function|true"),
        "{}",
        lines(&out)
    );
}

#[test]
fn structured_clone_crosses_threads_with_identity_and_cycles() {
    let (mut page, _env) = page_with(&[(
        "clone.js",
        r#"
        onmessage = (e) => {
          const v = e.data;
          const checks = [
            v.self === v, v.shared === v.list[0], v.map.get('k') instanceof Set, v.map.get('k').has(3),
            v.date instanceof Date && v.date.getTime() === 1234, v.re instanceof RegExp && v.re.flags === 'gi',
            v.u8 instanceof Uint8Array && v.u8.join() === '2,3', v.u8.buffer === v.dv.buffer,
            v.dv.getUint8(0) === 1, typeof v.big === 'bigint' && v.big === 12345678901234567890n,
            v.err instanceof TypeError && v.err.message === 'bad', v.dom instanceof DOMException && v.dom.name === 'NotFoundError',
            v.str === 'héllo 😀', v.holes.length === 3 && !(1 in v.holes), v.boxed instanceof Number,
            v.blob instanceof Blob && v.blob.size === 3 && v.blob.type === 'text/plain',
            v.neg0 === 0 && 1 / v.neg0 === -Infinity, Number.isNaN(v.nan), v.undef === undefined && 'undef' in v,
          ];
          v.blob.text().then((t) => postMessage({ checks: checks.join(','), text: t, back: v }));
        };
        "#,
    )]);
    let out = run(
        &mut page,
        r#"<script>
        const w = new Worker('clone.js');
        const shared = { s: 1 };
        const buf = new Uint8Array([1, 2, 3, 4]).buffer;
        const v = { shared, list: [shared], map: new Map([['k', new Set([3])]]), date: new Date(1234), re: /a/gi,
          u8: new Uint8Array(buf, 1, 2), dv: new DataView(buf), big: 12345678901234567890n, err: new TypeError('bad'),
          dom: new DOMException('x', 'NotFoundError'), str: 'héllo 😀', holes: [1, , 3], boxed: Object(5),
          blob: new Blob(['abc'], { type: 'text/plain' }), neg0: -0, nan: NaN, undef: undefined };
        v.self = v;
        w.onmessage = (e) => {
          console.log('checks ' + e.data.checks);
          console.log('text ' + e.data.text);
          const b = e.data.back;
          console.log('back ' + (b.self === b) + ' ' + (b.list[0] === b.shared) + ' ' + b.u8.join());
          console.log('DONE');
        };
        w.postMessage(v);
        </script>"#,
    );
    let all_true = vec!["true"; 19].join(",");
    assert!(
        out.contains(&format!("checks {all_true}")),
        "{}",
        lines(&out)
    );
    assert!(out.contains(&"text abc".to_owned()), "{}", lines(&out));
    assert!(
        out.contains(&"back true true 2,3".to_owned()),
        "{}",
        lines(&out)
    );
}

#[test]
fn transferred_array_buffers_are_detached_in_the_sender() {
    let (mut page, _env) = page_with(&[(
        "t.js",
        "onmessage = (e) => { const b = e.data; postMessage([b.byteLength, new Uint8Array(b)[1000]]); };",
    )]);
    let out = run(
        &mut page,
        r#"<script>
        const w = new Worker('t.js');
        const b = new ArrayBuffer(4096); new Uint8Array(b)[1000] = 7;
        w.onmessage = (e) => { console.log('worker ' + e.data.join()); console.log('DONE'); };
        w.postMessage(b, [b]);
        console.log('sender ' + b.byteLength + ' ' + b.detached);
        try { w.postMessage(b, [b]); } catch (e) { console.log('again ' + e.name); }
        try { w.postMessage(1, [{}]); } catch (e) { console.log('bad ' + e.name); }
        </script>"#,
    );
    assert!(out.contains(&"sender 0 true".to_owned()), "{}", lines(&out));
    assert!(
        out.contains(&"again DataCloneError".to_owned()),
        "{}",
        lines(&out)
    );
    assert!(
        out.contains(&"bad DataCloneError".to_owned()),
        "{}",
        lines(&out)
    );
    assert!(out.contains(&"worker 4096,7".to_owned()), "{}", lines(&out));
}

#[test]
fn message_ports_transfer_to_workers() {
    let (mut page, _env) = page_with(&[(
        "p.js",
        r#"
        onmessage = (e) => {
          const port = e.ports[0];
          port.onmessage = (m) => port.postMessage('pong ' + m.data + ' ' + (e.data.port === port));
        };
        "#,
    )]);
    let out = run(
        &mut page,
        r#"<script>
        const w = new Worker('p.js');
        const ch = new MessageChannel();
        ch.port1.onmessage = (e) => { console.log(e.data); console.log('DONE'); };
        w.postMessage({ port: ch.port2 }, [ch.port2]);
        ch.port1.postMessage('ping');
        try { ch.port1.postMessage(1, [ch.port2]); } catch (e) { console.log('neutered ' + e.name); }
        try { w.postMessage(ch.port1); } catch (e) { console.log('not transferred ' + e.name); }
        </script>"#,
    );
    assert!(
        out.contains(&"pong ping true".to_owned()),
        "{}",
        lines(&out)
    );
    assert!(
        out.contains(&"neutered DataCloneError".to_owned()),
        "{}",
        lines(&out)
    );
    assert!(
        out.contains(&"not transferred DataCloneError".to_owned()),
        "{}",
        lines(&out)
    );
}

#[test]
fn messages_keep_their_order() {
    let (mut page, _env) = page_with(&[(
        "o.js",
        "let n = 0; onmessage = (e) => { if (e.data !== n) postMessage('bad ' + e.data); n++; if (n === 2000) postMessage('ok'); };",
    )]);
    let out = run(
        &mut page,
        r#"<script>
        const w = new Worker('o.js');
        w.onmessage = (e) => { console.log(e.data); console.log('DONE'); };
        for (let i = 0; i < 2000; i++) w.postMessage(i);
        </script>"#,
    );
    assert!(out.contains(&"ok".to_owned()), "{}", lines(&out));
    assert!(!out.iter().any(|l| l.starts_with("bad")), "{}", lines(&out));
}

#[test]
fn terminate_stops_a_busy_worker_promptly() {
    let (mut page, _env) = page_with(&[("spin.js", "postMessage('started'); for (;;) {}")]);
    let out = run(
        &mut page,
        r#"<script>
        const w = new Worker('spin.js');
        w.onmessage = () => { w.terminate(); console.log('terminated'); console.log('DONE'); };
        </script>"#,
    );
    assert!(out.contains(&"terminated".to_owned()), "{}", lines(&out));
    let cluster = page.agent().cluster();
    let deadline = Instant::now() + Duration::from_secs(5);
    while cluster.live_workers() > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        cluster.live_workers(),
        0,
        "the worker thread should have exited"
    );
}

#[test]
fn dropping_the_page_terminates_its_workers() {
    let (mut page, _env) = page_with(&[("spin.js", "postMessage('started'); for (;;) {}")]);
    let out = run(
        &mut page,
        "<script>const w = new Worker('spin.js'); w.onmessage = () => console.log('DONE');</script>",
    );
    assert!(out.contains(&"DONE".to_owned()), "{}", lines(&out));
    let cluster = page.agent().cluster();
    assert_eq!(cluster.live_workers(), 1);
    drop(page);
    let deadline = Instant::now() + Duration::from_secs(5);
    while cluster.live_workers() > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(cluster.live_workers(), 0);
}

#[test]
fn removing_a_frame_terminates_the_workers_it_created() {
    // An idle worker nobody terminates: only the end of its owner document
    // stops it (JetStream's segmentation leaves such workers behind in its
    // frame; they used up the page's worker slots for the next test).
    let (mut page, _env) = page_with(&[("idle.js", "postMessage('up');")]);
    let out = run(
        &mut page,
        r#"<iframe id=f srcdoc="<script>
            const w = new Worker('/idle.js');
            w.onmessage = () => parent.postMessage('up', '*');
        </script>"></iframe>
        <script>
        const own = new Worker('idle.js');
        let up = 0;
        const step = () => { if (++up === 2) { console.log('workers ' + up); console.log('DONE'); } };
        own.onmessage = step;
        addEventListener('message', step);
        </script>"#,
    );
    assert!(out.contains(&"workers 2".to_owned()), "{}", lines(&out));
    let cluster = page.agent().cluster();
    assert_eq!(cluster.live_workers(), 2);
    page.eval("document.getElementById('f').remove();")
        .expect("the frame is removed");
    let deadline = Instant::now() + Duration::from_secs(5);
    while cluster.live_workers() > 1 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        cluster.live_workers(),
        1,
        "the frame's worker should have exited; the page's own worker runs on"
    );
}

#[test]
fn errors_fire_at_the_worker_object() {
    let (mut page, _env) = page_with(&[
        (
            "throw.js",
            "setTimeout(() => { throw new RangeError('boom'); }, 0);",
        ),
        ("syntax.js", "this is not javascript"),
    ]);
    let out = run(
        &mut page,
        r#"<script>
        let n = 0;
        const done = () => { if (++n === 3) console.log('DONE'); };
        const a = new Worker('throw.js');
        a.onerror = (e) => { console.log('error ' + e.message + ' ' + e.filename + ':' + e.lineno); e.preventDefault(); done(); };
        const b = new Worker('syntax.js');
        b.addEventListener('error', (e) => { console.log('syntax ' + e.type + ' ' + (e instanceof ErrorEvent)); done(); });
        const c = new Worker('missing.js');
        c.onerror = (e) => { console.log('missing ' + e.type + ' ' + (e instanceof ErrorEvent)); done(); };
        try { new Worker('https://b.test/x.js'); } catch (e) { console.log('cross-origin ' + e.name); }
        try { new Worker('http://[bad'); } catch (e) { console.log('bad url ' + e.name); }
        </script>"#,
    );
    let text = lines(&out);
    assert!(
        text.contains("error Uncaught RangeError: boom https://a.test/throw.js:1"),
        "{text}"
    );
    assert!(text.contains("syntax error false"), "{text}");
    assert!(text.contains("missing error false"), "{text}");
    assert!(text.contains("cross-origin SecurityError"), "{text}");
    assert!(text.contains("bad url SyntaxError"), "{text}");
}

#[test]
fn import_scripts_and_module_workers() {
    let (mut page, _env) = page_with(&[
        ("lib.js", "var fromLib = 40;"),
        (
            "classic.js",
            "importScripts('lib.js'); postMessage('classic ' + (fromLib + 2));",
        ),
        ("dep.mjs", "export const answer = 42;"),
        (
            "mod.mjs",
            "import { answer } from './dep.mjs'; const m = await import('./dep.mjs'); let e = ''; try { importScripts('lib.js'); } catch (x) { e = x.name; } postMessage('module ' + answer + ' ' + m.answer + ' ' + e);",
        ),
    ]);
    let out = run(
        &mut page,
        r#"<script>
        let n = 0;
        const log = (e) => { console.log(e.data); if (++n === 2) console.log('DONE'); };
        new Worker('classic.js').onmessage = log;
        new Worker('mod.mjs', { type: 'module' }).onmessage = log;
        </script>"#,
    );
    assert!(out.contains(&"classic 42".to_owned()), "{}", lines(&out));
    assert!(
        out.contains(&"module 42 42 TypeError".to_owned()),
        "{}",
        lines(&out)
    );
}

/// What an `import()` in a worker requests is a module script: in CORS mode,
/// and refused if its type is not a script's.
#[test]
fn dynamic_imports_of_workers_are_module_requests() {
    let (mut page, env) = page_with(&[(
        "mod.mjs",
        "import('./dep.txt').then(() => postMessage('loaded'), () => postMessage('refused'));",
    )]);
    env.insert(
        &format!("{ORIGIN}/dep.txt"),
        "text/plain",
        &b"export default 1;"[..],
    );
    let out = run(
        &mut page,
        r#"<script>
        new Worker('mod.mjs', { type: 'module' }).onmessage = (e) => {
          console.log(e.data); console.log('DONE');
        };
        </script>"#,
    );
    assert!(out.contains(&"refused".to_owned()), "{}", lines(&out));
}

#[test]
fn fetch_works_in_workers() {
    let (mut page, env) = page_with(&[(
        "f.js",
        "fetch('data.txt').then((r) => r.text()).then((t) => postMessage('fetched ' + t)); const x = new XMLHttpRequest(); x.open('GET', 'data.txt', false); x.send(); postMessage('xhr ' + x.responseText);",
    )]);
    env.insert(&format!("{ORIGIN}/data.txt"), "text/plain", &b"hello"[..]);
    let out = run(
        &mut page,
        r#"<script>
        let n = 0;
        new Worker('f.js').onmessage = (e) => { console.log(e.data); if (++n === 2) console.log('DONE'); };
        </script>"#,
    );
    assert!(out.contains(&"fetched hello".to_owned()), "{}", lines(&out));
    assert!(out.contains(&"xhr hello".to_owned()), "{}", lines(&out));
}

#[test]
fn console_is_forwarded_with_a_label() {
    let (mut page, _env) = page_with(&[("c.js", "console.log('from worker'); postMessage(0);")]);
    let out = run(
        &mut page,
        "<script>new Worker('c.js', { name: 'logger' }).onmessage = () => setTimeout(() => console.log('DONE'), 0);</script>",
    );
    assert!(
        out.contains(&"[Worker logger] from worker".to_owned()),
        "{}",
        lines(&out)
    );
}

#[test]
fn broadcast_channel_reaches_workers_and_other_pages() {
    let (mut page, _env) = page_with(&[(
        "bc.js",
        "const bc = new BroadcastChannel('ch'); bc.onmessage = (e) => bc.postMessage('worker saw ' + e.data + ' from ' + e.origin); postMessage('ready');",
    )]);
    let out = run(
        &mut page,
        r#"<script>
        const bc = new BroadcastChannel('ch');
        const other = new BroadcastChannel('other');
        other.onmessage = () => console.log('wrong channel');
        const self2 = new BroadcastChannel('ch');
        self2.onmessage = (e) => console.log('same page ' + e.data);
        bc.onmessage = (e) => { console.log(e.data); console.log('DONE'); };
        new Worker('bc.js').onmessage = () => bc.postMessage('hi');
        </script>"#,
    );
    let text = lines(&out);
    assert!(text.contains("worker saw hi from https://a.test"), "{text}");
    assert!(text.contains("same page hi"), "{text}");
    assert!(!text.contains("wrong channel"), "{text}");
}

#[test]
fn shared_workers_are_shared_between_pages_of_a_cluster() {
    let cluster = rustomium_bindings::workers::Cluster::new_shared();
    let script = "let n = 0; onconnect = (e) => { const p = e.ports[0]; p.postMessage('client ' + (++n) + ' ' + (e.source === p)); };";
    let (mut a, _env_a) = page_with(&[("sw.js", script)]);
    let (mut b, _env_b) = page_with(&[("sw.js", script)]);
    a.set_agent_cluster(cluster.clone());
    b.set_agent_cluster(cluster.clone());
    let html = "<script>const s = new SharedWorker('sw.js', 'counter'); s.port.onmessage = (e) => { console.log(e.data); console.log('DONE'); };</script>";
    let out_a = run(&mut a, html);
    let out_b = run(&mut b, html);
    assert!(
        out_a.contains(&"client 1 true".to_owned()),
        "{}",
        lines(&out_a)
    );
    assert!(
        out_b.contains(&"client 2 true".to_owned()),
        "{}",
        lines(&out_b)
    );
    assert_eq!(cluster.live_workers(), 1);
    drop(a);
    drop(b);
    let deadline = Instant::now() + Duration::from_secs(5);
    while cluster.live_workers() > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        cluster.live_workers(),
        0,
        "the shared worker ends with its last owner"
    );
}

#[test]
fn nested_and_data_url_workers() {
    let (mut page, _env) = page_with(&[
        (
            "outer.js",
            "const inner = new Worker('inner.js'); inner.onmessage = (e) => postMessage('outer got ' + e.data);",
        ),
        ("inner.js", "postMessage('inner ' + location.pathname);"),
    ]);
    let out = run(
        &mut page,
        r#"<script>
        let n = 0;
        const log = (e) => { console.log(e.data); if (++n === 2) console.log('DONE'); };
        new Worker('outer.js').onmessage = log;
        new Worker('data:text/javascript,postMessage(%22data%20%22%2Bself.origin)').onmessage = log;
        </script>"#,
    );
    assert!(
        out.contains(&"outer got inner /inner.js".to_owned()),
        "{}",
        lines(&out)
    );
    // A data: URL worker has an opaque origin (HTML "set up a worker
    // environment settings object").
    assert!(out.contains(&"data null".to_owned()), "{}", lines(&out));
}

/// A worker started from an object URL has its creator's origin (object
/// URLs stand for blob: URLs, which are data: URLs in this engine), one
/// from a plain data: URL an opaque origin; both are secure contexts of a
/// secure page, and their worker prelude runs to the end.
#[test]
fn object_url_workers_keep_the_creator_origin() {
    let (mut page, _env) = page_with(&[]);
    let probe = "postMessage([self.origin, isSecureContext, typeof caches, typeof PerformanceObserver, typeof performance.mark, typeof crypto.subtle].join(' '));";
    let html = format!(
        r#"<script>
        const out = [];
        const log = (what) => (e) => {{ out.push(what + ' ' + e.data); if (out.length === 3) {{ out.sort().forEach((l) => console.log(l)); console.log('DONE'); }} }};
        const url = URL.createObjectURL(new Blob([{probe:?}], {{ type: 'text/javascript' }}));
        new Worker(url).onmessage = log('blob');
        // Revoking right after the constructor does not change the worker.
        URL.revokeObjectURL(url);
        new Worker('data:text/javascript,' + encodeURIComponent({probe:?})).onmessage = log('data');
        // The same text as a revoked object URL is a plain data: URL.
        new Worker(url).onmessage = log('revoked');
        </script>"#
    );
    let out = run(&mut page, &html);
    let text = lines(&out);
    assert!(!text.contains("prelude failed"), "{text}");
    assert!(
        out.contains(&"blob https://a.test true object function function object".to_owned()),
        "{text}"
    );
    assert!(
        out.contains(&"data null true object function function object".to_owned()),
        "{text}"
    );
    assert!(
        out.contains(&"revoked null true object function function object".to_owned()),
        "{text}"
    );
}

#[test]
fn close_ends_the_worker() {
    let (mut page, _env) = page_with(&[(
        "close.js",
        "onmessage = (e) => { if (e.data === 'close') { close(); postMessage('after close'); } else postMessage('alive'); };",
    )]);
    let out = run(
        &mut page,
        r#"<script>
        const w = new Worker('close.js');
        w.onmessage = (e) => console.log(e.data);
        w.postMessage('ping');
        w.postMessage('close');
        setTimeout(() => { w.postMessage('ping'); setTimeout(() => console.log('DONE'), 300); }, 300);
        </script>"#,
    );
    let alive = out.iter().filter(|l| *l == "alive").count();
    assert_eq!(alive, 1, "{}", lines(&out));
    assert!(!out.contains(&"after close".to_owned()), "{}", lines(&out));
}

#[test]
fn window_realms_load_the_workers_prelude_on_first_use() {
    let (mut page, _env) = page_with(&[]);
    let out = run(
        &mut page,
        r#"<script>
        // A stub until first used, but described as the data property it
        // stands for (the lookup loads the prelude).
        const d = Object.getOwnPropertyDescriptor(window, 'MessageChannel');
        const lazy = typeof d.value === 'function' && d.writable && !d.enumerable;
        const inNav = 'serviceWorker' in navigator;
        const ch = new MessageChannel();
        const after = Object.getOwnPropertyDescriptor(window, 'MessageChannel');
        ch.port2.onmessage = (e) => {
          console.log([lazy, inNav, 'value' in after, typeof Worker, typeof BroadcastChannel,
            e.data, ch.port1 instanceof MessagePort].join(' '));
          console.log('DONE');
        };
        ch.port1.postMessage('ping');
        </script>"#,
    );
    assert!(
        out.contains(&"true true true function function ping true".to_owned()),
        "{}",
        lines(&out)
    );
}

#[test]
fn worker_realms_have_the_slim_binding_set() {
    let (mut page, _env) = page_with(&[(
        "slim.js",
        r#"
        const before = Object.getOwnPropertyDescriptor(self, 'Blob');
        postMessage([
          typeof before.value, typeof Node, typeof HTMLElement, typeof CSSStyleDeclaration,
          typeof getComputedStyle, new Blob(['abc']).size, typeof new Blob([]).stream,
          typeof indexedDB.open, typeof caches.open, typeof navigator.storage.estimate,
          typeof performance.mark, typeof FormData, typeof structuredClone, typeof MessageEvent,
          typeof crypto.subtle, typeof ReadableStream,
        ].join('|'));
        "#,
    )]);
    let out = run(
        &mut page,
        "<script>new Worker('slim.js').onmessage = (e) => { console.log(e.data); console.log('DONE'); };</script>",
    );
    let expected = "function|undefined|undefined|undefined|undefined|3|function|function|function|function|function|function|function|function|object|function";
    assert!(out.contains(&expected.to_owned()), "{}", lines(&out));
}

/// The process working set in bytes (Windows: through PowerShell; Linux:
/// `/proc/self/status`).
fn working_set() -> Option<u64> {
    if cfg!(windows) {
        let out = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!("(Get-Process -Id {}).WorkingSet64", std::process::id()),
            ])
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    } else {
        let s = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = s.lines().find(|l| l.starts_with("VmRSS:"))?;
        let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        Some(kb * 1024)
    }
}

/// Measurements for the worker layer (run manually, in release:
/// `cargo test --release -p rustomium-script --test workers -- --ignored
/// --nocapture worker_cost_report`): the page start-up time and the
/// working set of 20 idle workers.
#[test]
#[ignore = "measurement, run manually"]
fn worker_cost_report() {
    // Page start-up: a page that never touches workers.
    const PAGES: u32 = 40;
    let mut warm = Page::new(PageOptions {
        url: format!("{ORIGIN}/index.html"),
        ..PageOptions::default()
    });
    warm.load("<p>warm</p>", 1000.0);
    drop(warm);
    let t = Instant::now();
    for _ in 0..PAGES {
        let mut p = Page::new(PageOptions {
            url: format!("{ORIGIN}/index.html"),
            ..PageOptions::default()
        });
        p.load("<p>x</p><script>document.title = 'x';</script>", 1000.0);
    }
    let per_page = t.elapsed().as_secs_f64() * 1000.0 / f64::from(PAGES);
    println!("page start-up (Page::new + tiny document): {per_page:.2} ms/page");
    let t = Instant::now();
    for _ in 0..PAGES {
        let p = Page::new(PageOptions {
            url: format!("{ORIGIN}/index.html"),
            ..PageOptions::default()
        });
        drop(p);
    }
    let per_page = t.elapsed().as_secs_f64() * 1000.0 / f64::from(PAGES);
    println!("Page::new + drop: {per_page:.2} ms/page");

    // Memory of N idle workers.
    const N: usize = 20;
    let (mut page, _env) = page_with(&[("idle.js", "postMessage('ready');")]);
    std::thread::sleep(Duration::from_millis(300));
    let before = working_set().unwrap_or(0);
    let out = run(
        &mut page,
        &format!(
            "<script>let n = 0; window.ws = []; for (let i = 0; i < {N}; i++) {{ const w = new Worker('idle.js'); ws.push(w); w.onmessage = () => {{ if (++n === {N}) console.log('DONE'); }}; }}</script>"
        ),
    );
    assert!(out.contains(&"DONE".to_owned()), "{}", lines(&out));
    std::thread::sleep(Duration::from_millis(500));
    let after = working_set().unwrap_or(0);
    let delta = after.saturating_sub(before) as f64 / (1024.0 * 1024.0);
    println!(
        "{N} idle workers: working set +{delta:.1} MiB ({:.2} MiB per worker)",
        delta / N as f64
    );
}

#[test]
fn canvas_objects_cross_threads_and_offscreen_presents_in_the_page() {
    let (mut page, _env) = page_with(&[(
        "w.js",
        r#"
        onmessage = (e) => {
          const [data, bitmap, oc] = e.data;
          const ctx = oc.getContext('2d');
          ctx.drawImage(bitmap, 0, 0);
          ctx.putImageData(data, 4, 0);
          const px = (x) => Array.from(ctx.getImageData(x, 0, 1, 1).data).join(',');
          // The frame reaches the placeholder after this task.
          setTimeout(() => postMessage([px(0), px(4), bitmap.width, oc.width].join(' ')), 50);
        };
        "#,
    )]);
    let out = run(
        &mut page,
        r#"<canvas id=c width=8 height=4></canvas><script>
        const src = new OffscreenCanvas(4, 4);
        const s = src.getContext('2d'); s.fillStyle = '#00f'; s.fillRect(0, 0, 4, 4);
        const bitmap = src.transferToImageBitmap();
        const data = new ImageData(new Uint8ClampedArray([255, 0, 0, 255]), 1);
        const oc = document.getElementById('c').transferControlToOffscreen();
        const w = new Worker('w.js');
        w.onmessage = (e) => { console.log(e.data); console.log(bitmap.width + ' ' + oc.width); console.log('DONE'); };
        w.postMessage([data, bitmap, oc], [bitmap, oc]);
        </script>"#,
    );
    assert!(
        out.contains(&"0,0,255,255 255,0,0,255 4 8".to_owned()),
        "{}",
        lines(&out)
    );
    assert!(out.contains(&"0 0".to_owned()), "{}", lines(&out));
    // The page's <canvas> shows the worker's drawing.
    let node = page.with_dom(|dom, _| {
        dom.all_nodes().find(|&n| {
            dom.element(n)
                .is_some_and(|e| e.attribute("id") == Some("c"))
        })
    });
    let node = node.expect("canvas element");
    let image = rustomium_bindings::canvas::canvas_image(page.env(), node).expect("a frame");
    assert_eq!((image.width(), image.height()), (8, 4));
    assert!(rustomium_bindings::canvas::canvas_nodes(page.env()).contains(&node));
}

#[test]
fn crypto_keys_cross_to_workers() {
    // The worker signs with a non-extractable key it received and sends
    // the signature and its own key pair back.
    let (mut page, _env) = page_with(&[(
        "k.js",
        "onmessage = async (e) => {
           const sig = await crypto.subtle.sign('Ed25519', e.data.privateKey, new Uint8Array([1]));
           const mine = await crypto.subtle.generateKey('Ed25519', false, ['sign', 'verify']);
           const sig2 = await crypto.subtle.sign('Ed25519', mine.privateKey, new Uint8Array([2]));
           postMessage({ sig, extractable: e.data.privateKey.extractable, mine: mine.publicKey, sig2 });
         };",
    )]);
    let out = run(
        &mut page,
        "<script>
         (async () => {
           const s = crypto.subtle;
           const pair = await s.generateKey('Ed25519', false, ['sign', 'verify']);
           const w = new Worker('k.js');
           w.onmessage = async (e) => {
             const d = e.data;
             console.log('worker', d.extractable,
               await s.verify('Ed25519', pair.publicKey, d.sig, new Uint8Array([1])),
               d.mine instanceof CryptoKey, d.mine.type,
               await s.verify('Ed25519', d.mine, d.sig2, new Uint8Array([2])));
             console.log('DONE');
           };
           w.postMessage(pair);
         })().catch((e) => { console.log('FAILED ' + e.name + ' ' + e.message); console.log('DONE'); });
         </script>",
    );
    assert!(
        out.contains(&"worker false true true public true".to_owned()),
        "{}",
        lines(&out)
    );
}

/// A worker started from an object URL inherits the page's
/// `Integrity-Policy`, which applies to what it imports.
#[test]
fn worker_imports_obey_the_integrity_policy() {
    use rustomium_bindings::integrity::{Policies, set_policies};
    let html = r#"<script>
        let n = 0;
        const log = (e) => { console.log(e.data); if (++n === 2) console.log('DONE'); };
        const start = (source, options) => {
          const url = URL.createObjectURL(new Blob([source], { type: 'text/javascript' }));
          new Worker(url, options).onmessage = log;
        };
        start(`import('https://a.test/dep.mjs')
          .then((m) => postMessage('module ' + m.answer), () => postMessage('module refused'));`,
          { type: 'module' });
        start(`try { importScripts('https://a.test/lib.js'); postMessage('classic ' + fromLib); }
          catch (e) { postMessage('classic ' + e.name); }`);
        </script>"#;
    for (policy, expected) in [
        (None, ["classic 40", "module 42"]),
        (
            Some("blocked-destinations=(script)"),
            ["classic NetworkError", "module refused"],
        ),
    ] {
        let (mut page, _env) = page_with(&[
            ("lib.js", "var fromLib = 40;"),
            ("dep.mjs", "export const answer = 42;"),
        ]);
        let document = page.with_dom(|_, d| d);
        let policies = Policies::from_headers(&format!("{ORIGIN}/index.html"), &|name| {
            policy
                .filter(|_| name == "integrity-policy")
                .map(str::to_owned)
        });
        set_policies(page.env(), Some(document), policies);
        let out = run(&mut page, html);
        for line in expected {
            assert!(out.contains(&line.to_owned()), "{line}: {}", lines(&out));
        }
    }
}

/// What a script of another origin throws is not told to the worker.
#[test]
fn errors_of_imported_scripts_of_other_origins_are_muted() {
    let (mut page, env) = page_with(&[
        (
            "w.js",
            "for (const u of ['throw.js', 'syntax.js', 'https://b.test/throw.js', 'https://b.test/syntax.js']) {
               try { importScripts(u); } catch (e) { postMessage([u, e.constructor.name, e.name].join(' ')); }
             }
             postMessage('DONE');",
        ),
        ("throw.js", "throw new RangeError('secret');"),
        ("syntax.js", "(;"),
    ]);
    for (path, body) in [
        ("throw.js", "throw new RangeError('secret');"),
        ("syntax.js", "(;"),
    ] {
        let url = format!("https://b.test/{path}");
        env.insert(&url, "text/javascript", body.as_bytes());
    }
    let out = run(
        &mut page,
        "<script>const w = new Worker('w.js'); w.onmessage = (e) => console.log(e.data);</script>",
    );
    assert_eq!(
        out,
        [
            "throw.js RangeError RangeError",
            "syntax.js SyntaxError SyntaxError",
            "https://b.test/throw.js DOMException NetworkError",
            "https://b.test/syntax.js DOMException NetworkError",
            "DONE",
        ]
    );
}
