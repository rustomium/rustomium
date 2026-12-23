//! The Python handlers of `common/security-features/` (what the generated
//! tests of Content Security Policy, referrer policies, mixed content and
//! upgraded requests are made of) and of `content-security-policy/`. Texts
//! come from the templates and the handlers' own sources.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use rustomium_bindings::NetRequest;

use crate::wpt_py::{Params, follow, header, lock, served};
use crate::wpt_serve::Served;

type Headers = Vec<(&'static str, String)>;

/// `request.server.stash`, by path and key.
fn stash() -> &'static Mutex<HashMap<(String, String), String>> {
    static STASH: std::sync::OnceLock<Mutex<HashMap<(String, String), String>>> =
        std::sync::OnceLock::new();
    STASH.get_or_init(Mutex::default)
}

/// The request as JSON, as `subresource.py` gives it to the payloads.
fn headers_json(request: &NetRequest) -> String {
    let mut headers = serde_json::Map::new();
    if let Ok(url) = rustomium_url::Url::parse(&request.url) {
        let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
        let host = url.host().map(|h| h.to_string()).unwrap_or_default();
        headers.insert("host".into(), format!("{host}{port}").into());
    }
    for (name, value) in &request.headers {
        headers.insert(name.to_ascii_lowercase(), value.clone().into());
    }
    serde_json::to_string_pretty(&headers).unwrap_or_default()
}

/// Fills in `%(name)s`.
fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(at) = rest.find("%(") {
        out.push_str(&rest[..at]);
        let found = rest[at + 2..].split_once(")s");
        let value = found.and_then(|(name, after)| {
            let (_, value) = values.iter().find(|(n, _)| *n == name)?;
            Some((*value, after))
        });
        match value {
            Some((value, after)) => {
                out.push_str(value);
                rest = after;
            }
            None => {
                out.push_str("%(");
                rest = &rest[at + 2..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The `n`th triple-quoted string of a handler's source.
fn literal(source: &str, n: usize) -> Option<&str> {
    let quote = if source.contains("'''") {
        "'''"
    } else {
        "\"\"\""
    };
    source.split(quote).nth(2 * n + 1)
}

/// A format string (`str.format()`, `f""`) with the values of its fields.
fn format_string(text: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(['{', '}']) {
        out.push_str(&rest[..at]);
        let from = &rest[at..];
        let value = values.iter().find_map(|(name, value)| {
            let after = from.strip_prefix('{')?.strip_prefix(name)?;
            Some((*value, after.strip_prefix('}')?))
        });
        if let Some((value, after)) = value {
            out.push_str(value);
            rest = after;
        } else {
            // (`{{` and `}}` are braces.)
            out.push_str(&from[..1]);
            rest = &from[if from.starts_with("{{") || from.starts_with("}}") {
                2
            } else {
                1
            }..];
        }
    }
    out.push_str(rest);
    out
}

/// `encode_string_as_bmp_image()` of `image.py`: a bit per channel, three
/// pixels a byte.
fn bmp(text: &str) -> Vec<u8> {
    let mut pixels: Vec<[u8; 3]> = Vec::new();
    for byte in text.bytes() {
        let bit = |i: u32| if byte >> (7 - i) & 1 == 1 { 255 } else { 0 };
        pixels.push([bit(0), bit(1), bit(2)]);
        pixels.push([bit(3), bit(4), bit(5)]);
        pixels.push([bit(6), bit(7), 0]);
    }
    let side = pixels.len().isqrt();
    let side = if side * side < pixels.len() {
        side + 1
    } else {
        side
    };
    pixels.resize(side * side, [0; 3]);
    let word = |n: usize| (n as u32).to_le_bytes();
    let mut out = b"BM".to_vec();
    out.extend(word(54 + 3 * side * side));
    out.extend([0, 0, 0, 0, 54, 0, 0, 0]);
    out.extend([40, 0, 0, 0]);
    out.extend(word(side));
    out.extend(word(side));
    out.extend([1, 0, 24]);
    out.extend([0; 25]);
    for row in pixels.chunks(side.max(1)).rev() {
        for [r, g, b] in row {
            out.extend([b, g, r]);
        }
        out.resize(out.len() + (4 - side * 3 % 4) % 4, 0);
    }
    out
}

/// The font in the source of `font.py`: the byte strings `decodebytes()`
/// is given.
fn font(source: &str) -> Option<Vec<u8>> {
    let text: String = source
        .split_once("decodebytes(")?
        .1
        .lines()
        .filter_map(|l| l.split_once("b\"")?.1.split('"').next())
        .collect();
    crate::bench::cdp::base64_decode(&text).ok()
}

/// `create_url()` of `subresource.py`: the request's URL without a
/// parameter of its query, at another scheme or origin.
fn create_url(url: &str, change: &str, without: &str) -> Option<String> {
    let url = url.split('#').next().unwrap_or(url);
    let (base, query) = url.split_once('?').unwrap_or((url, ""));
    let (scheme, rest) = base.split_once("://")?;
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let hostname = host.split(':').next().unwrap_or(host);
    let (scheme, host) = match change {
        "swap-scheme" if scheme == "https" => ("http", format!("{hostname}:8443")),
        "swap-scheme" => ("https", format!("{hostname}:8443")),
        // Nothing answers HTTP there: only an upgraded request gets
        // through.
        "downgrade" if scheme == "https" => ("http", format!("{hostname}:8443")),
        "downgrade" => return None,
        "swap-origin" => {
            let host = match host.strip_prefix("www1.") {
                Some(host) => host.to_owned(),
                None => format!("www1.{host}"),
            };
            (scheme, host)
        }
        "keep-scheme" | "keep-origin" => (scheme, host.to_owned()),
        _ => return None,
    };
    let query: Vec<&str> = query
        .split('&')
        .filter(|p| !p.is_empty() && p.split('=').next() != Some(without))
        .collect();
    let query = match &query[..] {
        [] => String::new(),
        query => format!("?{}", query.join("&")),
    };
    Some(format!("{scheme}://{host}{path}{query}"))
}

/// `preprocess_stash_action()` of `subresource.py`.
fn stash_action(url: &str, p: &Params) -> Option<Served> {
    let action = p.text("action")?;
    let path = p
        .text("path")
        .unwrap_or_else(|| url.split(['?', '#']).next().unwrap_or(url).to_owned());
    let key = p.text("key").unwrap_or_default();
    let place = (path, key.clone());
    let mut stash = lock(stash());
    let body = match action.as_str() {
        "put" => {
            stash.insert(place, p.text("value").unwrap_or_default());
            serde_json::json!({ "status": "success", "result": key })
        }
        "purge" => {
            stash.remove(&place);
            return None;
        }
        "check-scheme" => {
            if url.starts_with("https:") {
                stash.insert(place, "upgraded".to_owned());
            }
            return None;
        }
        "take" => {
            let value = stash.remove(&place);
            let status = match value.as_deref() {
                Some("upgraded") => "upgraded",
                None => "allowed",
                Some(_) => "blocked",
            };
            serde_json::json!({ "status": status, "result": value })
        }
        _ => return None,
    };
    let headers = vec![
        ("content-type", "text/javascript".to_owned()),
        ("cache-control", "no-cache; must-revalidate".to_owned()),
    ];
    Some(served(url, 200, headers, body.to_string().into_bytes()))
}

/// The response of a handler here at `path`, or `None`.
pub(crate) fn handle(
    root: &Path,
    client_origin: &str,
    request: &NetRequest,
    path: &str,
    p: &Params,
) -> Option<Served> {
    if let Some(name) = path.strip_prefix("/common/security-features/subresource/") {
        return subresource(root, client_origin, request, path, name, p);
    }
    if let Some(name) = path.strip_prefix("/common/security-features/scope/") {
        return scope(root, request, name, p);
    }
    content_security_policy(root, client_origin, request, path, p)
}

/// `common/security-features/subresource/`.
fn subresource(
    root: &Path,
    client_origin: &str,
    request: &NetRequest,
    path: &str,
    name: &str,
    p: &Params,
) -> Option<Served> {
    let url = request.url.as_str();
    let directory = root.join("common/security-features/subresource");
    let name = name.strip_suffix(".py").filter(|n| !n.contains('/'))?;
    let source = std::fs::read_to_string(directory.join(format!("{name}.py"))).ok()?;
    if name == "referrer" {
        let body = format!(
            "window.referrer = '{}'",
            header(request, "referer").unwrap_or_default()
        );
        let headers = vec![("Content-Type", "text/javascript".to_owned())];
        return Some(served(url, 200, headers, body.into_bytes()));
    }
    let redirection = p.text("redirection").filter(|r| r != "no-redirect");
    if let Some(change) = redirection {
        let target = create_url(url, &change, "redirection")?;
        return follow(root, client_origin, request, &target, 301);
    }
    if let Some(answer) = stash_action(url, p) {
        return Some(answer);
    }
    let template = |name: &str| {
        std::fs::read_to_string(directory.join(format!("template/{name}.template")))
            .ok()
            .map(|t| t.replace("\r\n", "\n"))
    };
    let json = headers_json(request);
    let filled = |name: &str| Some(fill(&template(name)?, &[("headers", &json)]).into_bytes());
    let data = || format!("{{\"headers\": {json}}}");
    let id = p.text("id").unwrap_or_default();
    let property = p.text("property").unwrap_or_default();
    let values = [("id", id.as_str()), ("property", property.as_str())];
    let place = (path.to_owned(), id.clone());
    let store = || {
        if p.has("id") {
            lock(stash()).insert(place.clone(), data());
        }
    };
    let mut cache = "no-cache; must-revalidate";
    let mut more: Headers = Vec::new();
    let script = "application/javascript";
    let (ty, body) = match name {
        "font" | "image" | "stylesheet" | "svg" if p.has("report-headers") => {
            let data = lock(stash()).remove(&place)?;
            ("application/json", data.into_bytes())
        }
        "audio" => {
            let file = root.join("webaudio/resources/sin_440Hz_-6dBFS_1s.wav");
            ("audio/wav", std::fs::read(file).ok()?)
        }
        "video" => {
            let file = root.join("media/movie_5.webm");
            ("video/webm", std::fs::read(file).ok()?)
        }
        "document" => ("text/html", filled("document.html")?),
        "empty" => ("text/plain", Vec::new()),
        "font" => {
            store();
            ("application/x-font-truetype", font(&source)?)
        }
        "image" => {
            store();
            ("image/bmp", bmp(&data()))
        }
        "script" => (script, filled("script.js")?),
        "shared-worker" => (script, filled("shared-worker.js")?),
        "worker" => (script, filled("worker.js")?),
        "static-import" => {
            if let Some(name) = p.text("contentSecurityPolicy") {
                more.push(("content-security-policy", policy(&name)?.to_owned()));
            }
            let imported = p.text("import_url")?;
            let imported = crate::wpt_serve::percent_decode(&imported.replace('+', "%2B"));
            let text = fill(&template("static-import.js")?, &[("import_url", &imported)]);
            (script, text.into_bytes())
        }
        "stylesheet" => {
            let policy = p.text("referrer-policy");
            more.push((
                "referrer-policy",
                policy.unwrap_or_else(|| "unsafe-url".into()),
            ));
            let text = if p.has("import-rule") {
                let imported = create_url(url, "swap-origin", "import-rule")?;
                format!("@import url('{imported}');")
            } else {
                store();
                match p.text("type").as_deref() {
                    None | Some("image") => fill(&template("image.css")?, &values),
                    Some("font") => fill(&template("font.css")?, &values),
                    Some("svg") => fill(&template("svg.css")?, &values),
                    _ => String::new(),
                }
            };
            ("text/css", text.into_bytes())
        }
        "svg" if p.has("embedded-svg") => (
            "image/svg+xml",
            fill(&template("svg.embedded")?, &values).into_bytes(),
        ),
        "svg" => {
            store();
            let text = "<svg xmlns='http://www.w3.org/2000/svg'></svg>";
            ("image/svg+xml", text.into())
        }
        "xhr" => {
            cache = "no-store";
            ("application/json", data().into_bytes())
        }
        _ => return None,
    };
    let mut headers = vec![
        ("access-control-allow-origin", "*".to_owned()),
        ("content-type", ty.to_owned()),
        ("cache-control", cache.to_owned()),
    ];
    headers.append(&mut more);
    Some(served(url, 200, headers, body))
}

/// `get_csp_value()` of `static-import.py`.
fn policy(name: &str) -> Option<&'static str> {
    Some(match name {
        "script-src-wildcard" => "script-src * 'unsafe-inline'",
        "script-src-self" => "script-src 'self' 'unsafe-inline'",
        "script-src-none" => "script-src 'none'",
        "worker-src-wildcard" => "worker-src *",
        "worker-src-self" => "worker-src 'self'",
        "worker-src-none" => "worker-src 'none'",
        _ => return None,
    })
}

/// `common/security-features/scope/`: a document or a worker that makes
/// the requests it is sent.
fn scope(root: &Path, request: &NetRequest, name: &str, p: &Params) -> Option<Served> {
    let url = request.url.as_str();
    let directory = root.join("common/security-features/scope/template");
    let template = |name: &str| {
        std::fs::read_to_string(directory.join(name))
            .ok()
            .map(|t| t.replace("\r\n", "\n"))
    };
    let origin = crate::wpt_serve::origin_of(url)?;
    let deliveries = p.text("policyDeliveries").unwrap_or_else(|| "[]".into());
    let deliveries: serde_json::Value = serde_json::from_str(&deliveries).ok()?;
    let mut headers = vec![
        ("access-control-allow-origin", "*".to_owned()),
        ("cache-control", "no-cache; must-revalidate".to_owned()),
    ];
    let (mut meta, mut error) = (String::new(), String::new());
    let worker = name == "worker.py";
    for delivery in deliveries.as_array()? {
        let text = |k: &str| delivery[k].as_str().unwrap_or("None");
        match (text("deliveryType"), text("key"), text("value")) {
            ("meta", _, _) if worker => {
                error = "<meta> cannot be used in WorkerGlobalScope".into();
            }
            ("meta", "referrerPolicy", value) => {
                meta.push_str(&format!("<meta name=\"referrer\" content=\"{value}\">"));
            }
            ("http-rp", "referrerPolicy", value) => {
                headers.push(("referrer-policy", value.to_owned()));
            }
            ("http-rp", "mixedContent", "opt-in") if worker => {
                headers.push((
                    "content-security-policy",
                    "block-all-mixed-content".to_owned(),
                ));
            }
            ("http-rp", "upgradeInsecureRequests", "upgrade") if worker => {
                headers.push((
                    "content-security-policy",
                    "upgrade-insecure-requests".to_owned(),
                ));
            }
            ("http-rp", key, _) if worker => {
                error = format!("invalid delivery key for http-rp: {key}");
            }
            ("meta" | "http-rp", _, _) => error = "invalid delivery key".into(),
            (ty, _, _) if worker => error = format!("invalid deliveryType: {ty}"),
            _ => error = "invalid deliveryType".into(),
        }
    }
    let (ty, body) = match name {
        "document.py" => (
            "text/html",
            fill(
                &template("document.html.template")?,
                &[
                    ("meta", &meta),
                    ("error", &error),
                    ("scriptOrigin", &origin),
                ],
            ),
        ),
        "worker.py" => {
            let common = format!("{origin}/common/security-features/resources/common.sub.js");
            let import = match p.text("type").as_deref() {
                None | Some("classic") => format!("importScripts(\"{common}\");"),
                _ => format!("import \"{common}\";"),
            };
            let template = template("worker.js.template")?;
            (
                "text/javascript",
                fill(&template, &[("import", &import), ("error", &error)]),
            )
        }
        _ => return None,
    };
    headers.push(("content-type", ty.to_owned()));
    Some(served(url, 200, headers, body.into_bytes()))
}

/// The handlers of `content-security-policy/`.
fn content_security_policy(
    root: &Path,
    client_origin: &str,
    request: &NetRequest,
    path: &str,
    p: &Params,
) -> Option<Served> {
    let url = request.url.as_str();
    let name = path.strip_prefix("/content-security-policy/")?;
    if !name.ends_with(".py") {
        return None;
    }
    let source = std::fs::read_to_string(root.join(&path[1..])).ok()?;
    let source = source.replace("\r\n", "\n");
    const CSP: &str = "content-security-policy";
    let html = |mut more: Headers, body: String| {
        more.insert(0, ("content-type", "text/html".to_owned()));
        Some(served(url, 200, more, body.into_bytes()))
    };
    match name {
        "embedded-enforcement/support/echo-allow-csp-from.py" => {
            let id = p.text("id")?;
            let allow = p.text("allow_csp_from").map(|v| ("allow-csp-from", v));
            let body = literal(&source, 0)?.replace("%s", &id);
            html(allow.into_iter().collect(), body)
        }
        "embedded-enforcement/support/echo-policy-multiple.py" => {
            let policies = ["policy", "policy2", "policy3"];
            let policies = policies.iter().filter_map(|k| Some((CSP, p.text(k)?)));
            let body = literal(&source, 0)?.replace("%s", &p.text("id")?);
            html(policies.collect(), body)
        }
        "embedded-enforcement/support/echo-required-csp.py" => {
            let sent = |name| header(request, name).filter(|v| !v.is_empty());
            // (As `json.dumps()` spells it.)
            let quoted = |v: Option<&str>| serde_json::Value::from(v).to_string();
            let message = format!(
                "{{\"test_header_injection\": {}, \"required_csp\": {}}}",
                quoted(sent("Test-Header-Injection")),
                quoted(sent("Sec-Required-CSP"))
            );
            let second = p.text("second_level_iframe_csp").unwrap_or_default();
            let second = if !p.has("include_second_level_iframe") {
                String::new()
            } else if second.is_empty() {
                literal(&source, 1)?.to_owned()
            } else {
                format_string(literal(&source, 0)?, &[("0", &second)])
            };
            let sent = headers_json(request);
            let values = [("0", &*message), ("1", &*second), ("2", &*sent)];
            let body = format_string(literal(&source, 2)?, &values);
            html(vec![("allow-csp-from", "*".to_owned())], body)
        }
        "generic/support/304-response.py" => {
            let again = header(request, "If-None-Match").is_some_and(|v| !v.is_empty());
            let nonce = if again { "nonce-def" } else { "nonce-abc" };
            let policy = format!(
                "script-src '{nonce}' 'sha256-IIB78ZS1RMMrAWpsLg/RrDbVPhI14rKm3sFOeKPYulw='"
            );
            let headers = vec![
                ("content-type", "text/html".to_owned()),
                (CSP, policy),
                (
                    "cache-control",
                    "private, max-age=0, must-revalidate".to_owned(),
                ),
                ("etag", "123456".to_owned()),
            ];
            let (status, body) = if again {
                (304, "")
            } else {
                (200, literal(&source, 0)?)
            };
            Some(served(url, status, headers, body.into()))
        }
        "parsing/support/csp.py" => {
            let policy = p.text("policy")?;
            // (The bytes are shown as Python writes them.)
            let quote = if policy.contains('\'') && !policy.contains('"') {
                '"'
            } else {
                '\''
            };
            let shown = format!("b{quote}{policy}{quote}");
            let body = format_string(literal(&source, 0)?, &[("csp", &shown)]);
            html(vec![(CSP, policy)], body)
        }
        "plugin-types/resources/blank.pdf.py" => {
            let headers = vec![("content-type", "application/pdf".to_owned())];
            Some(served(url, 200, headers, b"%PDF-1.0\n%%EOF\n".to_vec()))
        }
        "reporting/support/not-embeddable-frame.py" => {
            let options = p.text("xFrameOptions").map(|v| ("x-frame-options", v));
            let mut headers: Headers = options.into_iter().collect();
            let name = if p.text("reportOnly").as_deref() == Some("true") {
                "content-security-policy-report-only"
            } else {
                CSP
            };
            let policy = format!(
                "frame-ancestors 'none'; report-uri {}/reporting/resources/report.py?op=put&reportID={}",
                p.text("reportUriBase").unwrap_or_default(),
                p.text("reportID")?
            );
            headers.push((name, policy));
            // (wptserve's default type.)
            headers.push(("content-type", "text/html".to_owned()));
            Some(served(url, 200, headers, b"{}".to_vec()))
        }
        "reporting/support/redirect-throw-function.sub.py" => {
            let at = url.find("redirect-throw-function")?;
            let target = format!("{}throw-function.js?secret=1234#ref", &url[..at]);
            follow(root, client_origin, request, &target, 302)
        }
        "reporting/support/set-cookie.py" => {
            let days = std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() / 86_400);
            let year = 1970 + days * 400 / 146_097 + 1;
            let value = p.text("value").unwrap_or_else(|| "1".into());
            let cookie = format!(
                "{}={value}; Path={}; Expires=09 Jun {year} 10:18:14 GMT",
                p.text("name")?,
                p.text("path")?
            );
            let headers = vec![
                ("content-type", "application/json".to_owned()),
                ("set-cookie", cookie),
            ];
            Some(served(url, 200, headers, b"{}".to_vec()))
        }
        "support/echo-policy.py" => {
            let body = "<!DOCTYPE html><title>Echo.</title>".to_owned();
            html(vec![(CSP, p.text("policy")?)], body)
        }
        "support/incremental-pdf.py" => {
            // (Whole: the delays between its chunks are not kept.)
            let directory = root.join("content-security-policy/support");
            let mut body = std::fs::read(directory.join("linearized.pdf")).ok()?;
            let mut headers = vec![
                ("content-type", "application/pdf".to_owned()),
                ("accept-ranges", "bytes".to_owned()),
                (
                    "cache-control",
                    "no-cache, no-store, must-revalidate".to_owned(),
                ),
            ];
            let mut status = 200;
            if let Some(range) = header(request, "range").filter(|r| !r.is_empty()) {
                let total = body.len();
                let range = range.strip_prefix("bytes=").and_then(|r| r.split_once('-'));
                let range = range.and_then(|(from, to)| {
                    let to = if to.is_empty() {
                        total - 1
                    } else {
                        to.parse::<usize>().ok()?.min(total - 1)
                    };
                    Some((from.parse::<usize>().ok()?, to))
                });
                let Some((from, to)) = range else {
                    return Some(served(url, 416, Vec::new(), Vec::new()));
                };
                status = 206;
                headers.push(("content-range", format!("bytes {from}-{to}/{total}")));
                body = body.get(from..=to).unwrap_or_default().to_vec();
            }
            Some(served(url, status, headers, body))
        }
        "support/resource.py" => {
            let headers = vec![("access-control-allow-origin", "*".to_owned())];
            let body = b"{ \"result\": \"success\" }".to_vec();
            Some(served(url, 200, headers, body))
        }
        "unsafe-eval/support/echo-eval-with-policy.py" => {
            let body = literal(&source, 0)?.to_owned();
            html(vec![(CSP, p.text("policy")?)], body)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_strings() {
        assert_eq!(fill("a %(b)s %(c)s %", &[("b", "1")]), "a 1 %(c)s %");
        assert_eq!(
            format_string("{{ {0} }} {1}", &[("0", "x"), ("1", "{y}")]),
            "{ x } {y}"
        );
        assert_eq!(literal("f('''a''', '''b''')", 1), Some("b"));
    }

    #[test]
    fn redirections_change_the_url() {
        let url = "https://web-platform.test:8443/a.py?x=1&redirection=r&y";
        let to = |change| create_url(url, change, "redirection");
        assert_eq!(
            to("swap-origin").as_deref(),
            Some("https://www1.web-platform.test:8443/a.py?x=1&y")
        );
        assert_eq!(
            to("downgrade").as_deref(),
            Some("http://web-platform.test:8443/a.py?x=1&y")
        );
        assert_eq!(to("other"), None);
        let back = create_url(
            "http://www1.a:1/b?import-rule",
            "swap-origin",
            "import-rule",
        );
        assert_eq!(back.as_deref(), Some("http://a:1/b"));
    }

    #[test]
    fn images_hold_the_headers() {
        // `encode_string_as_bmp_image("A")`: 0b01000001.
        let image = bmp("A");
        assert_eq!(image.len(), 54 + 2 * (2 * 3 + 2));
        assert_eq!(image[2], 54 + 12);
        // The last row comes first: the third pixel (bits 6 and 7).
        assert_eq!(image[54..57], [0, 255, 0]);
        assert_eq!(image[62..65], [0, 255, 0]);
    }
}
