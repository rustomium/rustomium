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

struct Params(Vec<(String, Vec<u8>)>);

impl Params {
    fn first(&self, name: &str) -> Option<&[u8]> {
        self.0
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_slice())
    }

    fn text(&self, name: &str) -> Option<String> {
        self.first(name)
            .map(|v| String::from_utf8_lossy(v).into_owned())
    }

    fn has(&self, name: &str) -> bool {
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

fn header<'a>(request: &'a NetRequest, name: &str) -> Option<&'a str> {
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

fn served(url: &str, status: u16, headers: Vec<(&str, String)>, body: Vec<u8>) -> Served {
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
                Some("redirect") => redirect(root, client_origin, request, &p)?,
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
        "/common/redirect.py" => redirect(root, client_origin, request, &p),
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
        _ => None,
    }
}

/// `common/redirect.py?location=…`: the redirect is followed here (the
/// in-process server's responses are final), so the response is the
/// target's, at the target URL.
fn redirect(root: &Path, client_origin: &str, request: &NetRequest, p: &Params) -> Option<Served> {
    let location = p.text("location")?;
    let target = join(&request.url, &location)?;
    let status = p
        .text("status")
        .and_then(|s| s.parse().ok())
        .unwrap_or(302u16);
    let mut r = NetRequest {
        url: target.clone(),
        ..request.clone()
    };
    if status == 303 && r.method != "HEAD" {
        r.method = "GET".into();
        r.body = None;
    }
    let mut s =
        handle(root, client_origin, &r).or_else(|| crate::wpt_serve::serve(root, &target))?;
    s.url = target.split('#').next().unwrap_or(&target).to_owned();
    Some(s)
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
