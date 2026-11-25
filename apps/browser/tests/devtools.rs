//! The Chrome DevTools Protocol server end to end: `rustomium --headless
//! --remote-debugging-port=0` driven over a real WebSocket, with pages from
//! a local HTTP server (DEV-002, DEV-004).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rustomium_devtools::ws::Client;
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(60);

/// The browser process, ended when dropped.
struct Browser {
    child: Child,
    /// `127.0.0.1:<port>`.
    addr: String,
    /// The browser target's WebSocket URL.
    browser_url: String,
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn launch(url: &str) -> Browser {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rustomium"))
        .args(["--headless", "--remote-debugging-port=0", url])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the browser starts");
    let stderr = child.stderr.take().expect("stderr");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else { break };
            eprintln!("[browser] {line}");
            if let Some(url) = line.strip_prefix("DevTools listening on ") {
                let _ = tx.send(url.trim().to_owned());
            }
        }
    });
    let browser_url = rx
        .recv_timeout(TIMEOUT)
        .expect("the browser prints its DevTools URL");
    let addr = browser_url
        .trim_start_matches("ws://")
        .split('/')
        .next()
        .unwrap()
        .to_owned();
    Browser {
        child,
        addr,
        browser_url,
    }
}

/// A plain HTTP GET (or PUT) of a DevTools endpoint; returns the body.
fn http(addr: &str, method: &str, path: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    write!(s, "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n\r\n").unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let status = out[9..12].parse().unwrap();
    let body = out.split_once("\r\n\r\n").map_or("", |(_, b)| b).to_owned();
    (status, body)
}

/// A local web server: `/` (a page that logs and fetches) and `/data.txt`.
fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut chunk) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buf).into_owned();
                let path = head.split(' ').nth(1).unwrap_or("/").to_owned();
                let (ty, body) = match path.as_str() {
                    "/data.txt" => ("text/plain", "the data body".to_owned()),
                    _ => (
                        "text/html; charset=utf-8",
                        "<!doctype html><title>served</title><h1>Served</h1>\
                         <script>console.log('page says', 42);\
                         fetch('/data.txt').then(r => r.text()).then(t => console.log('fetched', t));\
                         </script>"
                            .to_owned(),
                    ),
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: {ty}\r\nContent-Length: {}\r\n\
                     X-Test: yes\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    addr
}

/// A protocol client that keeps the events it sees.
struct Cdp {
    ws: Client,
    next: i64,
    events: Vec<Value>,
}

impl Cdp {
    fn connect(url: &str) -> Cdp {
        Cdp {
            ws: Client::connect(url, &[]).expect("WebSocket connects"),
            next: 1,
            events: Vec::new(),
        }
    }

    fn call_in(&mut self, session: Option<&str>, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        self.ws.send_text(&msg.to_string()).unwrap();
        let end = Instant::now() + TIMEOUT;
        loop {
            let text = self
                .ws
                .recv_text(end)
                .unwrap()
                .unwrap_or_else(|| panic!("no reply to {method}"));
            let v: Value = serde_json::from_str(&text).unwrap();
            if v["id"] == id {
                assert!(v.get("error").is_none(), "{method} failed: {v}");
                return v["result"].clone();
            }
            self.events.push(v);
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.call_in(None, method, params)
    }

    /// Waits for an event matching `pred` (seen before or arriving).
    fn wait_event(&mut self, method: &str, pred: impl Fn(&Value) -> bool) -> Value {
        let end = Instant::now() + TIMEOUT;
        loop {
            if let Some(i) = self
                .events
                .iter()
                .position(|e| e["method"] == method && pred(&e["params"]))
            {
                return self.events.remove(i);
            }
            match self.ws.recv_text(end).unwrap() {
                Some(t) => self.events.push(serde_json::from_str(&t).unwrap()),
                None => panic!("no {method} event; saw {:#?}", self.events),
            }
        }
    }
}

fn page_target(addr: &str) -> String {
    let (status, body) = http(addr, "GET", "/json/list");
    assert_eq!(status, 200);
    let list: Value = serde_json::from_str(&body).unwrap();
    let pages: Vec<&Value> = list
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["type"] == "page")
        .collect();
    assert_eq!(pages.len(), 1, "{list}");
    pages[0]["webSocketDebuggerUrl"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn runtime_console_and_exceptions() {
    let browser = launch("data:text/html,<title>start</title><p>hello");
    let (status, version) = http(&browser.addr, "GET", "/json/version");
    assert_eq!(status, 200);
    assert!(version.contains("rustOmium/"), "{version}");
    // The page has committed (its title is listed).
    let end = Instant::now() + TIMEOUT;
    while !http(&browser.addr, "GET", "/json/list")
        .1
        .contains("\"start\"")
    {
        assert!(Instant::now() < end, "the page did not load");
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut cdp = Cdp::connect(&page_target(&browser.addr));

    cdp.call("Runtime.enable", json!({}));
    let ctx = cdp.wait_event("Runtime.executionContextCreated", |p| {
        p["context"]["auxData"]["isDefault"] == true
    });
    let ctx = ctx["params"]["context"]["id"].as_u64().unwrap();

    // Values.
    let r = cdp.call("Runtime.evaluate", json!({"expression": "1+2"}));
    assert_eq!(
        r["result"],
        json!({"type": "number", "value": 3, "description": "3"})
    );
    let r = cdp.call(
        "Runtime.evaluate",
        json!({"expression": "document.title", "returnByValue": true}),
    );
    assert_eq!(r["result"]["value"], "start");
    let r = cdp.call(
        "Runtime.evaluate",
        json!({"expression": "({a: 1, b: [1, 2], c: 'x'})", "returnByValue": true}),
    );
    assert_eq!(r["result"]["value"], json!({"a": 1, "b": [1, 2], "c": "x"}));

    // An object handle with a preview, and its properties.
    let r = cdp.call(
        "Runtime.evaluate",
        json!({"expression": "({a: 1, b: [1, 2], c: 'x', get d() { return 4; }})", "generatePreview": true}),
    );
    let obj = &r["result"];
    assert_eq!(obj["type"], "object");
    assert_eq!(obj["className"], "Object");
    let names: Vec<&str> = obj["preview"]["properties"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["a", "b", "c", "d"]);
    assert_eq!(obj["preview"]["properties"][1]["value"], "Array(2)");
    assert_eq!(obj["preview"]["properties"][1]["subtype"], "array");
    let id = obj["objectId"].as_str().unwrap().to_owned();
    let props = cdp.call(
        "Runtime.getProperties",
        json!({"objectId": id, "ownProperties": true}),
    );
    let list = props["result"].as_array().unwrap();
    assert!(
        list.iter()
            .any(|p| p["name"] == "a" && p["value"]["value"] == 1)
    );
    assert!(
        list.iter()
            .any(|p| p["name"] == "d" && p["get"]["type"] == "function")
    );
    assert!(
        props["internalProperties"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "[[Prototype]]")
    );
    let r = cdp.call(
        "Runtime.callFunctionOn",
        json!({
            "objectId": id,
            "functionDeclaration": "function (x) { return this.a + x; }",
            "arguments": [{"value": 41}],
            "returnByValue": true,
        }),
    );
    assert_eq!(r["result"]["value"], 42);
    cdp.call("Runtime.releaseObject", json!({"objectId": id}));
    let err = {
        let msg = json!({"id": 999, "method": "Runtime.getProperties", "params": {"objectId": id}});
        cdp.ws.send_text(&msg.to_string()).unwrap();
        loop {
            let t = cdp.ws.recv_text(Instant::now() + TIMEOUT).unwrap().unwrap();
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["id"] == 999 {
                break v;
            }
        }
    };
    assert_eq!(err["error"]["code"], -32000, "released handles are gone");

    // Errors, arrays, DOM nodes, promises.
    let r = cdp.call(
        "Runtime.evaluate",
        json!({"expression": "[1, 'two', null]", "generatePreview": true}),
    );
    assert_eq!(r["result"]["subtype"], "array");
    assert_eq!(r["result"]["description"], "Array(3)");
    let r = cdp.call(
        "Runtime.evaluate",
        json!({"expression": "new TypeError('bad')"}),
    );
    assert_eq!(r["result"]["subtype"], "error");
    assert!(
        r["result"]["description"]
            .as_str()
            .unwrap()
            .starts_with("TypeError: bad")
    );
    let r = cdp.call(
        "Runtime.evaluate",
        json!({"expression": "document.querySelector('p')"}),
    );
    assert_eq!(r["result"]["subtype"], "node");
    assert_eq!(r["result"]["description"], "p");
    let r = cdp.call(
        "Runtime.evaluate",
        json!({"expression": "new Promise(r => setTimeout(() => r(6 * 7), 10))", "awaitPromise": true, "returnByValue": true}),
    );
    assert_eq!(r["result"]["value"], 42);
    let r = cdp.call("Runtime.evaluate", json!({"expression": "missing.name"}));
    assert_eq!(
        r["exceptionDetails"]["exception"]["className"],
        "ReferenceError"
    );
    let r = cdp.call("Runtime.evaluate", json!({"expression": "1 +"}));
    assert!(r["exceptionDetails"].is_object(), "{r}");
    // Typing in the console does not run code with side effects.
    let r = cdp.call(
        "Runtime.evaluate",
        json!({"expression": "document.title = 'changed'", "throwOnSideEffect": true}),
    );
    assert!(r["exceptionDetails"].is_object());
    let r = cdp.call(
        "Runtime.evaluate",
        json!({"expression": "document.title", "throwOnSideEffect": true, "returnByValue": true}),
    );
    assert_eq!(r["result"]["value"], "start");

    // console.* with arguments as remote objects and a stack trace.
    cdp.call(
        "Runtime.evaluate",
        json!({"expression": "function f() { console.warn('hello', {k: 1}, 7); }\nf();"}),
    );
    let e = cdp.wait_event("Runtime.consoleAPICalled", |p| p["type"] == "warning");
    let p = &e["params"];
    assert_eq!(p["executionContextId"], ctx);
    assert_eq!(p["args"][0], json!({"type": "string", "value": "hello"}));
    assert_eq!(p["args"][1]["type"], "object");
    assert_eq!(p["args"][1]["preview"]["properties"][0]["name"], "k");
    assert_eq!(p["args"][2]["value"], 7);
    assert_eq!(p["stackTrace"]["callFrames"][0]["functionName"], "f");

    // Uncaught errors and unhandled rejections.
    cdp.call(
        "Runtime.evaluate",
        json!({"expression": "setTimeout(() => { throw new Error('boom'); }, 0); Promise.reject(new RangeError('nope')); 0"}),
    );
    let e = cdp.wait_event("Runtime.exceptionThrown", |p| {
        p["exceptionDetails"]["text"] == "Uncaught"
    });
    let ex = &e["params"]["exceptionDetails"]["exception"];
    assert!(ex["description"].as_str().unwrap().contains("boom"), "{ex}");
    let e = cdp.wait_event("Runtime.exceptionThrown", |p| {
        p["exceptionDetails"]["text"] == "Uncaught (in promise)"
    });
    assert_eq!(
        e["params"]["exceptionDetails"]["exception"]["className"],
        "RangeError"
    );

    // Unknown methods.
    let msg = json!({"id": 1000, "method": "Nope.nothing", "params": {}});
    cdp.ws.send_text(&msg.to_string()).unwrap();
    let reply = loop {
        let t = cdp.ws.recv_text(Instant::now() + TIMEOUT).unwrap().unwrap();
        let v: Value = serde_json::from_str(&t).unwrap();
        if v["id"] == 1000 {
            break v;
        }
    };
    assert_eq!(reply["error"]["code"], -32601);
    assert_eq!(reply["error"]["message"], "'Nope.nothing' wasn't found");
}

#[test]
fn page_and_network_domains() {
    let site = serve();
    let browser = launch("about:blank");
    let mut cdp = Cdp::connect(&browser.browser_url);
    let targets = cdp.call("Target.getTargets", json!({}));
    let target = targets["targetInfos"][0]["targetId"]
        .as_str()
        .unwrap()
        .to_owned();
    cdp.call("Target.setDiscoverTargets", json!({"discover": true}));
    let attached = cdp.call(
        "Target.attachToTarget",
        json!({"targetId": target, "flatten": true}),
    );
    let session = attached["sessionId"].as_str().unwrap().to_owned();
    let s = Some(session.as_str());
    cdp.call_in(s, "Page.enable", json!({}));
    cdp.call_in(
        s,
        "Page.setLifecycleEventsEnabled",
        json!({"enabled": true}),
    );
    cdp.call_in(s, "Network.enable", json!({}));
    cdp.call_in(s, "Runtime.enable", json!({}));

    let url = format!("http://{site}/");
    let nav = cdp.call_in(s, "Page.navigate", json!({"url": url}));
    assert_eq!(nav["frameId"], target.as_str());

    let e = cdp.wait_event("Page.frameNavigated", |p| p["frame"]["url"] == url.as_str());
    assert_eq!(e["sessionId"], session.as_str());
    cdp.wait_event("Page.domContentEventFired", |_| true);
    cdp.wait_event("Page.loadEventFired", |_| true);
    cdp.wait_event("Page.lifecycleEvent", |p| p["name"] == "load");

    // The document request, with the server's headers and address.
    let sent = cdp.wait_event("Network.requestWillBeSent", |p| {
        p["request"]["url"] == url.as_str()
    });
    assert_eq!(sent["params"]["type"], "Document");
    assert_eq!(sent["params"]["frameId"], target.as_str());
    assert!(
        sent["params"]["request"]["headers"]["user-agent"].is_string(),
        "{sent}"
    );
    let doc_id = sent["params"]["requestId"].as_str().unwrap().to_owned();
    let resp = cdp.wait_event("Network.responseReceived", |p| {
        p["requestId"] == doc_id.as_str()
    });
    let r = &resp["params"]["response"];
    assert_eq!(r["status"], 200);
    assert_eq!(r["mimeType"], "text/html");
    assert_eq!(r["headers"]["x-test"], "yes");
    assert_eq!(r["remoteIPAddress"], "127.0.0.1");
    cdp.wait_event("Network.loadingFinished", |p| {
        p["requestId"] == doc_id.as_str()
    });
    let body = cdp.call_in(s, "Network.getResponseBody", json!({"requestId": doc_id}));
    assert!(body["body"].as_str().unwrap().contains("<h1>Served</h1>"));
    assert_eq!(body["base64Encoded"], false);

    // A subresource fetched by the page's script.
    let data_url = format!("http://{site}/data.txt");
    let sent = cdp.wait_event("Network.requestWillBeSent", |p| {
        p["request"]["url"] == data_url.as_str()
    });
    let data_id = sent["params"]["requestId"].as_str().unwrap().to_owned();
    cdp.wait_event("Network.loadingFinished", |p| {
        p["requestId"] == data_id.as_str()
    });
    let body = cdp.call_in(s, "Network.getResponseBody", json!({"requestId": data_id}));
    assert_eq!(body["body"], "the data body");
    let log = cdp.wait_event("Runtime.consoleAPICalled", |p| {
        p["args"][0]["value"] == "fetched"
    });
    assert_eq!(log["params"]["args"][1]["value"], "the data body");

    // Frame tree and screenshot.
    let tree = cdp.call_in(s, "Page.getFrameTree", json!({}));
    assert_eq!(tree["frameTree"]["frame"]["url"], url.as_str());
    let shot = cdp.call_in(s, "Page.captureScreenshot", json!({"format": "png"}));
    let png = rustomium_devtools::base64::decode(shot["data"].as_str().unwrap()).unwrap();
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    assert_eq!((width, height), (800, 600));
    // The PNG decodes to the page (the heading is dark text on white).
    let image = rustomium_gfx::RgbaImage::from_png(&png).expect("a valid PNG");
    assert_eq!((image.width, image.height), (800, 600));
    assert!(
        image.data.chunks(4).any(|p| p[0] < 100),
        "the heading is drawn"
    );

    // DOM and CSS (read-only).
    let doc = cdp.call_in(s, "DOM.getDocument", json!({"depth": -1}));
    let root = doc["root"]["nodeId"].as_u64().unwrap();
    assert_eq!(doc["root"]["nodeName"], "#document");
    let html = &doc["root"]["children"][1];
    assert_eq!(html["nodeName"], "HTML");
    let h1 = cdp.call_in(
        s,
        "DOM.querySelector",
        json!({"nodeId": root, "selector": "h1"}),
    );
    let h1 = h1["nodeId"].as_u64().unwrap();
    assert_ne!(h1, 0);
    let outer = cdp.call_in(s, "DOM.getOuterHTML", json!({"nodeId": h1}));
    assert_eq!(outer["outerHTML"], "<h1>Served</h1>");
    let style = cdp.call_in(s, "CSS.getComputedStyleForNode", json!({"nodeId": h1}));
    assert!(
        style["computedStyle"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "display" && p["value"] == "block"),
        "{style}"
    );
    let box_model = cdp.call_in(s, "DOM.getBoxModel", json!({"nodeId": h1}));
    assert!(box_model["model"]["width"].as_f64().unwrap() > 100.0);
    let object = cdp.call_in(s, "DOM.resolveNode", json!({"nodeId": h1}));
    assert_eq!(object["object"]["subtype"], "node");
    let id = object["object"]["objectId"].as_str().unwrap().to_owned();
    let back = cdp.call_in(s, "DOM.requestNode", json!({"objectId": id}));
    assert_eq!(back["nodeId"], h1);

    // A screencast frame.
    cdp.call_in(
        s,
        "Page.startScreencast",
        json!({"maxWidth": 400, "maxHeight": 300}),
    );
    let frame = cdp.wait_event("Page.screencastFrame", |_| true);
    let png =
        rustomium_devtools::base64::decode(frame["params"]["data"].as_str().unwrap()).unwrap();
    let image = rustomium_gfx::RgbaImage::from_png(&png).expect("a frame");
    assert_eq!((image.width, image.height), (400, 300));
    cdp.call_in(s, "Page.stopScreencast", json!({}));

    // Reload, history and the target domain.
    cdp.call_in(s, "Page.reload", json!({}));
    cdp.wait_event("Page.loadEventFired", |_| true);
    let created = cdp.call("Target.createTarget", json!({"url": "about:blank"}));
    let second = created["targetId"].as_str().unwrap().to_owned();
    cdp.wait_event("Target.targetCreated", |p| {
        p["targetInfo"]["targetId"] == second.as_str()
    });
    let (status, _) = http(&browser.addr, "GET", &format!("/json/activate/{second}"));
    assert_eq!(status, 200);
    cdp.call("Target.closeTarget", json!({"targetId": second}));
    cdp.wait_event("Target.targetDestroyed", |p| {
        p["targetId"] == second.as_str()
    });

    // Browser.close ends the process.
    let mut browser = browser;
    cdp.call("Browser.close", json!({}));
    let end = Instant::now() + TIMEOUT;
    loop {
        if browser.child.try_wait().unwrap().is_some() {
            break;
        }
        assert!(Instant::now() < end, "the browser did not exit");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn rejects_web_pages() {
    let browser = launch("about:blank");
    // A page's WebSocket carries its origin; DNS rebinding its host name.
    let e =
        Client::connect(&browser.browser_url, &[("Origin", "https://evil.example")]).unwrap_err();
    assert!(e.contains("403"), "{e}");
    let mut s = TcpStream::connect(&browser.addr).unwrap();
    write!(
        s,
        "GET /json/list HTTP/1.1\r\nHost: evil.example:9222\r\n\r\n"
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 500"), "{out}");
    // A cross-site GET cannot open tabs.
    let (status, _) = http(&browser.addr, "GET", "/json/new?about:blank");
    assert_eq!(status, 405);
    let (status, body) = http(&browser.addr, "PUT", "/json/new?about:blank");
    assert_eq!(status, 200, "{body}");
    // Only loopback addresses are served.
    let out = Command::new(env!("CARGO_BIN_EXE_rustomium"))
        .args([
            "--headless",
            "--remote-debugging-port=0",
            "--remote-debugging-address=0.0.0.0",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("loopback"));
}
