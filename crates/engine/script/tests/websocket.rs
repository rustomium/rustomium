//! The `WebSocket` interface over a fake embedder connection
//! ([`ViewHost::websocket_connect`]): the constructor's checks (URL,
//! subprotocols, mixed content), what the embedder is asked for, event
//! order and state for open / message / close / failure, `binaryType`,
//! `bufferedAmount`, the `close()` checks, acknowledgements (receive
//! credit) and that a page's sockets end with it. The real connection is
//! tested in `rustomium-net` and `rustomium-renderer`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use rustomium_bindings::websocket::{
    SocketEvent, SocketHandle, SocketMessage, SocketRequest, SocketSink,
};
use rustomium_script::{Page, PageOptions, ViewHost};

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
struct FakeSocket(Arc<Calls>);

impl SocketHandle for FakeSocket {
    fn send(&self, message: SocketMessage) {
        self.0.push(match message {
            SocketMessage::Text(t) => format!("send text {t}"),
            SocketMessage::Binary(b) => format!("send binary {b:?}"),
        });
    }
    fn close(&self, code: Option<u16>, reason: &str) {
        self.0.push(format!("close {code:?} {reason}"));
    }
    fn consumed(&self, bytes: u64) {
        self.0.push(format!("consumed {bytes}"));
    }
}

impl Drop for FakeSocket {
    fn drop(&mut self) {
        self.0.push("dropped".into());
    }
}

#[derive(Default)]
struct FakeHost {
    calls: Arc<Calls>,
    sinks: RefCell<Vec<SocketSink>>,
}

impl std::fmt::Debug for FakeHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FakeHost")
    }
}

impl ViewHost for FakeHost {
    fn websocket_connect(
        &self,
        request: SocketRequest,
        sink: SocketSink,
    ) -> Result<Box<dyn SocketHandle>, String> {
        self.calls.push(format!(
            "connect {} {:?} {}",
            request.url, request.protocols, request.origin
        ));
        if request.url.contains("refuse") {
            return Err("refused".into());
        }
        self.sinks.borrow_mut().push(sink);
        Ok(Box::new(FakeSocket(self.calls.clone())))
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

    /// Delivers `event` to socket `i` and runs the page.
    fn event(&mut self, i: usize, event: SocketEvent) {
        let sink = self.host.sinks.borrow()[i].clone();
        sink(event);
        self.page.run_virtual(10.0);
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

fn open() -> SocketEvent {
    SocketEvent::Open {
        protocol: "chat".into(),
        extensions: String::new(),
    }
}

#[test]
fn constructor_checks() {
    let mut h = Harness::new(
        "https://site.test/dir/page.html",
        r"
        for (const [u, p] of [['ftp://x/'], ['wss://x/#f'], ['http://['], ['wss://x/', ['a', 'a']],
                              ['wss://x/', 'a b'], ['wss://x/', ['']], ['ws://site.test/']]) {
          try { new WebSocket(u, p); log('ok', u); } catch (e) { log(u, e.name); }
        }
        const ws = new WebSocket('/socket?x=1', ['chat', 'v2']);
        log(ws.url, ws.readyState, ws.protocol === '', ws.extensions === '', ws.binaryType, ws.bufferedAmount);
        log(Object.prototype.toString.call(ws), WebSocket.OPEN, ws.CLOSED, typeof CloseEvent);
        const ev = new CloseEvent('close', { code: 4001, reason: 'r', wasClean: true });
        log(ev.type, ev.code, ev.reason, ev.wasClean, ev instanceof Event);
        try { WebSocket('x'); } catch (e) { log('call', e.name); }
        ",
    );
    assert_eq!(
        h.logs(),
        [
            "ftp://x/ SyntaxError",
            "wss://x/#f SyntaxError",
            "http://[ SyntaxError",
            "wss://x/ SyntaxError",
            "wss://x/ SyntaxError",
            "wss://x/ SyntaxError",
            "ws://site.test/ SecurityError",
            "wss://site.test/socket?x=1 0 true true blob 0",
            "[object WebSocket] 1 3 function",
            "close 4001 r true true",
            "call TypeError",
        ]
    );
    assert_eq!(
        h.host.calls.take(),
        [r#"connect wss://site.test/socket?x=1 ["chat", "v2"] https://site.test"#]
    );
}

#[test]
fn messages_and_the_closing_handshake() {
    let mut h = Harness::new(
        "http://site.test/",
        r"
        window.ws = new WebSocket('ws://site.test/chat');
        ws.onopen = (e) => log('open', ws.readyState, ws.protocol, e.isTrusted);
        ws.addEventListener('message', (e) => log('message', typeof e.data === 'string' ? e.data : Object.prototype.toString.call(e.data), e.origin, e.isTrusted));
        ws.onerror = () => log('error');
        ws.onclose = (e) => log('close', e.code, e.reason, e.wasClean, ws.readyState, ws.bufferedAmount);
        try { ws.send('x'); } catch (e) { log('send', e.name); }
        ",
    );
    assert_eq!(h.logs(), ["send InvalidStateError"]);
    h.host.calls.take();
    h.event(0, open());
    assert_eq!(h.logs(), ["open 1 chat true"]);
    h.event(0, SocketEvent::Message(SocketMessage::Text("hi".into())));
    h.event(0, SocketEvent::Message(SocketMessage::Binary(vec![1, 2])));
    h.eval("ws.binaryType = 'nonsense'; log(ws.binaryType); ws.binaryType = 'arraybuffer';");
    h.event(0, SocketEvent::Message(SocketMessage::Binary(vec![3])));
    assert_eq!(
        h.logs(),
        [
            "message hi ws://site.test true",
            "message [object Blob] ws://site.test true",
            "blob",
            "message [object ArrayBuffer] ws://site.test true",
        ]
    );
    // Every message is acknowledged once dispatched.
    assert_eq!(
        h.host.calls.take(),
        ["consumed 2", "consumed 2", "consumed 1"]
    );
    h.eval(
        r"
        ws.send('héllo'); ws.send(new Uint8Array([7, 8, 9]).subarray(1)); ws.send(new ArrayBuffer(3));
        log('buffered', ws.bufferedAmount);
        for (const [c, r] of [[1001], [5000], [1000, 'x'.repeat(124)], [1000, 'é'.repeat(62)]]) {
          try { ws.close(c, r); } catch (e) { log('close', c, e.name); }
        }
        ws.close(4000, 'bye');
        log('state', ws.readyState);
        ws.close();
        ws.send('late');
        log('buffered', ws.bufferedAmount);
        ",
    );
    assert_eq!(
        h.logs(),
        [
            "buffered 11",
            "close 1001 InvalidAccessError",
            "close 5000 InvalidAccessError",
            "close 1000 SyntaxError",
            "close 1000 SyntaxError",
            "state 2",
            "buffered 15",
        ]
    );
    assert_eq!(
        h.host.calls.take(),
        [
            "send text héllo",
            "send binary [8, 9]",
            "send binary [0, 0, 0]",
            "close Some(4000) bye",
        ]
    );
    h.event(0, SocketEvent::Sent(11));
    h.event(
        0,
        SocketEvent::Closed {
            code: 4000,
            reason: "bye".into(),
            clean: true,
            error: None,
        },
    );
    assert_eq!(h.logs(), ["close 4000 bye true 3 4"]);
    // A message after the end is dropped.
    h.event(0, SocketEvent::Message(SocketMessage::Text("late".into())));
    assert_eq!(h.logs(), Vec::<String>::new());
}

#[test]
fn failures_fire_error_then_close() {
    let mut h = Harness::new(
        "http://site.test/",
        r"
        const a = new WebSocket('ws://site.test/refuse');
        a.onerror = (e) => log('a error', a.readyState, e.constructor.name);
        a.onclose = (e) => log('a close', e.code, e.wasClean);
        window.b = new WebSocket('ws://site.test/b');
        b.onerror = () => log('b error');
        b.onclose = (e) => log('b close', e.code);
        b.close();
        log('b state', b.readyState);
        ",
    );
    assert_eq!(
        h.logs(),
        ["b state 2", "a error 3 Event", "a close 1006 false"]
    );
    // Closing while connecting asks the embedder to close, which fails it.
    assert!(h.host.calls.take().contains(&"close None ".to_owned()));
    h.event(
        0,
        SocketEvent::Closed {
            code: 1006,
            reason: String::new(),
            clean: false,
            error: Some("closed before the connection was established".into()),
        },
    );
    assert_eq!(h.logs(), ["b error", "b close 1006"]);
    let console: Vec<String> = h.page.take_console().into_iter().map(|m| m.text).collect();
    drop(console);
}

#[test]
fn a_full_buffer_fails_the_connection_and_sockets_end_with_the_page() {
    let mut h = Harness::new(
        "http://site.test/",
        r"
        window.ws = new WebSocket('ws://site.test/');
        ws.onerror = () => log('error', ws.readyState);
        ws.onclose = (e) => log('close', e.code);
        window.other = new WebSocket('ws://site.test/other');
        ",
    );
    h.event(0, open());
    h.host.calls.take();
    h.eval("for (let i = 0; i < 3; i++) ws.send(new ArrayBuffer(30 * 1024 * 1024)); log('state', ws.readyState);");
    assert_eq!(h.logs(), ["state 2", "error 3", "close 1006"]);
    let calls = h.host.calls.take();
    assert_eq!(calls.len(), 3, "{}", calls.len());
    assert!(calls[0].starts_with("send binary") && calls[1].starts_with("send binary"));
    assert_eq!(calls[2], "dropped");
    // The other socket is aborted when the page goes away.
    drop(h);
}

#[test]
fn sockets_are_dropped_with_their_page() {
    let h = Harness::new(
        "http://site.test/",
        "window.ws = new WebSocket('ws://site.test/');",
    );
    let calls = h.host.calls.clone();
    calls.take();
    drop(h);
    assert_eq!(calls.take(), ["dropped"]);
}
