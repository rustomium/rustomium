//! The hub with a real server and WebSocket clients, and a fake browser.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::*;
use crate::security::AllowedOrigins;
use crate::server::ServerConfig;
use crate::ws::Client;

#[derive(Default)]
struct FakeHost {
    tabs: Vec<TabInfo>,
    next: u64,
    /// (tab, session, request, method, params)
    sent: Vec<(u64, u64, u64, String, String)>,
    observed: Vec<NetObserve>,
    navigations: Vec<(u64, String)>,
    stopped: Vec<u64>,
    renderer: bool,
    positions: Vec<(u64, Option<Option<Position>>)>,
}

impl Host for FakeHost {
    fn tabs(&self) -> Vec<TabInfo> {
        self.tabs.clone()
    }
    fn create_tab(&mut self, url: &str, _background: bool) -> Option<u64> {
        self.next += 1;
        self.tabs.push(TabInfo {
            tab: self.next,
            url: url.into(),
            title: String::new(),
        });
        Some(self.next)
    }
    fn close_tab(&mut self, tab: u64) -> bool {
        let before = self.tabs.len();
        self.tabs.retain(|t| t.tab != tab);
        self.tabs.len() != before
    }
    fn activate_tab(&mut self, tab: u64) -> bool {
        self.tabs.iter().any(|t| t.tab == tab)
    }
    fn navigate(&mut self, tab: u64, url: &str) -> Option<u64> {
        self.navigations.push((tab, url.into()));
        Some(self.navigations.len() as u64)
    }
    fn reload(&mut self, _tab: u64, _ignore_cache: bool) -> Option<u64> {
        Some(99)
    }
    fn stop_loading(&mut self, tab: u64) -> bool {
        self.stopped.push(tab);
        true
    }
    fn history_go(&mut self, _tab: u64, _delta: i32) -> bool {
        false
    }
    fn history(&self, _tab: u64) -> (Vec<(String, String)>, usize) {
        (vec![("about:blank".into(), String::new())], 0)
    }
    fn to_renderer(
        &mut self,
        tab: u64,
        session: u64,
        request: u64,
        method: &str,
        params: String,
    ) -> bool {
        if !self.renderer {
            return false;
        }
        self.sent
            .push((tab, session, request, method.into(), params));
        true
    }
    fn screenshot(
        &mut self,
        _tab: u64,
        _clip: Option<Clip>,
        _full: bool,
    ) -> Result<Vec<u8>, String> {
        Ok(vec![0x89, b'P', b'N', b'G'])
    }
    fn layout_metrics(&self, _tab: u64) -> Option<LayoutMetrics> {
        None
    }
    fn emulate_viewport(&mut self, _tab: u64, _size: Option<(f32, f32, f32)>) -> bool {
        false
    }
    fn override_geolocation(&mut self, tab: u64, position: Option<Option<Position>>) {
        self.positions.push((tab, position));
    }
    fn observe_network(&mut self, tabs: Vec<NetObserve>) {
        self.observed = tabs;
    }
    fn close_browser(&mut self) {}
}

fn hub() -> (Hub, FakeHost) {
    let config = ServerConfig {
        address: "127.0.0.1".parse().unwrap(),
        port: 0,
        allowed_origins: AllowedOrigins::default(),
        product: "rustOmium/test".into(),
        user_agent: "UA".into(),
        protocol: protocol_json(),
    };
    let server = Server::start(config, "BROWSER".into(), || {}).unwrap();
    let hub = Hub::new(
        server,
        "BROWSER".into(),
        "rustOmium/test".into(),
        "UA".into(),
    );
    let mut host = FakeHost {
        renderer: true,
        ..FakeHost::default()
    };
    host.create_tab("https://a.example/", false);
    (hub, host)
}

struct Conn {
    client: Client,
    /// Events received while waiting for replies.
    events: Vec<Value>,
    next_id: i64,
}

impl Conn {
    fn open(hub: &mut Hub, host: &mut FakeHost, path: &str) -> Conn {
        hub.run(host);
        let url = format!("ws://{}{path}", hub.server().unwrap().local_addr());
        let client = Client::connect(&url, &[]).unwrap();
        let mut conn = Conn {
            client,
            events: Vec::new(),
            next_id: 1,
        };
        // Let the hub see the connection.
        conn.pump(hub, host, Duration::from_millis(100));
        conn
    }

    fn pump(&mut self, hub: &mut Hub, host: &mut FakeHost, d: Duration) {
        let end = Instant::now() + d;
        while Instant::now() < end {
            hub.run(host);
            if let Ok(Some(t)) = self
                .client
                .recv_text(Instant::now() + Duration::from_millis(10))
            {
                self.events.push(serde_json::from_str(&t).unwrap());
            }
        }
    }

    fn send(&mut self, method: &str, params: Value, session: Option<&str>) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        self.client.send_text(&msg.to_string()).unwrap();
        id
    }

    fn wait_reply(&mut self, hub: &mut Hub, host: &mut FakeHost, id: i64) -> Value {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(i) = self.events.iter().position(|e| e["id"] == id) {
                return self.events.remove(i);
            }
            assert!(Instant::now() < end, "no reply to {id}");
            hub.run(host);
            if let Ok(Some(t)) = self
                .client
                .recv_text(Instant::now() + Duration::from_millis(10))
            {
                self.events.push(serde_json::from_str(&t).unwrap());
            }
        }
    }

    fn call(
        &mut self,
        hub: &mut Hub,
        host: &mut FakeHost,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> Value {
        let id = self.send(method, params, session);
        self.wait_reply(hub, host, id)
    }

    fn take_event(&mut self, method: &str) -> Option<Value> {
        let i = self.events.iter().position(|e| e["method"] == method)?;
        Some(self.events.remove(i))
    }
}

#[test]
fn page_connection_routes_renderer_commands() {
    let (mut hub, mut host) = hub();
    hub.run(&mut host);
    let target = hub.target_id(1);
    let mut c = Conn::open(&mut hub, &mut host, &format!("/devtools/page/{target}"));

    // Unknown methods get Chrome's error, and nothing breaks.
    let r = c.call(&mut hub, &mut host, "Foo.bar", json!({}), None);
    assert_eq!(r["error"]["code"], -32601);
    assert_eq!(r["error"]["message"], "'Foo.bar' wasn't found");
    // Stubs succeed.
    let r = c.call(
        &mut hub,
        &mut host,
        "Emulation.setFocusEmulationEnabled",
        json!({}),
        None,
    );
    assert_eq!(r["result"], json!({}));
    // Garbage is answered too.
    c.client.send_text("{oops").unwrap();
    let r = c.wait_reply(&mut hub, &mut host, 0);
    assert_eq!(r["error"]["code"], -32700);

    // Runtime goes to the renderer; its reply comes back with the id.
    let id = c.send("Runtime.evaluate", json!({"expression": "1+2"}), None);
    c.pump(&mut hub, &mut host, Duration::from_millis(50));
    let (tab, session, request, method, params) = host.sent.last().cloned().unwrap();
    assert_eq!((tab, method.as_str()), (1, "Runtime.evaluate"));
    assert_eq!(
        serde_json::from_str::<Value>(&params).unwrap()["expression"],
        "1+2"
    );
    hub.tab_event(
        &mut host,
        1,
        TabEvent::Reply {
            request,
            result: Ok(r#"{"result":{"type":"number","value":3,"description":"3"}}"#.into()),
        },
    );
    let r = c.wait_reply(&mut hub, &mut host, id);
    assert_eq!(r["result"]["result"]["value"], 3);

    // Events for the session, and broadcast ones only with the domain on.
    hub.tab_event(
        &mut host,
        1,
        TabEvent::Event {
            session: None,
            method: "Runtime.consoleAPICalled".into(),
            params: r#"{"type":"log","args":[]}"#.into(),
        },
    );
    c.pump(&mut hub, &mut host, Duration::from_millis(50));
    assert!(
        c.take_event("Runtime.consoleAPICalled").is_none(),
        "Runtime is off"
    );
    let id = c.send("Runtime.enable", json!({}), None);
    c.pump(&mut hub, &mut host, Duration::from_millis(50));
    let enable = host.sent.last().cloned().unwrap();
    assert_eq!(enable.3, "Runtime.enable");
    hub.tab_event(
        &mut host,
        1,
        TabEvent::Reply {
            request: enable.2,
            result: Ok("{}".into()),
        },
    );
    let r = c.wait_reply(&mut hub, &mut host, id);
    assert_eq!(r["result"], json!({}));
    hub.tab_event(
        &mut host,
        1,
        TabEvent::Event {
            session: None,
            method: "Runtime.consoleAPICalled".into(),
            params: r#"{"type":"log","args":[]}"#.into(),
        },
    );
    c.pump(&mut hub, &mut host, Duration::from_millis(50));
    assert!(c.take_event("Runtime.consoleAPICalled").is_some());
    let _ = session;

    // A crash fails pending commands; a new renderer gets Runtime again.
    let id = c.send("Runtime.evaluate", json!({"expression": "x"}), None);
    c.pump(&mut hub, &mut host, Duration::from_millis(50));
    hub.tab_event(&mut host, 1, TabEvent::RendererGone { crashed: true });
    let r = c.wait_reply(&mut hub, &mut host, id);
    assert_eq!(r["error"]["code"], -32000);
    assert!(c.take_event("Inspector.targetCrashed").is_some());
    host.sent.clear();
    hub.tab_event(&mut host, 1, TabEvent::RendererStarted);
    assert!(host.sent.iter().any(|s| s.3 == "Runtime.enable"));
    c.pump(&mut hub, &mut host, Duration::from_millis(50));
    assert!(c.take_event("Runtime.executionContextsCleared").is_some());
}

#[test]
fn browser_connection_targets_and_sessions() {
    let (mut hub, mut host) = hub();
    let mut c = Conn::open(&mut hub, &mut host, "/devtools/browser/BROWSER");
    let r = c.call(&mut hub, &mut host, "Browser.getVersion", json!({}), None);
    assert_eq!(r["result"]["product"], "rustOmium/test");
    let r = c.call(&mut hub, &mut host, "Target.getTargets", json!({}), None);
    let infos = r["result"]["targetInfos"].as_array().unwrap().clone();
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0]["type"], "page");
    assert_eq!(infos[0]["url"], "https://a.example/");
    let target = infos[0]["targetId"].as_str().unwrap().to_owned();

    c.call(
        &mut hub,
        &mut host,
        "Target.setDiscoverTargets",
        json!({"discover": true}),
        None,
    );
    assert!(c.take_event("Target.targetCreated").is_some());

    // Page commands need a session.
    let r = c.call(
        &mut hub,
        &mut host,
        "Page.navigate",
        json!({"url": "https://b.example/"}),
        None,
    );
    assert_eq!(r["error"]["code"], -32000);
    let r = c.call(
        &mut hub,
        &mut host,
        "Target.attachToTarget",
        json!({"targetId": target}),
        None,
    );
    assert!(r["error"].is_object(), "flatten is required");
    let r = c.call(
        &mut hub,
        &mut host,
        "Target.attachToTarget",
        json!({"targetId": target, "flatten": true}),
        None,
    );
    let session = r["result"]["sessionId"].as_str().unwrap().to_owned();
    let attached = c.take_event("Target.attachedToTarget").unwrap();
    assert_eq!(attached["params"]["sessionId"], session.as_str());

    let r = c.call(&mut hub, &mut host, "Page.enable", json!({}), Some("nope"));
    assert_eq!(r["error"]["code"], -32001);
    c.call(
        &mut hub,
        &mut host,
        "Page.enable",
        json!({}),
        Some(&session),
    );
    c.call(
        &mut hub,
        &mut host,
        "Page.setLifecycleEventsEnabled",
        json!({"enabled": true}),
        Some(&session),
    );
    let r = c.call(
        &mut hub,
        &mut host,
        "Page.navigate",
        json!({"url": "https://b.example/"}),
        Some(&session),
    );
    assert_eq!(r["sessionId"], session.as_str());
    assert_eq!(r["result"]["frameId"], target.as_str());
    assert_eq!(host.navigations, [(1, "https://b.example/".to_owned())]);
    let r = c.call(
        &mut hub,
        &mut host,
        "Page.stopLoading",
        json!({}),
        Some(&session),
    );
    assert!(r["result"].is_object(), "{r}");
    assert_eq!(host.stopped, [1]);
    let loader = 1;
    hub.tab_event(
        &mut host,
        1,
        TabEvent::Committed {
            loader,
            url: "https://b.example/".into(),
            error: false,
        },
    );
    host.tabs[0].url = "https://b.example/".into();
    hub.tab_event(&mut host, 1, TabEvent::DomContentLoaded { loader });
    hub.tab_event(&mut host, 1, TabEvent::Load { loader });
    hub.tab_event(&mut host, 1, TabEvent::Settled { loader });
    c.pump(&mut hub, &mut host, Duration::from_millis(100));
    let nav = c.take_event("Page.frameNavigated").unwrap();
    assert_eq!(nav["params"]["frame"]["url"], "https://b.example/");
    assert_eq!(nav["sessionId"], session.as_str());
    assert!(c.take_event("Page.domContentEventFired").is_some());
    assert!(c.take_event("Page.loadEventFired").is_some());
    let names: Vec<String> = c
        .events
        .iter()
        .filter(|e| e["method"] == "Page.lifecycleEvent")
        .map(|e| e["params"]["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        names.ends_with(&["load", "networkAlmostIdle", "networkIdle"].map(String::from)),
        "{names:?}"
    );
    assert!(c.take_event("Target.targetInfoChanged").is_some());

    let r = c.call(
        &mut hub,
        &mut host,
        "Page.captureScreenshot",
        json!({}),
        Some(&session),
    );
    assert_eq!(
        r["result"]["data"],
        crate::base64::encode(&[0x89, b'P', b'N', b'G'])
    );
    let r = c.call(
        &mut hub,
        &mut host,
        "Page.getFrameTree",
        json!({}),
        Some(&session),
    );
    assert_eq!(
        r["result"]["frameTree"]["frame"]["securityOrigin"],
        "https://b.example"
    );

    // New and closed targets.
    let r = c.call(
        &mut hub,
        &mut host,
        "Target.createTarget",
        json!({"url": "about:blank"}),
        None,
    );
    let second = r["result"]["targetId"].as_str().unwrap().to_owned();
    assert_ne!(second, target);
    assert_eq!(host.tabs.len(), 2);
    let r = c.call(
        &mut hub,
        &mut host,
        "Target.closeTarget",
        json!({"targetId": target}),
        None,
    );
    assert_eq!(r["result"]["success"], true);
    c.pump(&mut hub, &mut host, Duration::from_millis(100));
    assert!(c.take_event("Target.targetDestroyed").is_some());
    assert!(c.take_event("Target.detachedFromTarget").is_some());
    let r = c.call(
        &mut hub,
        &mut host,
        "Page.enable",
        json!({}),
        Some(&session),
    );
    assert_eq!(
        r["error"]["code"], -32001,
        "the session ended with its target"
    );
}

#[test]
fn position_overrides_reach_the_host() {
    let (mut hub, mut host) = hub();
    hub.run(&mut host);
    let target = hub.target_id(1);
    let mut c = Conn::open(&mut hub, &mut host, &format!("/devtools/page/{target}"));
    let set = "Emulation.setGeolocationOverride";
    let here = json!({"latitude": 45.5, "longitude": 9.25, "accuracy": 10, "speed": 2});
    c.call(&mut hub, &mut host, set, here, None);
    // Without a position: there is none.
    c.call(&mut hub, &mut host, set, json!({}), None);
    let far = json!({"latitude": 95, "longitude": 0, "accuracy": 1});
    let r = c.call(&mut hub, &mut host, set, far, None);
    assert_eq!(r["error"]["code"], -32602);
    let clear = "Emulation.clearGeolocationOverride";
    c.call(&mut hub, &mut host, clear, json!({}), None);
    let position = Position {
        latitude: 45.5,
        longitude: 9.25,
        accuracy: 10.0,
        speed: Some(2.0),
        ..Position::default()
    };
    assert_eq!(
        host.positions,
        [(1, Some(Some(position))), (1, Some(None)), (1, None)]
    );
}

#[test]
fn network_domain() {
    let (mut hub, mut host) = hub();
    hub.run(&mut host);
    let target = hub.target_id(1);
    let mut c = Conn::open(&mut hub, &mut host, &format!("/devtools/page/{target}"));
    hub.net_event(
        1,
        NetEvent::Finished {
            request: "x".into(),
        },
    );
    c.call(&mut hub, &mut host, "Network.enable", json!({}), None);
    assert_eq!(host.observed.len(), 1);
    c.call(
        &mut hub,
        &mut host,
        "Network.setCacheDisabled",
        json!({"cacheDisabled": true}),
        None,
    );
    c.call(
        &mut hub,
        &mut host,
        "Network.setExtraHTTPHeaders",
        json!({"headers": {"X-Test": "1"}}),
        None,
    );
    assert!(host.observed[0].cache_disabled);
    assert_eq!(
        host.observed[0].extra_headers,
        [("x-test".to_owned(), "1".to_owned())]
    );
    hub.net_event(
        1,
        NetEvent::Request {
            request: "7.1".into(),
            url: "https://a.example/a.txt".into(),
            method: "GET".into(),
            headers: Vec::new(),
            post_data: None,
            resource_type: "Fetch".into(),
        },
    );
    hub.net_event(
        1,
        NetEvent::Response {
            request: "7.1".into(),
            url: "https://a.example/a.txt".into(),
            status: 200,
            status_text: "OK".into(),
            headers: vec![("content-type".into(), "text/plain".into())],
            http_version: "HTTP/1.1".into(),
            remote: Some("127.0.0.1:443".into()),
            from_cache: false,
            redirects: Vec::new(),
        },
    );
    hub.net_event(
        1,
        NetEvent::Data {
            request: "7.1".into(),
            len: 2,
            data: Some(b"hi".to_vec()),
        },
    );
    hub.net_event(
        1,
        NetEvent::Finished {
            request: "7.1".into(),
        },
    );
    // Until all four arrived (a loaded machine may take longer than a
    // fixed pump).
    let wanted = [
        "Network.requestWillBeSent",
        "Network.responseReceived",
        "Network.dataReceived",
        "Network.loadingFinished",
    ];
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline
        && !wanted
            .iter()
            .all(|m| c.events.iter().any(|e| e["method"] == *m))
    {
        c.pump(&mut hub, &mut host, Duration::from_millis(50));
    }
    for m in wanted {
        assert!(c.take_event(m).is_some(), "{m}");
    }
    let r = c.call(
        &mut hub,
        &mut host,
        "Network.getResponseBody",
        json!({"requestId": "7.1"}),
        None,
    );
    assert_eq!(r["result"], json!({"body": "hi", "base64Encoded": false}));
    c.call(&mut hub, &mut host, "Network.disable", json!({}), None);
    assert!(host.observed.is_empty());
    let r = c.call(
        &mut hub,
        &mut host,
        "Network.getResponseBody",
        json!({"requestId": "7.1"}),
        None,
    );
    assert!(r["error"].is_object());
}

#[test]
fn http_endpoints_and_checks() {
    use std::io::{Read, Write};
    let (mut hub, mut host) = hub();
    hub.run(&mut host);
    let addr = hub.server().unwrap().local_addr();
    let get = |req: &str| -> String {
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    };
    let list = get("GET /json/list HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    assert!(list.starts_with("HTTP/1.1 200"), "{list}");
    assert!(list.contains("webSocketDebuggerUrl"), "{list}");
    assert!(list.contains(&hub.target_id(1)));
    let version = get("GET /json/version HTTP/1.1\r\nHost: localhost:1\r\n\r\n");
    assert!(
        version.contains("\"Protocol-Version\": \"1.3\""),
        "{version}"
    );
    assert!(version.contains("ws://localhost:1/devtools/browser/BROWSER"));
    let protocol = get("GET /json/protocol HTTP/1.1\r\n\r\n");
    assert!(protocol.contains("\"Runtime\""));
    // DNS rebinding.
    let r = get("GET /json/list HTTP/1.1\r\nHost: evil.example:9222\r\n\r\n");
    assert!(r.starts_with("HTTP/1.1 500"), "{r}");
    // A web page's WebSocket.
    let url = format!("ws://{addr}/devtools/browser/BROWSER");
    let e = Client::connect(&url, &[("Origin", "https://evil.example")]).unwrap_err();
    assert!(e.contains("403"), "{e}");
    assert!(Client::connect(&url, &[("Origin", "devtools://devtools")]).is_ok());
    let e = Client::connect(&format!("ws://{addr}/devtools/page/NOPE"), &[]).unwrap_err();
    assert!(e.contains("404"), "{e}");
    // /json/new needs PUT; activate/close need the hub (answered on run).
    let r = get("GET /json/new?about:blank HTTP/1.1\r\n\r\n");
    assert!(r.starts_with("HTTP/1.1 405"), "{r}");
    let request = std::thread::spawn(move || {
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        s.write_all(b"PUT /json/new?https://c.example/%3Fq HTTP/1.1\r\n\r\n")
            .unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    });
    let end = Instant::now() + Duration::from_secs(10);
    while !request.is_finished() {
        assert!(Instant::now() < end);
        hub.run(&mut host);
        std::thread::sleep(Duration::from_millis(5));
    }
    let r = request.join().unwrap();
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    assert_eq!(host.tabs.last().unwrap().url, "https://c.example/?q");
    let r = get("GET /json/close/NOPE HTTP/1.1\r\n\r\n");
    assert!(r.starts_with("HTTP/1.1 404"), "{r}");
}

// ------------------------------------------------- in-process clients

fn local_hub() -> (Hub, FakeHost, u64) {
    let mut hub = Hub::new_local("BROWSER".into(), "rustOmium/test".into(), "UA".into());
    let mut host = FakeHost {
        renderer: true,
        ..FakeHost::default()
    };
    host.create_tab("https://a.example/", false);
    host.create_tab("https://b.example/", false);
    hub.run(&mut host);
    assert!(hub.server().is_none());
    let client = hub.connect_local(&mut host, 1).expect("tab 1 exists");
    (hub, host, client)
}

fn local_messages(hub: &mut Hub, client: u64) -> Vec<Value> {
    hub.take_local(client)
        .expect("the client exists")
        .messages
        .iter()
        .map(|m| serde_json::from_str(m).unwrap())
        .collect()
}

fn console_event(value: usize) -> TabEvent {
    TabEvent::Event {
        session: None,
        method: "Runtime.consoleAPICalled".into(),
        params: format!(r#"{{"type":"log","args":[{{"type":"number","value":{value}}}]}}"#),
    }
}

#[test]
fn local_clients_reach_their_tab_only() {
    let (mut hub, mut host, client) = local_hub();
    assert!(client >= LOCAL_CLIENT_BASE);
    assert_eq!(hub.local_tab(client), Some(1));
    assert!(hub.connect_local(&mut host, 77).is_none());
    // Runtime commands go to the renderer of tab 1, the reply comes back.
    assert!(hub.local_message(
        &mut host,
        client,
        r#"{"id":1,"method":"Runtime.evaluate","params":{"expression":"1+1"}}"#,
    ));
    let (tab, _, request, method, _) = host.sent.last().cloned().unwrap();
    assert_eq!((tab, method.as_str()), (1, "Runtime.evaluate"));
    hub.tab_event(
        &mut host,
        1,
        TabEvent::Reply {
            request,
            result: Ok(r#"{"result":{"type":"number","value":2}}"#.into()),
        },
    );
    let out = local_messages(&mut hub, client);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0]["id"], 1);
    assert_eq!(out[0]["result"]["result"]["value"], 2);
    assert!(out[0].get("sessionId").is_none());
}

#[test]
fn local_clients_cannot_navigate_or_open_targets() {
    let (mut hub, mut host, client) = local_hub();
    let before = host.tabs.len();
    for (id, text) in [
        (
            1,
            r#"{"id":1,"method":"Page.navigate","params":{"url":"file:///etc/passwd"}}"#,
        ),
        (
            2,
            r#"{"id":2,"method":"Target.createTarget","params":{"url":"about:blank"}}"#,
        ),
        (
            3,
            r#"{"id":3,"method":"Target.attachToTarget","params":{"targetId":"x","flatten":true}}"#,
        ),
        (4, r#"{"id":4,"method":"Browser.close"}"#),
        (5, r#"{"id":5,"method":"Page.captureScreenshot"}"#),
        (
            6,
            r#"{"id":6,"method":"Runtime.evaluate","sessionId":"S","params":{}}"#,
        ),
    ] {
        assert!(hub.local_message(&mut host, client, text));
        let out = local_messages(&mut hub, client);
        assert_eq!(out.len(), 1, "{text}");
        assert_eq!(out[0]["id"], id);
        assert!(out[0]["error"]["message"].is_string(), "{text}: {}", out[0]);
    }
    assert!(host.navigations.is_empty());
    assert_eq!(host.tabs.len(), before);
    assert!(!hub.closing());
    // Malformed messages are answered too.
    assert!(hub.local_message(&mut host, client, "not json"));
    assert_eq!(local_messages(&mut hub, client).len(), 1);
    // Unknown clients are refused.
    let enable = r#"{"id":1,"method":"Runtime.enable"}"#;
    assert!(!hub.local_message(&mut host, 5, enable));
    assert!(!hub.local_message(&mut host, client + 1, enable));
}

#[test]
fn local_clients_get_console_events_and_network() {
    let (mut hub, mut host, client) = local_hub();
    for text in [
        r#"{"id":1,"method":"Runtime.enable"}"#,
        r#"{"id":2,"method":"Network.enable"}"#,
    ] {
        hub.local_message(&mut host, client, text);
    }
    hub.run(&mut host);
    assert_eq!(host.observed.len(), 1);
    assert_eq!(host.observed[0].tab, 1);
    // Events of another tab do not reach the client.
    hub.tab_event(&mut host, 2, console_event(2));
    hub.tab_event(&mut host, 1, console_event(1));
    hub.net_event(
        1,
        NetEvent::Request {
            request: "1.1".into(),
            url: "https://a.example/x.json".into(),
            method: "GET".into(),
            headers: vec![("accept".into(), "*/*".into())],
            post_data: None,
            resource_type: "Fetch".into(),
        },
    );
    hub.net_event(
        1,
        NetEvent::Response {
            request: "1.1".into(),
            url: "https://a.example/x.json".into(),
            status: 200,
            status_text: "OK".into(),
            headers: vec![("content-type".into(), "application/json".into())],
            http_version: "HTTP/1.1".into(),
            remote: None,
            from_cache: false,
            redirects: Vec::new(),
        },
    );
    hub.net_event(
        1,
        NetEvent::Data {
            request: "1.1".into(),
            len: 7,
            data: Some(b"{\"a\":1}".to_vec()),
        },
    );
    hub.net_event(
        1,
        NetEvent::Finished {
            request: "1.1".into(),
        },
    );
    let out = local_messages(&mut hub, client);
    let methods: Vec<&str> = out.iter().filter_map(|m| m["method"].as_str()).collect();
    assert!(
        methods.contains(&"Network.requestWillBeSent"),
        "{methods:?}"
    );
    assert!(methods.contains(&"Network.responseReceived"));
    assert!(methods.contains(&"Network.loadingFinished"));
    let console: Vec<&Value> = out
        .iter()
        .filter(|m| m["method"] == "Runtime.consoleAPICalled")
        .collect();
    assert_eq!(console.len(), 1);
    assert_eq!(console[0]["params"]["args"][0]["value"], 1);
    // Bodies on demand.
    hub.local_message(
        &mut host,
        client,
        r#"{"id":3,"method":"Network.getResponseBody","params":{"requestId":"1.1"}}"#,
    );
    let out = local_messages(&mut hub, client);
    assert_eq!(out[0]["id"], 3);
    assert_eq!(out[0]["result"]["body"], "{\"a\":1}");
}

#[test]
fn local_outboxes_are_bounded_and_end_with_the_tab() {
    let (mut hub, mut host, client) = local_hub();
    hub.local_message(&mut host, client, r#"{"id":1,"method":"Runtime.enable"}"#);
    hub.take_local(client);
    for i in 0..MAX_LOCAL_PENDING + 50 {
        hub.tab_event(&mut host, 1, console_event(i));
    }
    // Replies still get through a full outbox.
    hub.local_message(&mut host, client, r#"{"id":9,"method":"Page.reload"}"#);
    let out = hub.take_local(client).unwrap();
    assert_eq!(out.dropped, 50);
    assert_eq!(out.messages.len(), MAX_LOCAL_PENDING + 1);
    assert!(out.messages.last().unwrap().contains("\"id\":9"));
    // The inspected tab closes: the client is told and forgotten.
    host.close_tab(1);
    hub.run(&mut host);
    let out = hub.take_local(client).unwrap();
    assert!(out.closed);
    assert!(hub.take_local(client).is_none());
    assert!(hub.local_clients().is_empty());
    // Disconnecting ends the session.
    let other = hub.connect_local(&mut host, 2).unwrap();
    assert_eq!(hub.local_clients(), vec![other]);
    hub.disconnect_local(&mut host, other);
    assert!(hub.local_clients().is_empty());
    assert!(hub.local_tab(other).is_none());
}

#[test]
fn builtin_methods() {
    for m in ["Runtime.evaluate", "Network.getResponseBody", "Page.reload"] {
        assert!(builtin_method_allowed(m), "{m}");
    }
    for m in [
        "Page.navigate",
        "Target.createTarget",
        "Target.attachToTarget",
        "Browser.close",
        "Page.addScriptToEvaluateOnNewDocument",
        "Network.setExtraHTTPHeaders",
        "Emulation.setDeviceMetricsOverride",
    ] {
        assert!(!builtin_method_allowed(m), "{m}");
    }
}
