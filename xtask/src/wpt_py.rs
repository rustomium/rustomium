//! Emulations of the WPT Python handlers (`.py`) that the server-sent
//! events tests (`eventsource/`) and some Fetch tests use, for the
//! in-process server of `cargo xtask wpt` ([`crate::wpt_serve`]), which
//! runs no Python. Each emulation answers like the handler for the
//! parameters the tests use; responses are whole (an endless handler such
//! as `message2.py` sends one round). Handler state kept in cookies by the
//! real handlers is kept in a process-wide map here.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use rustomium_bindings::NetRequest;

use crate::wpt_serve::Served;

/// The decoded query parameters of `url` (`+` is a space), in order.
fn query(url: &str) -> Vec<(String, Vec<u8>)> {
    let Some(q) = url
        .split_once('?')
        .map(|(_, q)| q.split('#').next().unwrap_or(q))
    else {
        return Vec::new();
    };
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (String::from_utf8_lossy(&decode(k)).into_owned(), decode(v))
        })
        .collect()
}

fn decode(s: &str) -> Vec<u8> {
    let raw = s.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
        if raw[i] == b'%'
            && i + 2 < raw.len()
            && let (Some(h), Some(l)) = (hex(raw[i + 1]), hex(raw[i + 2]))
        {
            out.push(h * 16 + l);
            i += 3;
        } else if raw[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    out
}

pub(crate) struct Params(Vec<(String, Vec<u8>)>);

impl Params {
    pub(crate) fn first(&self, name: &str) -> Option<&[u8]> {
        self.0
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_slice())
    }

    pub(crate) fn text(&self, name: &str) -> Option<String> {
        self.first(name)
            .map(|v| String::from_utf8_lossy(v).into_owned())
    }

    pub(crate) fn has(&self, name: &str) -> bool {
        self.first(name).is_some()
    }

    fn all(&self, name: &str) -> Vec<&[u8]> {
        self.0
            .iter()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v.as_slice())
            .collect()
    }
}

/// Handler state (the real handlers keep it in cookies).
fn jar() -> &'static Mutex<HashMap<String, String>> {
    static JAR: std::sync::OnceLock<Mutex<HashMap<String, String>>> = std::sync::OnceLock::new();
    JAR.get_or_init(Mutex::default)
}

fn jar_get(name: &str) -> Option<String> {
    jar().lock().ok()?.get(name).cloned()
}

fn jar_set(name: &str, value: Option<&str>) {
    if let Ok(mut j) = jar().lock() {
        match value {
            Some(v) => {
                j.insert(name.to_owned(), v.to_owned());
            }
            None => {
                j.remove(name);
            }
        }
    }
}

pub(crate) fn header<'a>(request: &'a NetRequest, name: &str) -> Option<&'a str> {
    request
        .headers
        .iter()
        .rev()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn path_of(url: &str) -> &str {
    let path_only = url.split(['?', '#']).next().unwrap_or(url);
    let after = path_only.split_once("://").map_or("", |(_, r)| r);
    after.find('/').map_or("/", |i| &after[i..])
}

pub(crate) fn served(
    url: &str,
    status: u16,
    headers: Vec<(&str, String)>,
    body: Vec<u8>,
) -> Served {
    let mut h: Vec<(String, String)> = headers
        .into_iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v))
        .collect();
    h.push(("content-length".into(), body.len().to_string()));
    Served {
        url: url.split('#').next().unwrap_or(url).to_owned(),
        status,
        headers: h,
        body,
        hops: Vec::new(),
        refused: false,
    }
}

const SSE: &str = "text/event-stream";

/// The response of an emulated handler for `request` (from a client of
/// origin `client_origin`), or `None` when `request.url` is not one.
pub(crate) fn handle(root: &Path, client_origin: &str, request: &NetRequest) -> Option<Served> {
    let url = request.url.as_str();
    let path = path_of(url);
    let p = Params(query(url));
    let origin_header = || {
        if client_origin.is_empty() {
            "null".to_owned()
        } else {
            client_origin.to_owned()
        }
    };
    let credentials = request.credentials == "include";
    match path {
        "/eventsource/resources/message.py" => Some(message(url, &p)),
        _ if path.starts_with("/resource-timing/resources/")
            || path == "/navigation-timing/resources/redirect-tao.py" =>
        {
            timing_handler(root, client_origin, request, &p)
        }
        "/eventsource/resources/message2.py" => Some(served(
            url,
            200,
            vec![("Content-Type", SSE.into()), ("Cache-Control", "no-cache".into())],
            b"data:msg\ndata: msg\n\n:\nfalsefield:msg\n\nfalsefield:msg\nData:data\n\ndata\n\ndata:end\n\n"
                .to_vec(),
        )),
        "/eventsource/resources/last-event-id.py" => {
            let body = match header(request, "last-event-id").filter(|v| !v.is_empty()) {
                Some(id) => format!("data: {id}\n\n").into_bytes(),
                None => {
                    let mut b = b"id: ".to_vec();
                    b.extend_from_slice(p.first("idvalue").unwrap_or("\u{2026}".as_bytes()));
                    b.extend_from_slice(b"\nretry: 200\ndata: hello\n\n");
                    b
                }
            };
            Some(served(url, 200, vec![("Content-Type", SSE.into())], body))
        }
        "/eventsource/resources/last-event-id2.py" => {
            let body: &[u8] = match p.text("type").and_then(|t| t.parse::<u32>().ok()).unwrap_or(1) {
                1 => b"id: 1\ndata: 1\n\ndata: 2\n\nid: 2\ndata:3\n\ndata:4\n\n",
                2 => b"id: 1\ndata: 1\n\nid:\ndata:2\n\ndata:3\n\n",
                3 => b"id: 1\ndata: 1\n\nid\ndata:2\n\ndata:3\n\n",
                _ => b"data: invalid_test\n\n",
            };
            Some(served(url, 200, vec![("Content-Type", SSE.into())], body.to_vec()))
        }
        "/eventsource/resources/status-error.py" => {
            let status = p
                .text("status")
                .and_then(|s| s.parse().ok())
                .unwrap_or(404);
            let body = if matches!(status, 204 | 205) {
                Vec::new()
            } else {
                b"data: data\n\n".to_vec()
            };
            Some(served(url, status, vec![("Content-Type", SSE.into())], body))
        }
        "/eventsource/resources/status-reconnect.py" => Some(status_reconnect(url, &p)),
        "/eventsource/resources/reconnect-fail.py" => {
            let name = format!("recon_fail_{}", p.text("id").unwrap_or_default());
            let (status, body): (u16, &[u8]) = match jar_get(&name).as_deref() {
                Some("opened") => {
                    jar_set(&name, Some("reconnected"));
                    (200, b"data: reconnected\n\n")
                }
                Some("reconnected") => {
                    jar_set(&name, None);
                    (204, b"data: closed\n\n")
                }
                _ => {
                    jar_set(&name, Some("opened"));
                    (200, b"retry: 2\ndata: opened\n\n")
                }
            };
            Some(served(url, status, vec![("Content-Type", SSE.into())], body.to_vec()))
        }
        "/eventsource/resources/cors.py" => {
            let origin = p.text("origin").unwrap_or_else(origin_header);
            let creds = p.text("credentials").unwrap_or_else(|| "true".into());
            let mut inner = match p.text("run").as_deref() {
                Some("message") => message(url, &p),
                Some("status-reconnect") => status_reconnect(url, &p),
                Some("cache-control") => event_stream_file(root, url, "cache-control", request),
                Some("redirect") => {
                    redirect(root, client_origin, request, &p, "location", "status")?
                }
                _ => served(url, 200, Vec::new(), Vec::new()),
            };
            inner
                .headers
                .retain(|(k, _)| !k.starts_with("access-control-allow-"));
            inner
                .headers
                .push(("access-control-allow-origin".into(), origin));
            inner
                .headers
                .push(("access-control-allow-credentials".into(), creds));
            Some(inner)
        }
        "/eventsource/resources/cors-cookie.py" => {
            let ident = p.text("ident").unwrap_or_else(|| "test".into());
            let last = header(request, "last-event-id").unwrap_or("");
            // Cross-origin cookies go only with credentials.
            let cookie = if credentials && jar_get(&format!("cookie:{ident}")).is_some() {
                "COOKIE"
            } else {
                "NO_COOKIE"
            };
            let origin = p.text("origin").unwrap_or_else(origin_header);
            let creds = p.text("credentials").unwrap_or_else(|| "true".into());
            let mut headers = Vec::new();
            if origin != "none" {
                headers.push(("Access-Control-Allow-Origin", origin));
            }
            if creds != "none" {
                headers.push(("Access-Control-Allow-Credentials", creds.clone()));
            }
            let stored = credentials && creds == "true";
            let body = match last {
                "" => {
                    headers.push(("Content-Type", SSE.into()));
                    if stored {
                        jar_set(&format!("cookie:{ident}"), Some("COOKIE"));
                    }
                    format!("id: 1\nretry: 200\ndata: first {cookie}\n\n")
                }
                "1" => {
                    headers.push(("Content-Type", SSE.into()));
                    if stored {
                        jar_set(&format!("cookie:{ident}"), None);
                    }
                    format!("id: 2\ndata: second {cookie}\n\n")
                }
                other => {
                    headers.push(("Content-Type", "stop".into()));
                    format!("data: {other}{cookie}\n\n")
                }
            };
            Some(served(url, 200, headers, body.into_bytes()))
        }
        "/subresource-integrity/signatures/resource.py" => {
            let mut headers = integrity_headers(&p);
            for (name, param) in [("signature", "signature"), ("signature-input", "signatureInput")]
            {
                if let Some(v) = p.text(param).filter(|v| !v.is_empty()) {
                    headers.push((name, v));
                }
            }
            let accepted = header(request, "accept-signature").unwrap_or("");
            headers.push(("accept-signature", accepted.to_owned()));
            headers.push(("access-control-expose-headers", "accept-signature".into()));
            let status = p.text("status").and_then(|s| s.parse().ok()).unwrap_or(200);
            let body = p.first("body").unwrap_or_default().to_vec();
            Some(served(url, status, headers, body))
        }
        "/subresource-integrity/unencoded-digest/tentative/resource.py" => {
            let body = p.first("body").unwrap_or_default().to_vec();
            Some(served(url, 200, integrity_headers(&p), body))
        }
        "/subresource-integrity/signatures/query-resource.py" => {
            let test = p.text("test");
            let signature = match test.as_deref() {
                None => "nddn9dgy3sPXvxoBcV5jxwCgejS3FOIuzXRmQ05V321MnArHDd1BydFm5Na3Q0gUNQFsBJus4+x8+VkTIjlFBA==",
                Some("") => "F4fftMcvtwmghk6n3J86MpYhDT9fPHInd69SXdKb8SB6cWQJMfaKxM0FmO1fJa/pnB2ThO/Sp077+vLURnDEBw==",
                Some("a") => "QYLmBgierby9E6Q9ZG92jT28+AF73cFHVgBeX/05hqFIt+MG8niYq3G3YWgxPigS7O1i2Vbxu7eQU1JYxht0Dw==",
                Some("/") => "6RY+KehKbGFhE9RItvGuYvs4uOTD7hTE23w5O/oTsvdM6kuU1gD7Y3x3KIjCxTjiFij+8xlFAyYYLsv3LaQSDg==",
                Some("\u{fc}") => "TMyMXXE6Pw0wBzeuBpaEOr9RI3WaZLNB7Rhu1euibMqTcp35y7JM3bWZICb7keSGZBvWbidbxrWfWFSsw+J0CA==",
                Some(other) => other,
            };
            Some(signed(
                url,
                "X48E9qOokqqrvdts8nOJRJN3OWDUoyWxBf7kbu9DBPE=",
                "\"unencoded-digest\";sf \"@query\";req",
                signature,
                br#"{"hello": "world"}"#,
            ))
        }
        "/subresource-integrity/signatures/accept-signature-script.py" => {
            let accepted = header(request, "accept-signature").unwrap_or("");
            let expected = p.text("header").unwrap_or_default();
            let (digest, signature, body): (_, _, &[u8]) = if accepted == expected {
                (
                    "dq6r7uJehA7JvZk7hczA4TM0uQ5Ad9WkKKihnuQ+B3c=",
                    "93PZphf5q5GJ0esZxDk/RJTG5WcExWsRAYSPgXdiQDQVyOH33qgwi0nvon9kQj7jdtoLg7uEOceGv/DBTAbRDQ==",
                    b"document.currentScript.setAttribute(`matched`, true);",
                )
            } else {
                (
                    "es+3YnsBqgi4mkbDZd3Vghz6PsqpNeg5CEJn7WOKzJI=",
                    "y91SB5QNcqsZBd0XOnuf83W1FOgTWYOP+0gJZ+Lj3JahopKDedZDne9LsJ1KmV4JnjpF8LF5jJzbOO5snLidAg==",
                    b"document.currentScript.setAttribute(`matched`, false);",
                )
            };
            Some(signed(url, digest, "\"unencoded-digest\";sf", signature, body))
        }
        "/fetch/api/resources/script-with-header.py" => {
            let body: &[u8] = match p.text("content").as_deref() {
                Some("empty") => b"",
                _ => b"console.log('Script loaded')",
            };
            let ty = p.text("mime").unwrap_or_default();
            Some(served(url, 200, vec![("Content-Type", ty)], body.to_vec()))
        }
        "/common/dispatcher/dispatcher.py" => {
            let headers = vec![
                ("Access-Control-Allow-Credentials", "true".to_owned()),
                ("Access-Control-Allow-Origin", origin_header()),
                ("Cache-Control", "no-cache, no-store, must-revalidate".to_owned()),
            ];
            let mut queues = lock(queues());
            let queue = queues.entry(p.text("uuid")?).or_default();
            let body = if p.has("show-headers") {
                let headers: serde_json::Map<String, serde_json::Value> = request
                    .headers
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone().into()))
                    .collect();
                queue.push_back(serde_json::Value::from(headers).to_string().into_bytes());
                Vec::new()
            } else if request.method == "POST" {
                queue.push_back(request.body.clone().unwrap_or_default());
                b"done".to_vec()
            } else {
                queue.pop_front().unwrap_or_else(|| b"not ready".to_vec())
            };
            Some(served(url, 200, headers, body))
        }
        "/reporting/resources/report.py" => Some(report(url, request, &p)),
        "/html/semantics/scripting-1/the-script-element/json-module/http-accept-header-checker.py" => {
            let accept = header(request, "accept").unwrap_or("");
            let headers = vec![
                ("Content-Type", "application/json".to_owned()),
                ("Access-Control-Allow-Origin", "*".to_owned()),
            ];
            let body = format!("{{\"accept\": \"{accept}\"}}");
            Some(served(url, 200, headers, body.into_bytes()))
        }
        "/html/semantics/forms/form-submission-0/form-echo.py" => {
            let body = request.body.as_deref().unwrap_or_default();
            let hex: Vec<String> = body.iter().map(|b| format!("{b:02x}")).collect();
            let headers = vec![("Content-Type", "text/plain".to_owned())];
            Some(served(url, 200, headers, hex.join(" ").into_bytes()))
        }
        "/html/semantics/forms/form-submission-0/resources/form-submission.py" => {
            let body = request.body.as_deref().unwrap_or_default();
            let content_type = request
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                .map_or("", |(_, v)| v.as_str());
            let ok = if p.text("query").as_deref() == Some("1") {
                match content_type {
                    "application/x-www-form-urlencoded" => body == b"foo=bara",
                    "text/plain" => body == b"qux=baz\r\n",
                    _ => {
                        let part = "name=\"foo\"\r\n\r\nbar\r\n";
                        String::from_utf8_lossy(body).contains(part)
                    }
                }
            } else {
                p.text("expected_body")
                    .is_some_and(|b| b.as_bytes() == body)
            };
            let headers = vec![("Content-Type", "text/plain".to_owned())];
            let body: &[u8] = if ok { b"OK" } else { b"FAIL" };
            Some(served(url, 200, headers, body.to_vec()))
        }
        "/html/semantics/forms/form-submission-target/form-target-iframe-helper.py" => {
            let headers = vec![("Content-Type", "text/plain".to_owned())];
            Some(served(url, 200, headers, b"OK".to_vec()))
        }
        "/common/redirect.py" | "/common/redirect-opt-in.py" => {
            if path.ends_with("opt-in.py") {
                crate::wpt_timing::allow_next(Some("*".into()));
            }
            redirect(root, client_origin, request, &p, "location", "status")
        }
        "/service-workers/service-worker/resources/redirect.py" => {
            redirect(root, client_origin, request, &p, "Redirect", "Status")
        }
        "/service-workers/service-worker/resources/fetch-access-control.py" => {
            fetch_access_control(url, request, &p)
        }
        "/service-workers/service-worker/resources/service-worker-csp-worker.py" => {
            // (The scripts are in the handler's own source.)
            let (name, policy) = match p.text("directive")?.as_str() {
                "default" => ("bodyDefault", "default-src 'self'"),
                "script" => ("bodyScript", "script-src 'self'"),
                "connect" => ("bodyConnect", "connect-src 'self'"),
                _ => return None,
            };
            let source = std::fs::read_to_string(root.join(&path[1..])).ok()?;
            let body = source.split_once(&format!("{name} = b'''"))?.1;
            let body = body.split_once("'''")?.0.as_bytes().to_vec();
            let headers = vec![
                ("Content-Type", "application/javascript".to_owned()),
                ("Content-Security-Policy", policy.to_owned()),
            ];
            Some(served(url, 200, headers, body))
        }
        "/service-workers/service-worker/resources/sandboxed-iframe-fetch-event-iframe.py" => {
            let mut headers = vec![("Content-Type", "text/html".to_owned())];
            let file = if p.has("test") {
                "sample.js"
            } else {
                if let Some(sandbox) = p.text("sandbox") {
                    headers.push(("Content-Security-Policy", format!("sandbox {sandbox}")));
                }
                "sandboxed-iframe-fetch-event-iframe.html"
            };
            let file = root
                .join("service-workers/service-worker/resources")
                .join(file);
            Some(served(url, 200, headers, std::fs::read(file).ok()?))
        }
        "/xhr/resources/content-in-chunks.py" => {
            let mut body = Vec::new();
            for c in p.all("chunk") {
                let hex = String::from_utf8_lossy(c);
                let bytes: Vec<u8> = (0..hex.len() / 2)
                    .filter_map(|i| u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok())
                    .collect();
                body.extend_from_slice(&bytes);
            }
            let ct = p.text("type").unwrap_or_else(|| "text/plain".into());
            Some(served(url, 200, vec![("Content-Type", ct)], body))
        }
        "/eventsource/resources/accept.event_stream" => {
            Some(event_stream_file(root, url, "accept", request))
        }
        "/eventsource/resources/cache-control.event_stream" => {
            Some(event_stream_file(root, url, "cache-control", request))
        }
        "/fetch/api/resources/trickle.py" => {
            // `count` chunks of `TEST_TRICKLE\n` (the delays are not kept).
            let count = p.text("count").and_then(|c| c.parse().ok()).unwrap_or(50usize);
            let mut headers = vec![("Content-Type", "text/plain".to_owned())];
            if p.has("notype") {
                headers.clear();
            }
            Some(served(
                url,
                200,
                headers,
                b"TEST_TRICKLE\n".repeat(count.min(10_000)),
            ))
        }
        "/common/echo.py" => {
            let headers = vec![
                ("X-XSS-Protection", "0".to_owned()),
                ("Content-Type", "text/html".to_owned()),
            ];
            Some(served(url, 200, headers, p.first("content")?.to_vec()))
        }
        // (The delay: see `wait_of`.)
        "/common/slow.py" => {
            let headers = vec![("Content-Type", "text/html".to_owned())];
            Some(served(url, 200, headers, Vec::new()))
        }
        "/workers/modules/resources/export-on-load-script.py" => {
            let headers = vec![
                ("Content-Type", "text/javascript".to_owned()),
                ("Access-Control-Allow-Origin", "*".to_owned()),
                ("Access-Control-Allow-Headers", "Service-Worker".to_owned()),
            ];
            let now = std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let body =
                format!("export const importedModules = ['export-on-load-script.js'];// {now}");
            Some(served(url, 200, headers, body.into_bytes()))
        }
        _ => crate::wpt_security::handle(root, client_origin, request, path, &p),
    }
}

/// How long (in ms) the handler of `request` takes to answer, and whether
/// it answers earlier, as soon as [`ready`]: `None` if it does not wait.
pub(crate) fn wait_of(request: &NetRequest) -> Option<(f64, bool)> {
    let p = Params(query(&request.url));
    let number = |name: &str| p.text(name).and_then(|v| v.trim().parse::<f64>().ok());
    match path_of(&request.url) {
        "/common/slow.py" => Some((number("delay").unwrap_or(2000.0), false)),
        "/reporting/resources/report.py" if request.method == "GET" => {
            Some((number("timeout").unwrap_or(0.5) * 1000.0, true))
        }
        _ => None,
    }
}

/// How often `report.py` looks for what it is asked (in ms).
pub(crate) const POLL: f64 = 500.0;

/// Whether `report.py` has what `request` asks for.
pub(crate) fn ready(request: &NetRequest) -> bool {
    let p = Params(query(&request.url));
    let Some(id) = p.text("reportID").or_else(|| p.text("endpoint")) else {
        return true;
    };
    let queues = lock(queues());
    let have = |kind: &str| queues.get(&format!("{kind}:{id}")).map_or(0, |q| q.len());
    match p.text("op").unwrap_or_default().as_str() {
        "" | "retrieve_report" => {
            let least = p.text("min_count").and_then(|c| c.parse().ok());
            have("report") >= least.unwrap_or(1)
        }
        "retrieve_count" => have("report-count") > 0,
        "retrieve_cookies" => have("report-cookies") > 0,
        _ => true,
    }
}

/// The messages waiting for each `uuid` of `dispatcher.py`, and the reports
/// `report.py` got for each `reportID`.
type Queues = Mutex<HashMap<String, std::collections::VecDeque<Vec<u8>>>>;

fn queues() -> &'static Queues {
    static QUEUES: std::sync::OnceLock<Queues> = std::sync::OnceLock::new();
    QUEUES.get_or_init(Mutex::default)
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `reporting/resources/report.py`: a `GET` gives back the reports posted to
/// it (once there are `min_count`; see [`wait_of`]), how many times it was
/// contacted or the cookies it got last; a `POST` records reports, or
/// deletes them.
fn report(url: &str, request: &NetRequest, p: &Params) -> Served {
    let error = |text: &str| served(url, 400, Vec::new(), text.as_bytes().to_vec());
    let reports_of = |id: &str| format!("report:{id}");
    let count_of = |id: &str| format!("report-count:{id}");
    let cookies_of = |id: &str| format!("report-cookies:{id}");
    let posted = request.body.as_deref().unwrap_or_default();
    let posted = serde_json::from_slice::<serde_json::Value>(posted).ok();
    if request.method == "OPTIONS" {
        let origin = header(request, "origin").unwrap_or_default();
        if origin.contains("www2") {
            return error("CORS preflight rejected for www2");
        }
        let headers = vec![
            ("Content-Type", "text/plain".to_owned()),
            ("Access-Control-Allow-Origin", "*".to_owned()),
            ("Access-Control-Allow-Methods", "post".to_owned()),
            ("Access-Control-Allow-Headers", "Content-Type".to_owned()),
        ];
        return served(url, 200, headers, b"CORS allowed".to_vec());
    }
    let mut queues = lock(queues());
    if request.method == "POST"
        && let Some(op) = posted.as_ref().and_then(|b| b.get("op"))
    {
        let ids = posted.as_ref().and_then(|b| b.get("reportIDs"));
        return match ids.and_then(|i| i.as_array()) {
            Some(ids) if op == "DELETE" => {
                for id in ids.iter().filter_map(|i| i.as_str()) {
                    queues.remove(&reports_of(id));
                }
                served(url, 200, Vec::new(), b"reports cleared".to_vec())
            }
            _ => error("op parameter value not recognized"),
        };
    }
    // (The original hashes `endpoint` into an id.)
    let Some(id) = p.text("reportID").or_else(|| p.text("endpoint")) else {
        return error("Either reportID or endpoint parameter is required.");
    };
    if request.method == "GET" {
        let body = match p.text("op").unwrap_or_default().as_str() {
            "" | "retrieve_report" => {
                let key = reports_of(&id);
                let least = p.text("min_count").and_then(|c| c.parse().ok());
                let have = queues.get(&key).map_or(0, |q| q.len());
                let reports: Vec<_> = if have < least.unwrap_or(1) {
                    Vec::new()
                } else if p.has("retain") {
                    queues.get(&key).cloned().unwrap_or_default().into()
                } else {
                    queues.remove(&key).unwrap_or_default().into()
                };
                let mut body = b"[".to_vec();
                body.extend(reports.join(&b','));
                body.push(b']');
                body
            }
            "retrieve_count" => {
                let count = queues.remove(&count_of(&id)).map_or(0, |q| q.len());
                format!("{{ \"report_count\": {count} }}").into_bytes()
            }
            "retrieve_cookies" => {
                let cookies = queues.remove(&cookies_of(&id));
                let cookies = cookies.and_then(|mut c| c.pop_front());
                let mut body = b"{ \"reportCookies\" : ".to_vec();
                body.extend(cookies.unwrap_or_else(|| b"\"None\"".to_vec()));
                body.push(b'}');
                body
            }
            _ => return error("op parameter value not recognized."),
        };
        let headers = vec![("Content-Type", "application/json".to_owned())];
        return served(url, 200, headers, body);
    }
    let reports = match posted {
        Some(serde_json::Value::Array(reports)) => reports,
        Some(report) => vec![report],
        None => return served(url, 500, Vec::new(), Vec::new()),
    };
    let header = |name: &str| {
        let found = request.headers.iter();
        let mut found = found.filter(|(n, _)| n.eq_ignore_ascii_case(name));
        found.next().map(|(_, v)| v.clone()).unwrap_or_default()
    };
    let cookies: serde_json::Map<String, serde_json::Value> = header("Cookie")
        .split(';')
        .filter_map(|c| c.trim().split_once('='))
        .map(|(name, value)| (name.to_owned(), value.into()))
        .collect();
    if !cookies.is_empty() {
        let cookies = serde_json::Value::from(cookies).to_string();
        queues.insert(cookies_of(&id), [cookies.into_bytes()].into());
    }
    let queue = queues.entry(reports_of(&id)).or_default();
    for mut report in reports {
        if let Some(report) = report.as_object_mut() {
            let metadata = serde_json::json!({ "content_type": header("Content-Type") });
            report.insert("metadata".into(), metadata);
        }
        queue.push_back(report.to_string().into_bytes());
    }
    let count = queues.entry(count_of(&id)).or_default();
    count.push_back(Vec::new());
    let mut headers = vec![("Content-Type", "text/plain".to_owned())];
    if !header("Origin").contains("www2") {
        headers.push(("Access-Control-Allow-Origin", "*".to_owned()));
    }
    let mut body = b"Recorded report ".to_vec();
    body.extend_from_slice(request.body.as_deref().unwrap_or_default());
    served(url, 200, headers, body)
}

/// The headers the `resource.py` handlers of `subresource-integrity/` make
/// of their `digest`, `cors` and `type` parameters.
fn integrity_headers(p: &Params) -> Vec<(&'static str, String)> {
    let mut headers = Vec::new();
    if let Some(digest) = p.text("digest").filter(|d| !d.is_empty()) {
        headers.push(("unencoded-digest", digest));
    }
    if p.first("cors").is_some_and(|v| !v.is_empty()) {
        headers.push(("access-control-allow-origin", "*".to_owned()));
    }
    let ty = p.text("type").unwrap_or_else(|| "text/plain".into());
    headers.push(("content-type", ty));
    headers
}

/// A response signed with the test key of RFC 9421.
fn signed(url: &str, digest: &str, components: &str, signature: &str, body: &[u8]) -> Served {
    let input = format!(
        "signature=({components}); keyid=\"JrQLj5P/89iXES9+vFgrIy29clF9CC/oPPsw3c5D0bs=\"; \
         tag=\"sri\""
    );
    let headers = vec![
        ("content-type", "application/json".to_owned()),
        ("access-control-allow-origin", "*".to_owned()),
        ("unencoded-digest", format!("sha-256=:{digest}:")),
        ("signature-input", input),
        ("signature", format!("signature=:{signature}:")),
    ];
    served(url, 200, headers, body.to_vec())
}

/// The image `fetch-access-control.py` sends.
const PNG_IMAGE: &[u8] = b"\
    \x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x10\
    \x00\x00\x00\x10\x08\x06\x00\x00\x00\x1f\xf3\xff\x61\x00\x00\x00\x01\x73\x52\x47\
    \x42\x00\xae\xce\x1c\xe9\x00\x00\x00\x04\x67\x41\x4d\x41\x00\x00\xb1\x8f\x0b\xfc\
    \x61\x05\x00\x00\x00\x09\x70\x48\x59\x73\x00\x00\x0e\xc4\x00\x00\x0e\xc4\x01\x95\
    \x2b\x0e\x1b\x00\x00\x00\x21\x49\x44\x41\x54\x38\x4f\x63\x7c\x2b\xa3\xf2\x9f\x81\
    \x02\xc0\x04\xa5\xc9\x06\xa3\x06\x8c\x1a\x00\x02\xa3\x06\x0c\xbc\x01\x0c\x0c\x00\
    \x12\xca\x02\x4c\x55\xae\x9e\x64\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82";

/// Redirects to the parameter `to`, with the status in `status`.
fn redirect(
    root: &Path,
    client_origin: &str,
    request: &NetRequest,
    p: &Params,
    to: &str,
    status: &str,
) -> Option<Served> {
    let location = p.text(to)?;
    let status = p.text(status).and_then(|s| s.parse().ok());
    follow(
        root,
        client_origin,
        request,
        &location,
        status.unwrap_or(302),
    )
}

/// The most redirects of a request.
const MOST_REDIRECTS: u32 = 20;

/// Follows a redirect to `location` (the in-process server's responses are
/// final): the target's response, with the URLs it came by.
pub(crate) fn follow(
    root: &Path,
    client_origin: &str,
    request: &NetRequest,
    location: &str,
    status: u16,
) -> Option<Served> {
    thread_local! {
        static DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        static FIRST: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    }
    let target = join(&request.url, location)?;
    crate::wpt_timing::redirected(&request.url, &target);
    // As the network service: a refused redirect is not followed.
    if DEPTH.get() == 0 {
        FIRST.set(request.url.clone());
    }
    let first = FIRST.with_borrow(String::clone);
    if rustomium_csp::pending::check(request.csp.as_deref(), &first, &target) {
        return Some(Served {
            refused: true,
            ..served(&target, 0, Vec::new(), Vec::new())
        });
    }
    let mut r = NetRequest {
        url: target.clone(),
        ..request.clone()
    };
    if (status == 303 && r.method != "HEAD") || (matches!(status, 301 | 302) && r.method == "POST")
    {
        r.method = "GET".into();
        r.body = None;
    }
    let depth = DEPTH.replace(DEPTH.get() + 1);
    let found = if depth < MOST_REDIRECTS {
        crate::wpt_serve::ask(root, client_origin, &r)
    } else {
        None
    };
    DEPTH.set(depth);
    let mut found = found?;
    let target = target.split('#').next().unwrap_or(&target);
    if found.url != target {
        found.hops.insert(0, target.to_owned());
    }
    Some(found)
}

/// `fetch-access-control.py`, without its videos and authentication.
fn fetch_access_control(url: &str, request: &NetRequest, p: &Params) -> Option<Served> {
    if ["Auth", "AuthFail", "VIDEO"].iter().any(|k| p.has(k)) {
        return None;
    }
    let mut headers = vec![("X-ServiceWorker-ServerHeader", "SetInTheServer".to_owned())];
    for (parameter, name) in [
        ("ACAOrigin", "Access-Control-Allow-Origin"),
        ("ACAHeaders", "Access-Control-Allow-Headers"),
        ("ACAMethods", "Access-Control-Allow-Methods"),
        ("ACACredentials", "Access-Control-Allow-Credentials"),
        ("ACEHeaders", "Access-Control-Expose-Headers"),
    ] {
        headers.extend(p.text(parameter).map(|v| (name, v)));
    }
    if p.has("PNGIMAGE") {
        headers.push(("Content-Type", "image/png".to_owned()));
        return Some(served(url, 200, headers, PNG_IMAGE.to_vec()));
    }
    let get: serde_json::Map<String, serde_json::Value> = query(url)
        .into_iter()
        .map(|(k, v)| (k, String::from_utf8_lossy(&v).into_owned().into()))
        .collect();
    let sent: serde_json::Map<String, serde_json::Value> = request
        .headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone().into()))
        .collect();
    let body = String::from_utf8_lossy(request.body.as_deref().unwrap_or_default()).into_owned();
    let data = serde_json::json!({
        "jsonpResult": "success", "method": request.method, "headers": sent, "body": body,
        "files": [], "GET": get, "POST": {}, "username": "undefined", "password": "undefined",
        "cookie": "undefined",
    });
    let body = format!("report( {data} )").into_bytes();
    Some(served(url, 200, headers, body))
}

fn join(base: &str, rel: &str) -> Option<String> {
    let b = rustomium_url::Url::parse(base).ok()?;
    Some(b.join(rel).ok()?.href())
}

fn message(url: &str, p: &Params) -> Served {
    let mime = p.text("mime").unwrap_or_else(|| SSE.into());
    let mut body = p.first("message").unwrap_or(b"data: data").to_vec();
    if p.text("newline").as_deref() != Some("none") {
        body.extend_from_slice(b"\n\n");
    }
    body.push(b'\n');
    served(url, 200, vec![("Content-Type", mime)], body)
}

fn status_reconnect(url: &str, p: &Params) -> Served {
    let status_code = p.text("status").unwrap_or_else(|| "204".into());
    let name = format!(
        "request{}",
        p.text("id").unwrap_or_else(|| status_code.clone())
    );
    if jar_get(&name).as_deref() == Some(status_code.as_str()) {
        jar_set(&name, None);
        served(
            url,
            200,
            vec![("Content-Type", SSE.into())],
            b"data: data\n\n".to_vec(),
        )
    } else {
        jar_set(&name, Some(&status_code));
        let mut body = b"retry: 2\n".to_vec();
        if p.has("ok_first") {
            body.extend_from_slice(b"data: ok\n\n");
        }
        served(
            url,
            status_code.parse().unwrap_or(204),
            vec![("Content-Type", SSE.into())],
            body,
        )
    }
}

/// `eventsource/resources/<name>.event_stream`: `data: {{headers[name]}}`
/// with the request's header (as the network service sends it: a request
/// that bypasses the cache has `Cache-Control: no-cache`).
fn event_stream_file(root: &Path, url: &str, name: &str, request: &NetRequest) -> Served {
    let _ = root;
    let value = header(request, name).map(str::to_owned).or_else(|| {
        (name == "cache-control" && matches!(request.cache.as_str(), "no-store" | "reload"))
            .then(|| "no-cache".to_owned())
    });
    served(
        url,
        200,
        vec![("Content-Type", SSE.into())],
        format!("data: {}\n\n", value.unwrap_or_default()).into_bytes(),
    )
}

/// The handlers of the resource-timing and navigation-timing tests (those
/// that take their time are not emulated).
fn timing_handler(
    root: &Path,
    client_origin: &str,
    request: &NetRequest,
    p: &Params,
) -> Option<Served> {
    let url = request.url.as_str();
    let go = |location: &str| follow(root, client_origin, request, location, 302);
    let origin = header(request, "origin")
        .unwrap_or(client_origin)
        .to_owned();
    let status = || p.text("status").and_then(|s| s.parse().ok()).unwrap_or(200);
    let mut headers = Vec::new();
    for (name, param) in [
        ("access-control-allow-origin", "allow_origin"),
        ("timing-allow-origin", "tao_value"),
        ("content-type", "content_type"),
        ("content-encoding", "content_encoding"),
    ] {
        headers.extend(p.text(param).map(|v| (name, v)));
    }
    let file = |name: &str| std::fs::read(root.join("resource-timing/resources").join(name));
    let name = path_of(url).rsplit('/').next().unwrap_or("");
    match name {
        "TAOResponse.py" => {
            headers.push(("access-control-allow-origin", origin.clone()));
            let host = origin.rsplit_once(':').map_or("", |(h, _)| h);
            let allow = match p.text("tao").as_deref()? {
                "wildcard" => "*".to_owned(),
                "null" => "null".into(),
                "Null" => "Null".into(),
                "origin" => origin,
                "space" => format!("{origin} *"),
                "multi" => format!("{origin}, *"),
                "multi_wildcard" => "*, *".into(),
                "match_origin" => format!("{origin}, fake"),
                "match_wildcard" => "fake, *".into(),
                "uppercase" => origin.to_uppercase(),
                t => match t.strip_prefix("origin_port_") {
                    Some(port) => format!("{host}:{port}"),
                    None => String::new(),
                },
            };
            if !allow.is_empty() {
                headers.push(("timing-allow-origin", allow));
            }
            if p.has("img") {
                headers.push(("content-type", "image/png".into()));
                return Some(served(url, 200, headers, file("blue.png").ok()?));
            }
            headers.push(("content-type", "text/plain".into()));
            Some(served(url, 200, headers, b"TEST".to_vec()))
        }
        "status-code.py" | "content-type.py" => Some(served(url, status(), headers, Vec::new())),
        "empty.py" => Some(served(
            url,
            200,
            vec![("content-type", "text/plain".into())],
            Vec::new(),
        )),
        "content-encoding-headers.py" => {
            headers.push(("content-type", "text/javascript".into()));
            Some(served(url, 200, headers, file("dummy.js").ok()?))
        }
        "cors-ahem.py" => {
            let headers = vec![
                ("content-type", "font/truetype".into()),
                ("access-control-allow-origin", "*".into()),
                ("timing-allow-origin", "*".into()),
            ];
            let font = std::fs::read(root.join("fonts/Ahem.ttf")).ok()?;
            Some(served(url, 200, headers, font))
        }
        "resource-timing-content-length.py" => {
            let headers = vec![("content-type", "text/plain;charset=UTF-8".into())];
            let content = p.first("content")?;
            // (The server ends the connection before what it promised.)
            let promised = p.text("length").and_then(|l| l.parse::<usize>().ok());
            if promised.is_some_and(|n| n > content.len()) {
                return None;
            }
            let content = &content[..promised.unwrap_or(content.len())];
            Some(served(url, 200, headers, content.to_vec()))
        }
        "redirect-cors.py" => {
            crate::wpt_timing::allow_next(p.text("timing_allow_origin"));
            go(&p.text("location")?)
        }
        "redirect-tao.py" => {
            crate::wpt_timing::allow_next(p.text("tao"));
            go(&p.text("location")?)
        }
        "multi_redirect.py" => {
            let get = |name: &str| p.text(name);
            let page = get("page_origin")?;
            let cross = get("cross_origin")?;
            let last = get("final_resource")?;
            let allow = get("tao_value").unwrap_or_else(|| "*".into());
            let steps: i32 = get("tao_steps").and_then(|s| s.parse().ok()).unwrap_or(0);
            let step: u32 = get("step").and_then(|s| s.parse().ok()).unwrap_or(1);
            let escaped = last
                .replace('%', "%25")
                .replace('&', "%26")
                .replace('?', "%3F")
                .replace('=', "%3D");
            let next = format!(
                "/resource-timing/resources/multi_redirect.py?page_origin={page}\
                 &cross_origin={cross}&final_resource={escaped}&tao_value={allow}\
                 &tao_steps={}&step={}",
                steps - 1,
                step + 1
            );
            if steps > 0 {
                crate::wpt_timing::allow_next(Some(allow));
            }
            go(&match step {
                1 => format!("{cross}{next}"),
                2 => format!("{page}{next}"),
                _ => format!("{page}{last}"),
            })
        }
        _ => None,
    }
}
