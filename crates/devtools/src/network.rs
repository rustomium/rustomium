//! The Network domain's bookkeeping for one tab: requests in flight, their
//! responses and a bounded buffer of response bodies for
//! `Network.getResponseBody` (at most [`MAX_TAB_BODIES`] per tab and
//! [`MAX_RESPONSE_BODY`] per response, oldest bodies dropped first).

use std::collections::{HashMap, VecDeque};

use serde_json::{Map, Value, json};

/// Most body bytes kept per tab.
pub const MAX_TAB_BODIES: usize = 10 * 1024 * 1024;
/// Most body bytes kept per response.
pub const MAX_RESPONSE_BODY: usize = 1024 * 1024;
/// Most requests remembered per tab (finished ones are forgotten first).
const MAX_REQUESTS: usize = 2000;

/// What the network service observed for one request of a tab. The
/// embedder fills `request` with a string unique within the tab (the
/// CDP `requestId`).
#[derive(Debug, Clone, PartialEq)]
pub enum NetEvent {
    /// The request is sent (once per redirect hop).
    Request {
        /// The request id.
        request: String,
        /// The URL.
        url: String,
        /// The method.
        method: String,
        /// The request headers as sent.
        headers: Vec<(String, String)>,
        /// The body, if any (text, or a note for binary bodies).
        post_data: Option<String>,
        /// CDP `ResourceType` (`Document`, `Script`, …).
        resource_type: String,
    },
    /// The response head arrived.
    Response {
        /// The request id.
        request: String,
        /// The final URL.
        url: String,
        /// The status.
        status: u16,
        /// The reason phrase.
        status_text: String,
        /// The headers.
        headers: Vec<(String, String)>,
        /// `HTTP/1.1`, `HTTP/2` or empty.
        http_version: String,
        /// The server's address (`ip:port`), if known.
        remote: Option<String>,
        /// Served from the HTTP cache.
        from_cache: bool,
        /// The redirect hops before the final URL (`url_list` minus the last).
        redirects: Vec<String>,
    },
    /// Body bytes (`data` holds them while the response is within the
    /// body limits; `len` counts them in any case).
    Data {
        /// The request id.
        request: String,
        /// Decoded bytes received.
        len: usize,
        /// The bytes, if kept.
        data: Option<Vec<u8>>,
    },
    /// The response completed.
    Finished {
        /// The request id.
        request: String,
    },
    /// The request failed.
    Failed {
        /// The request id.
        request: String,
        /// Chrome-style error text (`net::ERR_…`).
        error: String,
        /// Canceled (by the page or a navigation).
        canceled: bool,
    },
    /// A WebSocket frame (the socket is a request to its `ws:`/`wss:`
    /// URL: `Request` is the handshake, `Response` its answer, `Finished`
    /// or `Failed` the close).
    WebSocketFrame {
        /// The request id.
        request: String,
        /// Sent by the page.
        sent: bool,
        /// The RFC 6455 opcode.
        opcode: u8,
        /// The payload (possibly cut).
        data: Vec<u8>,
    },
}

#[derive(Debug)]
struct Record {
    /// A WebSocket (reported with the `Network.webSocket*` events).
    websocket: bool,
    url: String,
    resource_type: String,
    mime: String,
    body: Vec<u8>,
    truncated: bool,
    received: usize,
    finished: bool,
    request_time: f64,
}

/// One tab's requests.
#[derive(Debug, Default)]
pub struct NetworkLog {
    records: HashMap<String, Record>,
    order: VecDeque<String>,
    bodies: usize,
}

/// A CDP headers object; repeated names are joined with newlines, as
/// Chrome does.
pub fn headers_object(headers: &[(String, String)]) -> Value {
    let mut map = Map::new();
    for (name, value) in headers {
        match map.get_mut(name) {
            Some(Value::String(v)) => {
                v.push('\n');
                v.push_str(value);
            }
            _ => {
                map.insert(name.clone(), Value::String(value.clone()));
            }
        }
    }
    Value::Object(map)
}

/// The MIME type (essence) of a `Content-Type` value.
fn mime_of(headers: &[(String, String)]) -> String {
    headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default()
}

fn charset_of(headers: &[(String, String)]) -> String {
    headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-type"))
        .and_then(|(_, v)| {
            v.split(';')
                .skip(1)
                .find_map(|p| p.trim().strip_prefix("charset=").map(str::to_owned))
        })
        .unwrap_or_default()
}

/// Whether a body of this MIME type is text (sent without base64).
fn is_text(mime: &str) -> bool {
    mime.starts_with("text/")
        || mime.ends_with("+xml")
        || mime.ends_with("+json")
        || matches!(
            mime,
            "application/json"
                | "application/javascript"
                | "application/x-javascript"
                | "application/ecmascript"
                | "application/xml"
                | "application/manifest+json"
                | "image/svg+xml"
        )
}

/// What [`NetworkLog::event`] produced: CDP events (method, params).
pub type Events = Vec<(&'static str, Value)>;

/// The context of an event: times and the frame/loader it belongs to.
#[derive(Debug, Clone)]
pub struct EventContext<'a> {
    /// Monotonic seconds (CDP `MonotonicTime`).
    pub timestamp: f64,
    /// Seconds since the epoch (CDP `TimeSinceEpoch`).
    pub wall_time: f64,
    /// The main frame id.
    pub frame: &'a str,
    /// The current loader id.
    pub loader: &'a str,
    /// The document URL.
    pub document_url: &'a str,
}

impl NetworkLog {
    /// Forgets everything (Network.disable, a closed tab).
    pub fn clear(&mut self) {
        *self = NetworkLog::default();
    }

    fn evict(&mut self) {
        while self.order.len() > MAX_REQUESTS || self.bodies > MAX_TAB_BODIES {
            let Some(id) = self.order.pop_front() else {
                break;
            };
            if let Some(r) = self.records.remove(&id) {
                self.bodies -= r.body.len();
            }
        }
    }

    /// Records an event and returns the CDP events it means.
    pub fn event(&mut self, event: NetEvent, cx: &EventContext<'_>) -> Events {
        match event {
            NetEvent::Request {
                request,
                url,
                method,
                headers,
                post_data,
                resource_type,
            } => {
                if url.starts_with("ws:") || url.starts_with("wss:") {
                    let created = json!({
                        "requestId": request,
                        "url": url,
                        "initiator": { "type": "script" },
                    });
                    let handshake = json!({
                        "requestId": request,
                        "timestamp": cx.timestamp,
                        "wallTime": cx.wall_time,
                        "request": { "headers": headers_object(&headers) },
                    });
                    self.records.insert(
                        request.clone(),
                        Record {
                            websocket: true,
                            url,
                            resource_type: "WebSocket".into(),
                            mime: String::new(),
                            body: Vec::new(),
                            truncated: false,
                            received: 0,
                            finished: false,
                            request_time: cx.timestamp,
                        },
                    );
                    self.order.push_back(request);
                    self.evict();
                    return vec![
                        ("Network.webSocketCreated", created),
                        ("Network.webSocketWillSendHandshakeRequest", handshake),
                    ];
                }
                let mut redirect = None;
                if let Some(old) = self.records.get(&request) {
                    // A redirect hop: Chrome sends requestWillBeSent again
                    // with the redirect response.
                    redirect = Some(old.url.clone());
                }
                let mut req = json!({
                    "url": url,
                    "method": method,
                    "headers": headers_object(&headers),
                    "initialPriority": if resource_type == "Document" { "VeryHigh" } else { "High" },
                    "referrerPolicy": "strict-origin-when-cross-origin",
                    "mixedContentType": "none",
                });
                if let Some(body) = &post_data {
                    req["postData"] = Value::String(body.clone());
                    req["hasPostData"] = Value::Bool(true);
                }
                let mut params = json!({
                    "requestId": request,
                    "loaderId": cx.loader,
                    "documentURL": if resource_type == "Document" { url.as_str() } else { cx.document_url },
                    "request": req,
                    "timestamp": cx.timestamp,
                    "wallTime": cx.wall_time,
                    "initiator": { "type": "other" },
                    "redirectHasExtraInfo": false,
                    "type": resource_type,
                    "frameId": cx.frame,
                    "hasUserGesture": false,
                });
                if let Some(from) = redirect {
                    params["redirectResponse"] = json!({
                        "url": from,
                        "status": 302,
                        "statusText": "Found",
                        "headers": {},
                        "mimeType": "",
                        "connectionReused": false,
                        "connectionId": 0,
                        "encodedDataLength": 0,
                        "securityState": "unknown",
                    });
                }
                let record = Record {
                    websocket: false,
                    url,
                    resource_type,
                    mime: String::new(),
                    body: Vec::new(),
                    truncated: false,
                    received: 0,
                    finished: false,
                    request_time: cx.timestamp,
                };
                if let Some(old) = self.records.insert(request.clone(), record) {
                    self.bodies -= old.body.len();
                } else {
                    self.order.push_back(request);
                }
                self.evict();
                vec![("Network.requestWillBeSent", params)]
            }
            NetEvent::Response {
                request,
                url,
                status,
                status_text,
                headers,
                http_version,
                remote,
                from_cache,
                redirects: _,
            } => {
                let Some(record) = self.records.get_mut(&request) else {
                    return Vec::new();
                };
                if record.websocket {
                    return vec![(
                        "Network.webSocketHandshakeResponseReceived",
                        json!({
                            "requestId": request,
                            "timestamp": cx.timestamp,
                            "response": {
                                "status": status,
                                "statusText": status_text,
                                "headers": headers_object(&headers),
                            },
                        }),
                    )];
                }
                record.mime = mime_of(&headers);
                let ms = (cx.timestamp - record.request_time) * 1000.0;
                let protocol = match http_version.as_str() {
                    "HTTP/2" | "HTTP/2.0" => "h2",
                    "HTTP/1.0" => "http/1.0",
                    "" => "",
                    _ => "http/1.1",
                };
                let (ip, port) = match remote.as_deref().and_then(|r| r.rsplit_once(':')) {
                    Some((ip, port)) => (
                        ip.trim_start_matches('[').trim_end_matches(']').to_owned(),
                        port.parse::<u16>().unwrap_or(0),
                    ),
                    None => (String::new(), 0),
                };
                let security = if url.starts_with("https:") {
                    "secure"
                } else if url.starts_with("http:") {
                    "insecure"
                } else {
                    "neutral"
                };
                let mut response = json!({
                    "url": url,
                    "status": status,
                    "statusText": status_text,
                    "headers": headers_object(&headers),
                    "mimeType": record.mime,
                    "charset": charset_of(&headers),
                    "connectionReused": false,
                    "connectionId": 0,
                    "fromDiskCache": from_cache,
                    "fromServiceWorker": false,
                    "fromPrefetchCache": false,
                    "encodedDataLength": 0,
                    "responseTime": cx.wall_time * 1000.0,
                    "protocol": protocol,
                    "securityState": security,
                    "timing": {
                        "requestTime": record.request_time,
                        "proxyStart": -1, "proxyEnd": -1,
                        "dnsStart": -1, "dnsEnd": -1,
                        "connectStart": -1, "connectEnd": -1,
                        "sslStart": -1, "sslEnd": -1,
                        "workerStart": -1, "workerReady": -1,
                        "workerFetchStart": -1, "workerRespondWithSettled": -1,
                        "sendStart": 0, "sendEnd": 0,
                        "pushStart": 0, "pushEnd": 0,
                        "receiveHeadersStart": ms,
                        "receiveHeadersEnd": ms,
                    },
                });
                if !ip.is_empty() {
                    response["remoteIPAddress"] = Value::String(ip);
                    response["remotePort"] = Value::from(port);
                }
                vec![(
                    "Network.responseReceived",
                    json!({
                        "requestId": request,
                        "loaderId": cx.loader,
                        "timestamp": cx.timestamp,
                        "type": record.resource_type,
                        "response": response,
                        "hasExtraInfo": false,
                        "frameId": cx.frame,
                    }),
                )]
            }
            NetEvent::Data { request, len, data } => {
                let Some(record) = self.records.get_mut(&request) else {
                    return Vec::new();
                };
                record.received += len;
                match data {
                    Some(d)
                        if !record.truncated
                            && record.body.len() + d.len() <= MAX_RESPONSE_BODY =>
                    {
                        record.body.extend_from_slice(&d);
                        self.bodies += d.len();
                    }
                    _ => {
                        record.truncated = true;
                        self.bodies -= record.body.len();
                        record.body = Vec::new();
                    }
                }
                self.evict();
                vec![(
                    "Network.dataReceived",
                    json!({
                        "requestId": request,
                        "timestamp": cx.timestamp,
                        "dataLength": len,
                        "encodedDataLength": len,
                    }),
                )]
            }
            NetEvent::WebSocketFrame {
                request,
                sent,
                opcode,
                data,
            } => {
                if !self.records.get(&request).is_some_and(|r| r.websocket) {
                    return Vec::new();
                }
                NetworkLog::frame(request, sent, opcode, &data, cx)
            }
            NetEvent::Finished { request } => {
                let Some(record) = self.records.get_mut(&request) else {
                    return Vec::new();
                };
                record.finished = true;
                if record.websocket {
                    return vec![(
                        "Network.webSocketClosed",
                        json!({ "requestId": request, "timestamp": cx.timestamp }),
                    )];
                }
                vec![(
                    "Network.loadingFinished",
                    json!({
                        "requestId": request,
                        "timestamp": cx.timestamp,
                        "encodedDataLength": record.received,
                    }),
                )]
            }
            NetEvent::Failed {
                request,
                error,
                canceled,
            } => {
                let Some(record) = self.records.get_mut(&request) else {
                    return Vec::new();
                };
                record.finished = true;
                if record.websocket {
                    return vec![
                        (
                            "Network.webSocketFrameError",
                            json!({
                                "requestId": request,
                                "timestamp": cx.timestamp,
                                "errorMessage": error,
                            }),
                        ),
                        (
                            "Network.webSocketClosed",
                            json!({ "requestId": request, "timestamp": cx.timestamp }),
                        ),
                    ];
                }
                vec![(
                    "Network.loadingFailed",
                    json!({
                        "requestId": request,
                        "timestamp": cx.timestamp,
                        "type": record.resource_type,
                        "errorText": error,
                        "canceled": canceled,
                    }),
                )]
            }
        }
    }

    /// CDP events for a WebSocket frame.
    fn frame(
        request: String,
        sent: bool,
        opcode: u8,
        data: &[u8],
        cx: &EventContext<'_>,
    ) -> Events {
        // Text frames as text, others base64 (as Chrome does).
        let payload = match (opcode, std::str::from_utf8(data)) {
            (1, Ok(t)) => t.to_owned(),
            _ => crate::base64::encode(data),
        };
        vec![(
            if sent {
                "Network.webSocketFrameSent"
            } else {
                "Network.webSocketFrameReceived"
            },
            json!({
                "requestId": request,
                "timestamp": cx.timestamp,
                "response": { "opcode": opcode, "mask": sent, "payloadData": payload },
            }),
        )]
    }

    /// `Network.getResponseBody`.
    pub fn body(&self, request: &str) -> Result<Value, String> {
        let record = self
            .records
            .get(request)
            .ok_or_else(|| "No resource with given identifier found".to_owned())?;
        if record.truncated {
            return Err("Request content was evicted from inspector cache".into());
        }
        if !record.finished {
            return Err("No data found for resource with given identifier".into());
        }
        let text = is_text(&record.mime)
            .then(|| std::str::from_utf8(&record.body).ok())
            .flatten();
        Ok(match text {
            Some(t) => json!({ "body": t, "base64Encoded": false }),
            None => json!({ "body": crate::base64::encode(&record.body), "base64Encoded": true }),
        })
    }

    /// Bytes of bodies kept.
    pub fn body_bytes(&self) -> usize {
        self.bodies
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cx() -> EventContext<'static> {
        EventContext {
            timestamp: 10.0,
            wall_time: 1_700_000_000.0,
            frame: "F",
            loader: "L",
            document_url: "https://a.example/",
        }
    }

    fn request(id: &str, url: &str) -> NetEvent {
        NetEvent::Request {
            request: id.into(),
            url: url.into(),
            method: "GET".into(),
            headers: vec![("accept".into(), "*/*".into())],
            post_data: None,
            resource_type: "Script".into(),
        }
    }

    fn response(id: &str, mime: &str) -> NetEvent {
        NetEvent::Response {
            request: id.into(),
            url: "https://a.example/x".into(),
            status: 200,
            status_text: "OK".into(),
            headers: vec![
                ("content-type".into(), format!("{mime}; charset=utf-8")),
                ("set-cookie".into(), "a=1".into()),
                ("set-cookie".into(), "b=2".into()),
            ],
            http_version: "HTTP/2".into(),
            remote: Some("[2001:db8::1]:443".into()),
            from_cache: false,
            redirects: Vec::new(),
        }
    }

    #[test]
    fn websockets() {
        let mut log = NetworkLog::default();
        let e = log.event(request("7", "wss://a.example/chat"), &cx());
        let names: Vec<&str> = e.iter().map(|(n, _)| *n).collect();
        assert_eq!(
            names,
            [
                "Network.webSocketCreated",
                "Network.webSocketWillSendHandshakeRequest"
            ]
        );
        assert_eq!(e[0].1["url"], "wss://a.example/chat");
        let mut r = response("7", "text/plain");
        if let NetEvent::Response { status, .. } = &mut r {
            *status = 101;
        }
        let e = log.event(r, &cx());
        assert_eq!(e[0].0, "Network.webSocketHandshakeResponseReceived");
        assert_eq!(e[0].1["response"]["status"], 101);
        let frame = |sent, opcode, data: &[u8]| NetEvent::WebSocketFrame {
            request: "7".into(),
            sent,
            opcode,
            data: data.to_vec(),
        };
        let e = log.event(frame(true, 1, b"hi"), &cx());
        assert_eq!(e[0].0, "Network.webSocketFrameSent");
        assert_eq!(e[0].1["response"]["payloadData"], "hi");
        let e = log.event(frame(false, 2, &[0, 255]), &cx());
        assert_eq!(e[0].0, "Network.webSocketFrameReceived");
        assert_eq!(e[0].1["response"]["payloadData"], "AP8=");
        let e = log.event(
            NetEvent::Finished {
                request: "7".into(),
            },
            &cx(),
        );
        assert_eq!(e[0].0, "Network.webSocketClosed");
        // Frames of unknown sockets are dropped.
        let unknown = NetEvent::WebSocketFrame {
            request: "8".into(),
            sent: true,
            opcode: 1,
            data: b"x".to_vec(),
        };
        assert!(log.event(unknown, &cx()).is_empty());
    }

    #[test]
    fn events_and_bodies() {
        let mut log = NetworkLog::default();
        let e = log.event(request("1", "https://a.example/x"), &cx());
        assert_eq!(e[0].0, "Network.requestWillBeSent");
        assert_eq!(e[0].1["request"]["headers"]["accept"], "*/*");
        assert_eq!(e[0].1["type"], "Script");
        let e = log.event(response("1", "text/javascript"), &cx());
        let r = &e[0].1["response"];
        assert_eq!(r["mimeType"], "text/javascript");
        assert_eq!(r["charset"], "utf-8");
        assert_eq!(r["headers"]["set-cookie"], "a=1\nb=2");
        assert_eq!(r["protocol"], "h2");
        assert_eq!(r["remoteIPAddress"], "2001:db8::1");
        assert_eq!(r["remotePort"], 443);
        assert!(log.body("1").is_err(), "not finished yet");
        log.event(
            NetEvent::Data {
                request: "1".into(),
                len: 5,
                data: Some(b"1+2;\n".to_vec()),
            },
            &cx(),
        );
        let e = log.event(
            NetEvent::Finished {
                request: "1".into(),
            },
            &cx(),
        );
        assert_eq!(e[0].1["encodedDataLength"], 5);
        assert_eq!(
            log.body("1").unwrap(),
            json!({"body":"1+2;\n","base64Encoded":false})
        );
        assert!(log.body("nope").is_err());
        // Binary bodies are base64.
        log.event(request("2", "https://a.example/i"), &cx());
        log.event(response("2", "image/png"), &cx());
        log.event(
            NetEvent::Data {
                request: "2".into(),
                len: 3,
                data: Some(vec![0x89, b'P', b'N']),
            },
            &cx(),
        );
        log.event(
            NetEvent::Finished {
                request: "2".into(),
            },
            &cx(),
        );
        assert_eq!(log.body("2").unwrap()["base64Encoded"], true);
        // Events of unknown requests are ignored.
        assert!(
            log.event(
                NetEvent::Finished {
                    request: "9".into()
                },
                &cx()
            )
            .is_empty()
        );
    }

    #[test]
    fn bodies_are_bounded() {
        let mut log = NetworkLog::default();
        log.event(request("big", "https://a.example/big"), &cx());
        for _ in 0..3 {
            log.event(
                NetEvent::Data {
                    request: "big".into(),
                    len: MAX_RESPONSE_BODY / 2,
                    data: Some(vec![b'a'; MAX_RESPONSE_BODY / 2]),
                },
                &cx(),
            );
        }
        log.event(
            NetEvent::Finished {
                request: "big".into(),
            },
            &cx(),
        );
        assert!(log.body("big").is_err(), "over the per-response limit");
        assert_eq!(log.body_bytes(), 0);
        // The per-tab limit drops the oldest bodies.
        for i in 0..12 {
            let id = i.to_string();
            log.event(request(&id, "https://a.example/r"), &cx());
            log.event(
                NetEvent::Data {
                    request: id.clone(),
                    len: MAX_RESPONSE_BODY,
                    data: Some(vec![b'a'; MAX_RESPONSE_BODY]),
                },
                &cx(),
            );
            log.event(NetEvent::Finished { request: id }, &cx());
        }
        assert!(log.body_bytes() <= MAX_TAB_BODIES);
        assert!(log.body("0").is_err());
        assert!(log.body("11").is_ok());
    }

    #[test]
    fn redirects_and_failures() {
        let mut log = NetworkLog::default();
        log.event(request("1", "http://a.example/"), &cx());
        let e = log.event(request("1", "https://a.example/"), &cx());
        assert_eq!(e[0].1["redirectResponse"]["url"], "http://a.example/");
        let e = log.event(
            NetEvent::Failed {
                request: "1".into(),
                error: "net::ERR_FAILED".into(),
                canceled: false,
            },
            &cx(),
        );
        assert_eq!(e[0].0, "Network.loadingFailed");
        assert_eq!(e[0].1["errorText"], "net::ERR_FAILED");
    }
}
