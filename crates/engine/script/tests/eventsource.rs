//! `EventSource` over a fake embedder stream ([`ViewHost::net_stream`]):
//! the request it makes, parsing chunks split anywhere, event order and
//! state, reconnection with `Last-Event-ID` after the `retry` time, failing
//! the connection, `close()`, garbage collection while the stream is the
//! only reference, and streams ending with their page. The real network
//! path is tested in `rustomium-net` and `rustomium-renderer`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use rustomium_bindings::netstream::{StreamEvent, StreamHandle, StreamOptions, StreamSink};
use rustomium_script::{NetRequest, NetResponse, Page, PageOptions, ViewHost};

#[derive(Debug, Default)]
struct Calls(Mutex<Vec<String>>);

impl Calls {
    fn push(&self, s: String) {
        self.0.lock().unwrap().push(s);
    }
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

#[derive(Debug)]
struct FakeStream(Arc<Calls>, usize);

impl StreamHandle for FakeStream {
    fn consumed(&self, bytes: u64) {
        self.0.push(format!("consumed {} {bytes}", self.1));
    }
}

impl Drop for FakeStream {
    fn drop(&mut self) {
        self.0.push(format!("dropped {}", self.1));
    }
}

#[derive(Default)]
struct FakeHost {
    calls: Arc<Calls>,
    sinks: RefCell<Vec<StreamSink>>,
}

impl std::fmt::Debug for FakeHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FakeHost")
    }
}

impl ViewHost for FakeHost {
    fn net_stream(
        &self,
        request: NetRequest,
        options: StreamOptions,
        sink: StreamSink,
    ) -> Option<Result<Box<dyn StreamHandle>, String>> {
        let n = self.sinks.borrow().len();
        self.calls.push(format!(
            "stream {n} {} {} {:?} {} {} {} long-lived={}",
            request.method,
            request.url,
            request.headers,
            request.mode,
            request.credentials,
            request.cache,
            options.long_lived
        ));
        self.sinks.borrow_mut().push(sink);
        Some(Ok(Box::new(FakeStream(self.calls.clone(), n))))
    }
}

struct Harness {
    page: Page,
    host: Rc<FakeHost>,
}

impl Harness {
    fn new(url: &str, script: &str) -> Harness {
        let host = Rc::new(FakeHost::default());
        let view: Rc<dyn ViewHost> = host.clone();
        let mut page = Page::new(PageOptions {
            url: url.into(),
            view: Some(view),
            ..PageOptions::default()
        });
        page.feed(&format!(
            "<!doctype html><body><script>\n\
             const log = (...a) => console.log(a.join(' '));\n\
             try {{ {script} }} catch (e) {{ log('error', e.name, e.message); }}\n</script>"
        ));
        page.finish();
        page.run_virtual(10.0);
        Harness { page, host }
    }

    /// Delivers `event` to stream `i` and runs the page (`ms` of virtual
    /// time).
    fn event(&mut self, i: usize, event: StreamEvent) {
        let sink = self.host.sinks.borrow()[i].clone();
        sink(event);
        self.page.run_virtual(10.0);
    }

    fn head(&mut self, i: usize, status: u16, content_type: &str) {
        self.event(
            i,
            StreamEvent::Head(NetResponse {
                status,
                status_text: "OK".into(),
                url: "http://site.test/final".into(),
                kind: "basic".into(),
                headers: vec![("content-type".into(), content_type.into())],
                ..NetResponse::default()
            }),
        );
    }

    fn chunk(&mut self, i: usize, bytes: &[u8]) {
        self.event(i, StreamEvent::Chunk(bytes.to_vec()));
    }

    fn eval(&mut self, script: &str) {
        self.page.eval(script).unwrap();
        self.page.run_virtual(10.0);
    }

    fn logs(&mut self) -> Vec<String> {
        self.page
            .take_console()
            .into_iter()
            .filter(|m| m.level == "log")
            .map(|m| m.text)
            .collect()
    }
}

#[test]
fn the_constructor_and_the_request() {
    let mut h = Harness::new(
        "http://site.test/dir/page.html",
        r"
        try { new EventSource('http://['); } catch (e) { log('bad', e.name, e instanceof DOMException); }
        try { EventSource('x'); } catch (e) { log('call', e.name); }
        const a = new EventSource('events?x=1');
        const b = new EventSource({ toString: () => '/b' }, { withCredentials: true });
        log(a.url, a.readyState, a.withCredentials, b.url, b.withCredentials);
        log(Object.prototype.toString.call(a), a instanceof EventTarget, EventSource.CONNECTING,
            EventSource.OPEN, a.CLOSED, EventSource.length, a.onmessage, typeof a.close);
        log(Object.keys(EventSource.prototype).sort().join(','));
        ",
    );
    assert_eq!(
        h.logs(),
        [
            "bad SyntaxError true",
            "call TypeError",
            "http://site.test/dir/events?x=1 0 false http://site.test/b true",
            "[object EventSource] true 0 1 2 1  function",
            "CLOSED,CONNECTING,OPEN,close,onerror,onmessage,onopen,readyState,url,withCredentials",
        ]
    );
    assert_eq!(
        h.host.calls.take(),
        [
            r#"stream 0 GET http://site.test/dir/events?x=1 [("accept", "text/event-stream")] cors same-origin no-store long-lived=true"#,
            r#"stream 1 GET http://site.test/b [("accept", "text/event-stream")] cors include no-store long-lived=true"#,
        ]
    );
}

#[test]
fn events_reconnection_and_garbage_collection() {
    let mut h = Harness::new(
        "http://site.test/",
        r"
        // Only the stream keeps the event source alive.
        (() => { const es = new EventSource('/events');
        es.onopen = (e) => log('open', es.readyState, e.isTrusted);
        es.onmessage = (e) => log('message', JSON.stringify(e.data), e.lastEventId, e.origin, e.isTrusted, e.constructor.name);
        es.addEventListener('ping', (e) => log('ping', e.data, e.lastEventId));
        es.onerror = (e) => log('error', es.readyState); })();
        ",
    );
    h.host.calls.take();
    h.head(0, 200, "text/event-stream; charset=utf-8");
    assert_eq!(h.logs(), ["open 1 true"]);
    h.page.collect_garbage();
    // A UTF-8 sequence and a CR LF split across chunks, a BOM.
    h.chunk(0, b"\xEF\xBB\xBFdata: caf\xC3");
    h.chunk(0, b"\xA9\r");
    h.chunk(
        0,
        b"\n\r\nretry: 50\nid: 3\nevent: ping\ndata: p\n\n: comment\ndata\n\n",
    );
    h.page.collect_garbage();
    h.chunk(0, b"data: last\n\n");
    assert_eq!(
        h.logs(),
        [
            "message \"café\"  http://site.test true MessageEvent",
            "ping p 3",
            "message \"\" 3 http://site.test true MessageEvent",
            "message \"last\" 3 http://site.test true MessageEvent",
        ]
    );
    let calls = h.host.calls.take();
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert!(calls.iter().all(|c| c.starts_with("consumed 0 ")));
    // The end of the stream: error, then a new request after `retry`.
    h.event(0, StreamEvent::End);
    assert_eq!(h.logs(), ["error 0"]);
    h.page.run_virtual(100.0);
    assert_eq!(
        h.host.calls.take(),
        [
            // (The ended stream's handle is released.)
            "dropped 0",
            r#"stream 1 GET http://site.test/events [("accept", "text/event-stream"), ("last-event-id", "3")] cors same-origin no-store long-lived=true"#
        ]
    );
    h.head(1, 200, "text/event-stream");
    h.chunk(1, b"data: again\n\n");
    assert_eq!(
        h.logs(),
        [
            "open 1 true",
            "message \"again\" 3 http://site.test true MessageEvent"
        ]
    );
    // A transient network error reconnects too.
    h.event(1, StreamEvent::error("connection reset"));
    assert_eq!(h.logs(), ["error 0"]);
    h.page.run_virtual(100.0);
    assert_eq!(h.host.sinks.borrow().len(), 3);
}

#[test]
fn failing_the_connection_and_close() {
    let mut h = Harness::new(
        "http://site.test/",
        r"
        window.a = new EventSource('/a');
        window.b = new EventSource('/b');
        window.c = new EventSource('/c');
        window.d = new EventSource('/d');
        for (const [n, s] of [['a', a], ['b', b], ['c', c], ['d', d]]) {
          s.onopen = () => log(n, 'open');
          s.onerror = () => log(n, 'error', s.readyState);
          s.onmessage = (e) => log(n, 'message', e.data);
        }
        ",
    );
    h.host.calls.take();
    h.head(0, 200, "text/plain");
    h.head(1, 404, "text/event-stream");
    h.event(2, StreamEvent::fatal("blocked by CORS policy"));
    assert_eq!(h.logs(), ["a error 2", "b error 2", "c error 2"]);
    let mut calls = h.host.calls.take();
    calls.sort();
    assert_eq!(calls, ["dropped 0", "dropped 1", "dropped 2"]);
    h.page.run_virtual(10_000.0);
    assert_eq!(h.host.sinks.borrow().len(), 4, "no reconnection");
    // close(): the stream is cancelled and nothing more is dispatched.
    h.head(3, 200, "text/event-stream");
    h.eval("d.close(); log('d', d.readyState);");
    h.chunk(3, b"data: late\n\n");
    assert_eq!(h.logs(), ["d open", "d 2"]);
    assert_eq!(h.host.calls.take(), ["dropped 3"]);
}

#[test]
fn streams_end_with_their_page_and_window_stop() {
    let mut h = Harness::new(
        "http://site.test/",
        "window.a = new EventSource('/a'); a.onerror = () => log('error', a.readyState); window.b = new EventSource('/b');",
    );
    h.host.calls.take();
    h.eval("a.close(); window.stop();");
    // window.stop() aborts b (a was closed): it fails without reconnecting.
    assert_eq!(h.host.calls.take(), ["dropped 0", "dropped 1"]);
    h.eval("window.c = new EventSource('/c');");
    let calls = h.host.calls.clone();
    calls.take();
    drop(h);
    assert_eq!(calls.take(), ["dropped 2"]);
}
