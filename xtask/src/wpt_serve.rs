//! The WPT server, in-process (for `cargo xtask wpt`): the WPT checkout is
//! served at every `*.web-platform.test` origin with wptserve's behaviors
//! that tests rely on and that are cheap to provide: MIME types by
//! extension, `<file>.headers` files, `.sub.` substitution and the
//! `?pipe=header(…)|status(…)|sub` pipes. Python handlers (`.py`) are not
//! run (404). Window pages also get a view host ([`WptView`]) that runs
//! `fetch()` / `XMLHttpRequest` against this server (with CORS between the
//! test origins), loads and decodes `<img>` images like the renderer does
//! (`rustomium_renderer::image_decode`), and registers `@font-face` /
//! `FontFace` fonts for canvas text. Style and layout queries
//! (`getComputedStyle()`, element geometry, hit testing) are answered by
//! the renderer's engine ([`rustomium_renderer::LayoutHost`]) in an
//! 800×600 viewport, with the page's stylesheets loaded from the checkout
//! and Ahem installed as a system font, as WPT expects.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use rustomium_bindings::csp::{self, Effective};
use rustomium_bindings::loadtiming;
use rustomium_bindings::submission::Submission;
use rustomium_bindings::{NetRequest, NetResponse};
use rustomium_dom::{Dom, Namespace, NodeData, NodeId};
use rustomium_net::cookies::{CookieJar, CookieSource};
use rustomium_script::{Page, ViewHost};
use rustomium_style::stylesheet::UrlModifiers;
use rustomium_text::{FontContext, WebFontFace};

use crate::wpt_sub::{Escape, substitute};
use crate::wpt_timing;

/// A WebGL transport (`cargo xtask webgl-cts`).
struct GlLink(Rc<dyn rustomium_webgl::context::Transport>);

impl std::fmt::Debug for GlLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GlLink")
    }
}

/// A response of the in-process server.
#[derive(Debug, Clone)]
pub(crate) struct Served {
    /// Final URL (without the fragment).
    pub(crate) url: String,
    pub(crate) status: u16,
    /// Response headers (names lower-cased), in order.
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
    /// The URLs its redirects went through, without the first and the last.
    pub(crate) hops: Vec<String>,
    /// Whether a policy refused one of them ([`NetRequest::csp`]).
    pub(crate) refused: bool,
}

impl Served {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The values of all the headers of that name.
    pub(crate) fn combined(&self, name: &str) -> Option<String> {
        let values: Vec<&str> = self
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect();
        (!values.is_empty()).then(|| values.join(", "))
    }

    pub(crate) fn content_type(&self) -> String {
        self.header("content-type").unwrap_or("").to_owned()
    }
}

fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "",
    }
}

/// The MIME type wptserve gives a file extension.
fn mime_for(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "js" | "mjs" => "text/javascript",
        "json" => "application/json",
        "html" | "htm" => "text/html",
        "xhtml" | "xht" => "application/xhtml+xml",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "css" => "text/css",
        "csv" => "text/csv",
        "txt" => "text/plain",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "wasm" => "application/wasm",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "ogv" => "video/ogg",
        "oga" | "ogg" => "audio/ogg",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

pub(crate) fn percent_decode(s: &str) -> String {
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
    String::from_utf8_lossy(&out).into_owned()
}

/// How long the `trickle` pipe of a URL delays its response (`d` steps, in
/// seconds; `r` repeats are not counted).
fn trickle_delay(url: &str) -> std::time::Duration {
    let mut seconds = 0.0;
    for (name, args) in pipes(url) {
        if name == "trickle" {
            seconds += args
                .iter()
                .flat_map(|a| a.split(':'))
                .filter_map(|step| step.trim().strip_prefix('d')?.parse::<f64>().ok())
                .sum::<f64>();
        }
    }
    std::time::Duration::from_secs_f64(seconds.clamp(0.0, 10.0))
}

/// The wptserve pipes of a URL (`?pipe=a(..)|b(..)`): their names and
/// arguments. As in wptserve, a backslash escapes a character of an
/// argument (`\(`, `\)`, `\,`), and an argument ends at `,` or `)`.
fn pipes(url: &str) -> Vec<(String, Vec<String>)> {
    let Some(q) = url
        .split_once('?')
        .map(|(_, q)| q.split('#').next().unwrap_or(q))
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for value in q.split('&').filter_map(|part| part.strip_prefix("pipe=")) {
        let value = percent_decode(value);
        let mut chars = value.chars();
        let (mut name, mut args, mut arg) = (String::new(), Vec::new(), None::<String>);
        loop {
            let c = chars.next();
            match (&mut arg, c) {
                (None, None | Some('|')) => {
                    let name = std::mem::take(&mut name);
                    let args = std::mem::take(&mut args);
                    if !name.trim().is_empty() {
                        out.push((name.trim().to_owned(), args));
                    }
                    if c.is_none() {
                        break;
                    }
                }
                (None, Some('(')) => arg = Some(String::new()),
                (None, Some(c)) => name.push(c),
                (Some(_), None | Some(')')) => args.extend(arg.take()),
                (Some(a), Some(',')) => args.push(std::mem::take(a)),
                (Some(a), Some('\\')) => a.extend(chars.next().map(|c| match c {
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    c => c,
                })),
                (Some(a), Some(c)) => a.push(c),
            }
        }
    }
    out
}

/// The URL path (without query and fragment) of a `*.web-platform.test`
/// URL.
fn url_path(url: &str) -> &str {
    let path_only = url.split(['?', '#']).next().unwrap_or(url);
    let after = path_only.split_once("://").map_or("", |(_, r)| r);
    after.find('/').map_or("/", |i| &after[i..])
}

/// Whether a server of the scheme of `url` listens on its port.
pub(crate) fn listens(url: &str) -> bool {
    let Ok(url) = rustomium_url::Url::parse(url) else {
        return false;
    };
    match url.scheme() {
        "http" => matches!(url.port(), Some(8000..=8003)),
        "https" => matches!(url.port(), Some(8443..=8446)),
        _ => true,
    }
}

/// Serves `url` from the checkout at `root` (`None`: not a test-server URL
/// or nothing there, i.e. 404 for a test-server URL).
pub(crate) fn serve(root: &Path, url: &str) -> Option<Served> {
    let path_only = url.split('#').next().unwrap_or(url);
    if let Some((ct, body)) = rustomium_bindings::workers::decode_data_url(url) {
        return Some(Served {
            url: path_only.to_owned(),
            status: 200,
            headers: vec![("content-type".into(), ct)],
            body,
            hops: Vec::new(),
            refused: false,
        });
    }
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    let path = url_path(url);
    let ext = path.rsplit_once('.').map_or("", |(_, e)| e);
    if ext == "py" {
        return None;
    }
    let mut headers: Vec<(String, String)> =
        vec![("content-type".to_owned(), mime_for(ext).to_owned())];
    let mut status = 200;
    if !listens(url) {
        return None;
    }
    let body = if path.ends_with(".any.worker.js") {
        let source = generated_from(path).unwrap_or_default();
        load_headers(
            &root.join(source.trim_start_matches('/')),
            url,
            &mut headers,
        );
        crate::wpt::any_worker_script(root, path)?.into_bytes()
    } else if path == "/resources/testdriver-vendor.js" {
        // Computed roles and names, and user input performed by the runner
        // through the engine's input path (see `crate::wpt_input`).
        include_bytes!("testdriver-vendor.js").to_vec()
    } else {
        let host = crate::wpt::WptHost {
            root: root.to_path_buf(),
            url: String::new(),
            agent: crate::wpt::AgentSlot::default(),
            missing: Default::default(),
        };
        let file = host.path_for(url)?;
        if !file.is_file() {
            return None;
        }
        let bytes = std::fs::read(&file).ok()?;
        if ext == "asis" {
            return as_is(path_only, &bytes);
        }
        load_headers(&file, url, &mut headers);
        if no_query.contains(".sub.") {
            substitute(
                &String::from_utf8_lossy(&bytes),
                url,
                Escape::for_path(path),
            )
            .into_bytes()
        } else {
            bytes
        }
    };
    let mut body = body;
    for (name, args) in pipes(url) {
        let arg = |i: usize| args.get(i).map(|a| a.trim());
        match name.as_str() {
            "header" => {
                let (Some(k), Some(v)) = (arg(0), arg(1)) else {
                    continue;
                };
                let append = arg(2).is_some_and(|a| a.eq_ignore_ascii_case("true"));
                set_header(&mut headers, k, v, append);
            }
            "status" => {
                if let Some(s) = arg(0).and_then(|s| s.parse::<u16>().ok()) {
                    status = s;
                }
            }
            "sub" => {
                let escape = match arg(0) {
                    Some("none") => Escape::None,
                    _ => Escape::Html,
                };
                body = substitute(&String::from_utf8_lossy(&body), url, escape).into_bytes();
            }
            _ => {}
        }
    }
    headers.push(("content-length".into(), body.len().to_string()));
    Some(Served {
        url: path_only.to_owned(),
        status,
        headers,
        body,
        hops: Vec::new(),
        refused: false,
    })
}

/// An `.asis` file: the response as the server sends it, with its head.
fn as_is(url: &str, bytes: &[u8]) -> Option<Served> {
    let mut rest = bytes;
    let mut line = || {
        let end = rest.iter().position(|&b| b == b'\n')?;
        let line = String::from_utf8_lossy(&rest[..end]).trim().to_owned();
        rest = &rest[end + 1..];
        Some(line)
    };
    let status = line()?.split(' ').nth(1)?.parse().ok()?;
    let mut headers = Vec::new();
    while let Some(line) = line().filter(|l| !l.is_empty()) {
        let (name, value) = line.split_once(':')?;
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
    }
    Some(Served {
        url: url.to_owned(),
        status,
        headers,
        body: rest.to_vec(),
        hops: Vec::new(),
        refused: false,
    })
}

/// Adds the headers of the `.sub.headers` or `.headers` file of `file` and
/// of its directory (`__dir__`). A name that comes twice is sent twice, in
/// place of ours.
fn load_headers(file: &Path, url: &str, headers: &mut Vec<(String, String)>) {
    let read = |file: &Path| {
        let path = |ext: &str| {
            let mut path = file.as_os_str().to_owned();
            path.push(ext);
            PathBuf::from(path)
        };
        match std::fs::read_to_string(path(".sub.headers")) {
            Ok(h) => Some(substitute(&h, url, Escape::None)),
            Err(_) => std::fs::read_to_string(path(".headers")).ok(),
        }
    };
    let mut named = std::collections::HashSet::new();
    let all = [read(&file.with_file_name("__dir__")), read(file)];
    for line in all.iter().flatten().flat_map(|h| h.lines()) {
        if let Some((k, v)) = line.split_once(':') {
            let again = !named.insert(k.trim().to_ascii_lowercase());
            set_header(headers, k.trim(), v.trim(), again);
        }
    }
}

/// The file whose headers the page or script that wptserve generates at
/// `path` gets (`None`: it is a file itself).
fn generated_from(path: &str) -> Option<String> {
    [
        (".any.html", ".any.js"),
        (".any.worker.html", ".any.js"),
        (".any.sharedworker.html", ".any.js"),
        (".any.serviceworker.html", ".any.js"),
        (".any.worker.js", ".any.js"),
        (".window.html", ".window.js"),
        (".worker.html", ".worker.js"),
    ]
    .iter()
    .find_map(|(made, source)| Some(format!("{}{source}", path.strip_suffix(made)?)))
}

/// The headers of the test page at `url`.
pub(crate) fn page_headers(root: &Path, url: &str) -> Served {
    let path = url_path(url).trim_start_matches('/');
    let file = generated_from(path).unwrap_or_else(|| path.to_owned());
    let mut headers = Vec::new();
    load_headers(&root.join(file), url, &mut headers);
    let page = Served {
        url: url.split('#').next().unwrap_or(url).to_owned(),
        status: 200,
        headers,
        body: Vec::new(),
        hops: Vec::new(),
        refused: false,
    };
    store_cookies(&page);
    page
}

/// The cookies of the test that runs (a process runs one at a time).
fn cookies() -> std::sync::MutexGuard<'static, CookieJar> {
    static JAR: std::sync::OnceLock<std::sync::Mutex<CookieJar>> = std::sync::OnceLock::new();
    lock(JAR.get_or_init(std::sync::Mutex::default))
}

/// Forgets the cookies of the last test.
pub(crate) fn reset_cookies() {
    cookies().clear();
}

/// Keeps the cookies a response sets.
fn store_cookies(served: &Served) {
    let set = |(k, _): &&(String, String)| k == "set-cookie";
    let mut set = served.headers.iter().filter(set).peekable();
    if set.peek().is_none() {
        return;
    }
    let Ok(url) = rustomium_url::Url::parse(&served.url) else {
        return;
    };
    let mut jar = cookies();
    for (_, cookie) in set {
        let now = std::time::SystemTime::now();
        jar.set_cookie(&url, cookie, CookieSource::Http, now);
    }
}

/// The server's response to `request` from a client of `client_origin`,
/// from a handler or a file (`None`: 404), after its redirects. Cookies go
/// with the request and come with the response as its credentials mode has
/// it (none given: as elements and navigations do, always).
pub(crate) fn ask(root: &Path, client_origin: &str, request: &NetRequest) -> Option<Served> {
    wpt_timing::answered(client_origin, &request.url, || {
        answer(root, client_origin, request)
    })
}

fn answer(root: &Path, client_origin: &str, request: &NetRequest) -> Option<Served> {
    if !request.url.starts_with("http") {
        return serve(root, &request.url);
    }
    let credentials = match request.credentials.as_str() {
        "omit" => false,
        "same-origin" => origin_of(&request.url).as_deref() == Some(client_origin),
        _ => true,
    };
    let mut request = request.clone();
    request
        .headers
        .retain(|(k, _)| !k.eq_ignore_ascii_case("cookie"));
    if credentials && let Ok(url) = rustomium_url::Url::parse(&request.url) {
        let now = std::time::SystemTime::now();
        let sent = cookies().cookie_header(&url, CookieSource::Http, now);
        let sent = sent.filter(|c| !c.is_empty());
        request.headers.extend(sent.map(|c| ("cookie".into(), c)));
    }
    let served = crate::wpt_py::handle(root, client_origin, &request)
        .or_else(|| serve(root, &request.url))?;
    if credentials {
        store_cookies(&served);
    }
    Some(served)
}

fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: &str, append: bool) {
    let name = name.to_ascii_lowercase();
    if !append {
        headers.retain(|(k, _)| *k != name);
    }
    headers.push((name, value.to_owned()));
}

/// `scheme://host:port` of a URL (lower-cased), or `None`.
pub(crate) fn origin_of(url: &str) -> Option<String> {
    let u = rustomium_url::Url::parse(url).ok()?;
    Some(u.origin().ascii_serialization())
}

/// Whether a response passes the CORS check for a request from `origin`
/// (Fetch §4.9).
fn cors_ok(served: &Served, origin: &str, credentials: bool) -> bool {
    let allowed = match served.header("access-control-allow-origin") {
        Some("*") => return !credentials,
        Some(o) => o.trim() == origin,
        None => false,
    };
    let with = served.header("access-control-allow-credentials");
    allowed && (!credentials || with == Some("true"))
}

/// The document, worker script, image… at `url`: a file, or from a handler.
/// `guard` checks its redirects.
pub(crate) fn serve_page(
    root: &Path,
    client_url: &str,
    url: &str,
    guard: Option<&csp::Guard>,
) -> Option<Served> {
    serve_submission(root, client_url, url, guard, None)
}

/// [`serve_page`], for a form that is submitted there.
pub(crate) fn serve_submission(
    root: &Path,
    client_url: &str,
    url: &str,
    guard: Option<&csp::Guard>,
    form: Option<&Submission>,
) -> Option<Served> {
    let mut request = NetRequest {
        method: "GET".into(),
        url: url.to_owned(),
        csp: form
            .and_then(|f| f.guard.clone())
            .or_else(|| guard.map(|g| Box::new(g.clone()))),
        ..NetRequest::default()
    };
    if let Some(post) = form.and_then(|f| f.post.as_ref()) {
        request.method = "POST".into();
        request.body = Some(post.body.clone());
        let content_type = post.content_type.clone();
        request.headers.push(("content-type".into(), content_type));
    }
    let origin = origin_of(client_url).unwrap_or_default();
    let mut served = ask(root, &origin, &request)?;
    // (A request has one guard here: what the page around the frame says
    // is checked where the redirects of the form led.)
    if form.is_some_and(|f| f.guard.is_some())
        && let (Some(g), Ok(url)) = (guard, rustomium_url::Url::parse(&served.url))
    {
        served.refused |= g.blocks(&url);
    }
    Some(served)
}

/// The server's response to `request` (`None`: 404), once its digest and
/// signatures are checked (`Err`: they are wrong), as the network service
/// does.
fn exchange(
    root: &Path,
    client_origin: &str,
    request: &NetRequest,
) -> Result<Option<Served>, String> {
    use rustomium_integrity::{Metadata, signature};
    let metadata = Metadata::parse(&request.integrity);
    let served = match signature::accept_signature(metadata.keys()) {
        Some(wanted) => {
            let mut request = request.clone();
            request.headers.push(("accept-signature".into(), wanted));
            ask(root, client_origin, &request)
        }
        None => ask(root, client_origin, request),
    };
    let Some(served) = served else {
        return Ok(None);
    };
    if served.refused {
        return Err("blocked by the Content Security Policy".into());
    }
    let header = |name: &str| served.header(name).map(str::to_owned);
    if metadata.keys().is_empty() && !signature::asks_for_checks(&header) {
        return Ok(Some(served));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let method = if request.method.is_empty() {
        "GET"
    } else {
        &request.method
    };
    signature::check_signed_by(
        &signature::Exchange {
            method,
            url: &rustomium_url::Url::parse(&served.url).map_err(|_| "invalid URL")?,
            status: served.status,
            header: &header,
            body: &served.body,
            now,
        },
        metadata.keys(),
    )?;
    Ok(Some(served))
}

/// The response a script or style sheet element of a document at
/// `client_origin` gets for `url`, or `None` if it fails: the CORS check,
/// the status and its integrity.
pub(crate) fn subresource(
    root: &Path,
    client_origin: &str,
    url: &str,
    cors: rustomium_script::CorsSetting,
    integrity: &str,
    csp: Option<&rustomium_bindings::csp::Guard>,
    accept: &str,
) -> Option<Served> {
    use rustomium_script::CorsSetting;
    let request = NetRequest {
        method: "GET".into(),
        url: url.to_owned(),
        integrity: integrity.to_owned(),
        csp: csp.map(|g| Box::new(g.clone())),
        headers: vec![("accept".into(), accept.to_owned())],
        credentials: match cors {
            CorsSetting::Anonymous => "same-origin",
            _ => "include",
        }
        .into(),
        ..NetRequest::default()
    };
    let served = exchange(root, client_origin, &request).ok()??;
    let same_origin = url.starts_with("data:")
        || (origin_of(url).as_deref() == Some(client_origin)
            && origin_of(&served.url).as_deref() == Some(client_origin));
    let opaque = !same_origin && cors == CorsSetting::NoCors;
    if !same_origin
        && !opaque
        && !cors_ok(&served, client_origin, cors == CorsSetting::UseCredentials)
    {
        return None;
    }
    let intact = rustomium_bindings::integrity::check(integrity, url, opaque, &served.body).is_ok();
    ((200..300).contains(&served.status) && intact).then_some(served)
}

/// The response to the request of a worker's script, if its mode allows it.
pub(crate) fn worker_script(
    root: &Path,
    client_origin: &str,
    request: &NetRequest,
) -> Result<Served, String> {
    let url = &request.url;
    let served = exchange(root, client_origin, request)?
        .filter(|s| (200..300).contains(&s.status))
        .ok_or_else(|| format!("404 {url}"))?;
    // (A worker of a `data:` URL has an opaque origin, but may load what the
    // server lets anybody have.)
    let is_local = !url.starts_with("http");
    let same_origin = is_local
        || std::iter::once(url)
            .chain(&served.hops)
            .chain([&served.url])
            .all(|u| origin_of(u).as_deref() == Some(client_origin));
    let allowed = match request.mode.as_str() {
        "no-cors" => true,
        "cors" => same_origin || cors_ok(&served, client_origin, request.credentials == "include"),
        _ => same_origin,
    };
    if allowed {
        Ok(served)
    } else {
        Err(format!("{url} is cross-origin"))
    }
}

const SAFELISTED: &[&str] = &[
    "cache-control",
    "content-language",
    "content-length",
    "content-type",
    "expires",
    "last-modified",
    "pragma",
];

/// Runs a `fetch()` / XHR request of a client at `client_url` against the
/// in-process server: same-origin requests get basic responses; cross-origin
/// ones need CORS (`cors` mode), are opaque (`no-cors`) or fail
/// (`same-origin`).
pub(crate) fn respond(root: &Path, client_url: &str, request: &NetRequest) -> NetResponse {
    let mut r = respond_untimed(root, client_url, request);
    r.timing = wpt_timing::take_shared(r.kind == "cors");
    r
}

fn respond_untimed(root: &Path, client_url: &str, request: &NetRequest) -> NetResponse {
    let not_found = || NetResponse {
        status: 404,
        status_text: "Not Found".into(),
        url: request.url.clone(),
        kind: "basic".into(),
        headers: vec![("content-type".into(), "text/html".into())],
        ..NetResponse::default()
    };
    let is_data = request
        .url
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("data:"));
    let client_origin = origin_of(client_url);
    let target_origin = origin_of(&request.url);
    // A worker from a data: URL keeps its creator's origin, which is not
    // known here: its requests are treated as same-origin.
    let opaque_client = client_url
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("data:"));
    let same_origin =
        is_data || opaque_client || (client_origin.is_some() && client_origin == target_origin);
    let failed = || NetResponse {
        status: 0,
        kind: "error".into(),
        url: request.url.clone(),
        ..NetResponse::default()
    };
    let Ok(served) = exchange(root, client_origin.as_deref().unwrap_or_default(), request) else {
        return failed();
    };
    let Some(mut served) = served else {
        if !listens(&request.url) {
            return failed();
        }
        if same_origin || request.mode == "no-cors" {
            return not_found();
        }
        return failed();
    };
    served.headers.retain(|(k, _)| k != "set-cookie");
    // A redirect to another origin makes it a cross-origin request.
    let same_origin = same_origin
        && (is_data
            || opaque_client
            || (origin_of(&served.url) == client_origin
                && served.hops.iter().all(|h| origin_of(h) == client_origin)));
    if same_origin {
        return NetResponse {
            status: served.status,
            status_text: status_text(served.status).into(),
            url: served.url,
            kind: "basic".into(),
            headers: served.headers,
            body: if request.method == "HEAD" {
                Vec::new()
            } else {
                served.body
            },
            ..NetResponse::default()
        };
    }
    let origin = client_origin.unwrap_or_else(|| "null".to_owned());
    match request.mode.as_str() {
        "no-cors" => NetResponse {
            status: 0,
            url: String::new(),
            kind: "opaque".into(),
            source: request.url.clone(),
            ..NetResponse::default()
        },
        "cors" | "" if cors_ok(&served, &origin, request.credentials == "include") => {
            let exposed: Vec<String> = served
                .header("access-control-expose-headers")
                .unwrap_or("")
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            let headers = served
                .headers
                .iter()
                .filter(|(k, _)| {
                    SAFELISTED.contains(&k.as_str()) || exposed.iter().any(|e| e == k || e == "*")
                })
                .cloned()
                .collect();
            NetResponse {
                status: served.status,
                status_text: status_text(served.status).into(),
                url: served.url,
                kind: "cors".into(),
                headers,
                body: served.body,
                ..NetResponse::default()
            }
        }
        _ => failed(),
    }
}

/// A [`respond`] result as a fetch result (`kind: "error"` is a network
/// error).
pub(crate) fn as_result(r: NetResponse) -> Result<NetResponse, String> {
    if r.kind == "error" {
        Err(format!("network error (CORS) for {}", r.url))
    } else {
        Ok(r)
    }
}

/// The state of an `<img>` element's image.
#[derive(Debug, Clone)]
enum ImageState {
    /// Decoded (natural size in CSS px), and whether it is CORS-same-origin
    /// (canvas origin-clean flag).
    Loaded(rustomium_gfx::Image, f64, f64, bool),
    /// Failed to load or decode.
    Broken,
    /// Loaded, but without pixels to draw (an SVG image without a natural
    /// size).
    NoPixels,
}

/// The viewport of WPT windows (wptrunner's default window size).
pub(crate) const VIEWPORT: (f32, f32) = (800.0, 600.0);

/// Ahem (`fonts/Ahem.ttf` of the checkout), read once per process.
fn ahem(root: &Path) -> &'static [u8] {
    static AHEM: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    AHEM.get_or_init(|| std::fs::read(root.join("fonts").join("Ahem.ttf")).unwrap_or_default())
}

/// The decoded text of a style sheet.
fn sheet_text(served: &Served) -> String {
    let ct = served.content_type().to_ascii_lowercase();
    let charset = ct
        .split(';')
        .find_map(|p| p.trim().strip_prefix("charset=").map(str::to_owned));
    rustomium_renderer::encoding::decode_stylesheet(
        &served.body,
        charset.as_deref().map(|c| c.trim_matches(['"', '\''])),
        Some(encoding_rs::UTF_8),
    )
}

/// What the layout engine was given of the page's stylesheets.
#[derive(Debug, Default)]
struct Sheets {
    /// The DOM version they were last synchronized with.
    version: Option<u64>,
    /// The URL loaded for each `<link rel=stylesheet>`.
    links: HashMap<NodeId, String>,
    /// The events to fire at `<link>` elements whose sheet loaded or failed.
    events: Vec<(NodeId, &'static str)>,
    /// The `<link>` sheets the server is still sending (`trickle`): until
    /// when, and their URL.
    late: HashMap<NodeId, (std::time::Instant, String)>,
    /// Those of [`Self::late`] that block rendering.
    blocking: std::collections::HashSet<NodeId>,
    /// `<style>` texts whose `@import`s / `@font-face` rules were handled.
    styles: std::collections::HashSet<String>,
}

/// An `@font-face` rule with the URL its sources resolve against.
type Face = (
    rustomium_style::stylesheet::FontFaceRule,
    rustomium_url::Url,
);

/// The view host of a WPT window: networking, images, fonts, and style and
/// layout queries (see the module docs).
#[derive(Debug)]
pub(crate) struct WptView {
    root: PathBuf,
    url: String,
    fonts: Rc<RefCell<FontContext>>,
    layout: rustomium_renderer::LayoutHost,
    sheets: RefCell<Sheets>,
    /// The page's script environment (its windows: frame documents).
    env: RefCell<std::rc::Weak<rustomium_bindings::Env>>,
    /// The documents of the page's frames (their sheets load too).
    frame_docs: RefCell<Vec<NodeId>>,
    /// CSS images already loaded (or failed), by computed URL.
    css_images: RefCell<std::collections::HashSet<Arc<str>>>,
    /// The style sheet being loaded, with its imports, blocks rendering.
    sheet_blocks: std::cell::Cell<bool>,
    images: RefCell<HashMap<NodeId, ImageState>>,
    /// The URL (and crossorigin attribute) each `<img>` was last loaded
    /// for.
    seen: RefCell<HashMap<NodeId, (String, Option<String>)>>,
    net: RefCell<Vec<(u64, NetRequest)>>,
    /// Requests of handlers that take their time (see
    /// [`crate::wpt_py::wait_of`]), with when to look again and when they
    /// answer at the latest (page clock).
    held: RefCell<Vec<(f64, f64, u64, NetRequest)>>,
    /// Answers of service workers to intercepted requests, and how many are
    /// outstanding.
    intercepted: std::sync::Arc<std::sync::Mutex<Intercepted>>,
    pending: std::cell::Cell<usize>,
    /// The source attribute value of each loaded image.
    raw: RefCell<HashMap<NodeId, String>>,
    /// The GL link (`cargo xtask webgl-cts`); WebGL is unavailable without.
    webgl: RefCell<Option<GlLink>>,
    /// Capture requests (`getUserMedia()`, `enumerateDevices()`): fake
    /// devices, granted as with `--use-fake-ui-for-media-stream`.
    capture: RefCell<Vec<(u64, rustomium_bindings::browser::BrowserRequest)>>,
    /// Granted sources and the senders that encode them (no media
    /// process here): source → capture session.
    media: Arc<rustomium_media::capture::InProcessMedia>,
    /// Media jobs (recordings), run in process on `media`.
    jobs: Arc<WptJobs>,
    sessions: RefCell<Vec<(u64, u64)>>,
    /// The page's own connection to the network service, locked to its
    /// site like a renderer's: its peer connections, senders and players
    /// (remote tracks are only given to the same site).
    site_net: std::cell::OnceCell<Option<rustomium_net::NetClient>>,
    /// Media elements playing remote WebRTC tracks (and screen captures).
    players: crate::wpt_media::Players,
    /// The rings of screen-capture sources (`getDisplayMedia()`), which
    /// media elements (and so `MediaStreamTrackProcessor`) play: source →
    /// (ring, layout).
    display_rings: RefCell<
        HashMap<
            u64,
            (
                rustomium_ipc::os::SharedMemory,
                rustomium_media::capture::SourceRing,
            ),
        >,
    >,
    /// `test_driver` input devices (see `crate::wpt_input`).
    pub(crate) input: RefCell<crate::wpt_input::InputState>,
    /// Permission states set by `test_driver.set_permission()`: name →
    /// state (one origin per test).
    permissions: RefCell<HashMap<String, rustomium_bindings::browser::PermissionState>>,
    /// WebAuthn's virtual authenticators (`test_driver`).
    webauthn: RefCell<rustomium_features::webauthn::VirtualAuthenticators>,
    /// The clipboard of the run (`navigator.clipboard`, copy events), and
    /// read requests to answer.
    clipboard: RefCell<rustomium_bindings::editing::ClipboardData>,
    clipboard_reads: RefCell<Vec<u64>>,
}

impl Drop for WptView {
    fn drop(&mut self) {
        for (source, session) in self.sessions.borrow_mut().drain(..) {
            self.media.remove_source(source);
            capture_broker().close(session);
        }
    }
}

/// The in-process network service of WPT runs (WebRTC).
fn wpt_net() -> Option<&'static rustomium_net::NetClient> {
    static NET: std::sync::OnceLock<Option<rustomium_net::NetClient>> = std::sync::OnceLock::new();
    NET.get_or_init(|| {
        rustomium_net::NetClient::launch_in_process(rustomium_net::NetConfig::default()).ok()
    })
    .as_ref()
}

/// The fake capture devices of WPT runs (a capture process on a thread).
fn capture_broker() -> &'static rustomium_media::capture::broker::CaptureBroker {
    use rustomium_ipc::ProcessLauncher;
    static B: std::sync::OnceLock<rustomium_media::capture::broker::CaptureBroker> =
        std::sync::OnceLock::new();
    B.get_or_init(|| {
        rustomium_media::capture::broker::CaptureBroker::new(
            std::sync::Arc::new(|| {
                rustomium_ipc::ThreadLauncher::default().launch(
                    rustomium_ipc::ProcessKind::Utility,
                    rustomium_media::capture::capture_process_main,
                )
            }),
            true,
        )
    })
}

impl WptView {
    pub(crate) fn new(root: &Path, url: &str) -> WptView {
        let mut fonts = FontContext::bundled_only();
        let ahem = ahem(root);
        if !ahem.is_empty() {
            let _ = fonts.register_font(ahem);
        }
        let fonts = Rc::new(RefCell::new(fonts));
        let media = Arc::new(rustomium_media::capture::InProcessMedia::default());
        WptView {
            root: root.to_path_buf(),
            url: url.to_owned(),
            layout: rustomium_renderer::LayoutHost::new(fonts.clone(), VIEWPORT.0, VIEWPORT.1),
            sheets: RefCell::default(),
            env: RefCell::default(),
            frame_docs: RefCell::default(),
            fonts,
            images: RefCell::default(),
            css_images: RefCell::default(),
            sheet_blocks: std::cell::Cell::new(false),
            seen: RefCell::default(),
            net: RefCell::default(),
            held: RefCell::default(),
            raw: RefCell::default(),
            intercepted: std::sync::Arc::default(),
            pending: std::cell::Cell::new(0),
            webgl: RefCell::default(),
            capture: RefCell::default(),
            media: media.clone(),
            jobs: Arc::new(WptJobs::new(media)),
            sessions: RefCell::default(),
            site_net: std::cell::OnceCell::new(),
            players: crate::wpt_media::Players::default(),
            display_rings: RefCell::default(),
            input: RefCell::default(),
            permissions: RefCell::default(),
            webauthn: RefCell::default(),
            clipboard: RefCell::default(),
            clipboard_reads: RefCell::default(),
        }
    }

    /// The run's clipboard.
    pub(crate) fn clipboard_contents(&self) -> rustomium_bindings::editing::ClipboardData {
        self.clipboard.borrow().clone()
    }

    /// Answers `navigator.clipboard` reads: returns whether any was.
    fn pump_clipboard(&self, page: &mut Page) -> bool {
        let reads = std::mem::take(&mut *self.clipboard_reads.borrow_mut());
        for &id in &reads {
            let data = self.clipboard.borrow().clone();
            page.deliver_clipboard(id, Some(data));
        }
        !reads.is_empty()
    }

    /// `test_driver.set_permission()`: `state` is `granted`, `denied` or
    /// `prompt`.
    pub(crate) fn set_permission(&self, name: &str, state: &str) {
        use rustomium_bindings::browser::PermissionState;
        let state = match state {
            "granted" => PermissionState::Granted,
            "denied" => PermissionState::Denied,
            _ => PermissionState::Prompt,
        };
        self.permissions.borrow_mut().insert(name.to_owned(), state);
    }

    /// A WebAuthn ceremony on the virtual authenticators (none: not
    /// allowed, as when the user cancels).
    fn webauthn_ceremony(
        &self,
        op: &str,
        caller: rustomium_features::webauthn::Caller,
        options: &str,
    ) -> Result<String, (String, String)> {
        use rustomium_features::webauthn::{self as wa, Ceremony};
        let mut v = self.webauthn.borrow_mut();
        if op == "uvpaa" {
            return Ok(v.user_verifying_platform().to_string());
        }
        if op == "signal" {
            let s = wa::Signal::parse(options).map_err(|_| wa::not_allowed())?;
            return v.signal(&caller, &s).map(|()| "null".to_owned());
        }
        let ceremony = wa::parse(op, options).map_err(|_| wa::not_allowed())?;
        match ceremony {
            Ceremony::Create(o) => v.create(&caller, &o)?.to_page_json(o.cred_props),
            Ceremony::Get(o) => Ok(v.get(&caller, &o)?.to_page_json()),
        }
    }

    /// `test_driver`'s WebAuthn commands (`add_virtual_authenticator()`,
    /// ...): the command's result.
    pub(crate) fn webauthn_command(
        &self,
        step: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        use serde_json::Value;
        let mut v = self.webauthn.borrow_mut();
        let id = step["authenticator"].as_str().unwrap_or("");
        match step["command"].as_str().unwrap_or("") {
            "add" => v.add(&step["config"]).map(Value::String),
            "remove" => {
                if v.remove(id) {
                    Ok(Value::Null)
                } else {
                    Err(format!("no virtual authenticator {id:?}"))
                }
            }
            "add_credential" => v
                .add_credential(id, &step["credential"])
                .map(|()| Value::Null),
            "get_credentials" => v.credentials(id),
            "remove_credential" => v
                .remove_credential(id, step["credential"].as_str().unwrap_or(""))
                .map(|()| Value::Null),
            "remove_all_credentials" => v.remove_all_credentials(id).map(|()| Value::Null),
            "set_user_verified" => v
                .set_user_verified(id, step["verified"].as_bool().unwrap_or(false))
                .map(|()| Value::Null),
            other => Err(format!("unknown WebAuthn command {other:?}")),
        }
    }

    /// Whether capture of the `camera`, `microphone` or `display-capture` is allowed: unless
    /// `test_driver` denied it, requests are granted (fake UI).
    fn capture_allowed(&self, name: &str) -> bool {
        self.permissions.borrow().get(name)
            != Some(&rustomium_bindings::browser::PermissionState::Denied)
    }

    /// The page's site lock (as the browser locks its renderer).
    fn site_lock(&self) -> rustomium_net::SiteLock {
        rustomium_url::Url::parse(&self.url).map_or(rustomium_net::SiteLock::Opaque, |u| {
            rustomium_net::SiteLock::for_url(&u)
        })
    }

    /// The page's site-locked connection to the in-process network
    /// service.
    fn site_net(&self) -> Option<&rustomium_net::NetClient> {
        self.site_net
            .get_or_init(|| {
                let net = wpt_net()?;
                net.connect(self.site_lock()).ok().map(|(_, c)| c)
            })
            .as_ref()
    }

    /// Answers capture requests (fake devices, auto-granted): returns
    /// whether any was answered.
    fn pump_capture(&self, page: &mut Page) -> bool {
        use rustomium_bindings::browser::{BrowserReply, BrowserRequest};
        use rustomium_media::capture::request::{open_tracks, page_devices};
        let requests = std::mem::take(&mut *self.capture.borrow_mut());
        let any = !requests.is_empty();
        const SALT: &[u8] = b"wpt";
        for (id, r) in requests {
            let reply = match r {
                // Screen capture: the fake picker selects the surface the
                // page prefers (as Chrome's `--use-fake-ui-for-media-stream`
                // auto-selects one) and the fake camera stands in for it.
                BrowserRequest::Media { request, .. } if request.is_display() => {
                    use rustomium_media::capture::display::{fake_choice, open_fake_display};
                    let reply = if self.capture_allowed("display-capture") {
                        let surface = fake_choice(&request.display.clone().unwrap_or_default());
                        open_fake_display(
                            capture_broker(),
                            &request,
                            surface,
                            std::time::Duration::from_secs(5),
                        )
                        .map(|opened| {
                            opened
                                .into_iter()
                                .map(|t| {
                                    self.sessions
                                        .borrow_mut()
                                        .push((t.track.source, t.session.session));
                                    self.display_rings.borrow_mut().insert(
                                        t.track.source,
                                        (t.session.ring.clone(), t.session.layout),
                                    );
                                    self.media.add_source(
                                        t.track.source,
                                        t.session.ring,
                                        t.session.layout,
                                    );
                                    t.track
                                })
                                .collect()
                        })
                    } else {
                        Err(rustomium_media::capture::request::CaptureError::denied())
                    };
                    BrowserReply::Media(reply)
                }
                // Denied by `test_driver.set_permission()`.
                BrowserRequest::Media { request, .. }
                    if (request.audio.is_some() && !self.capture_allowed("microphone"))
                        || (request.video.is_some() && !self.capture_allowed("camera")) =>
                {
                    BrowserReply::Media(Err(rustomium_media::capture::request::CaptureError::new(
                        "NotAllowedError",
                        "Permission denied",
                    )))
                }
                BrowserRequest::Media { origin, request } => {
                    let b = capture_broker();
                    BrowserReply::Media(
                        open_tracks(
                            b,
                            &request,
                            SALT,
                            &origin,
                            std::time::Duration::from_secs(5),
                        )
                        .map(|opened| {
                            opened
                                .into_iter()
                                .map(|t| {
                                    self.sessions
                                        .borrow_mut()
                                        .push((t.track.source, t.session.session));
                                    self.media.add_source(
                                        t.track.source,
                                        t.session.ring,
                                        t.session.layout,
                                    );
                                    t.track
                                })
                                .collect()
                        }),
                    )
                }
                BrowserRequest::Devices { origin } => {
                    let list = capture_broker().devices(std::time::Duration::from_secs(5));
                    let mut out = page_devices(
                        &list,
                        SALT,
                        &origin,
                        self.capture_allowed("microphone"),
                        self.capture_allowed("camera"),
                    );
                    out.push(rustomium_media::capture::request::PageDevice {
                        kind: "audiooutput".into(),
                        device_id: "default".into(),
                        group_id: rustomium_media::capture::device_id_for(
                            SALT,
                            &origin,
                            "group:output",
                        ),
                        label: "Default".into(),
                    });
                    BrowserReply::Devices(out)
                }
                // No share sheet here: the share is canceled (answered
                // later, as by a browser, so the share stays pending for
                // the rest of the task).
                BrowserRequest::Share { .. } => BrowserReply::Shared(false),
                // There is no cursor to hold: locks are granted.
                BrowserRequest::PointerLock { lock, .. } => BrowserReply::PointerLock(lock),
                // No window to resize: fullscreen is granted at once.
                BrowserRequest::Fullscreen { enter } => BrowserReply::Fullscreen(enter),
                BrowserRequest::WebAuthn {
                    op,
                    origin,
                    top_origin,
                    cross_origin,
                    options,
                } => BrowserReply::WebAuthn(self.webauthn_ceremony(
                    &op,
                    rustomium_features::webauthn::Caller {
                        origin,
                        top_origin,
                        cross_origin,
                    },
                    &options,
                )),
                _ => continue,
            };
            page.deliver_browser_reply(id, reply);
        }
        any
    }

    /// Gives pages WebGL through `transport`.
    pub(crate) fn set_webgl(&self, transport: Option<Rc<dyn rustomium_webgl::context::Transport>>) {
        *self.webgl.borrow_mut() = transport.map(GlLink);
    }

    /// Registers the faces of the `@font-face` rules of a page's inline
    /// style sheets (the `url()` sources served from the checkout). Only
    /// canvas text sees them: `document.fonts` is not told (CSS Font
    /// Loading tests keep running against the script-visible state alone).
    pub(crate) fn preload_font_faces(&self, html: &str) {
        let lower = html.to_ascii_lowercase();
        let mut at = 0;
        while let Some(i) = lower[at..].find("@font-face") {
            let start = at + i;
            let Some(open) = lower[start..].find('{').map(|o| start + o) else {
                break;
            };
            let Some(close) = lower[open..].find('}').map(|c| open + c) else {
                break;
            };
            at = close;
            let block = &html[open + 1..close];
            let mut family = None;
            let mut src = None;
            for decl in block.split(';') {
                let Some((k, v)) = decl.split_once(':') else {
                    continue;
                };
                match k.trim().to_ascii_lowercase().as_str() {
                    "font-family" => {
                        family = Some(v.trim().trim_matches(['"', '\'']).to_owned());
                    }
                    "src" => {
                        let v = v.trim();
                        if let Some(u) = v.find("url(") {
                            let rest = &v[u + 4..];
                            let end = rest.find(')').unwrap_or(rest.len());
                            src = Some(rest[..end].trim().trim_matches(['"', '\'']).to_owned());
                        }
                    }
                    _ => {}
                }
            }
            let (Some(family), Some(src)) = (family, src) else {
                continue;
            };
            let Some(url) = join(&self.url, &src) else {
                continue;
            };
            if let Some(s) = serve(&self.root, &url).filter(|s| s.status == 200) {
                let _ = self
                    .fonts
                    .borrow_mut()
                    .register_web_font(&s.body, &WebFontFace::new(family));
            }
        }
    }

    /// Delivers network responses and image `load` / `error` events.
    /// Returns whether anything was delivered.
    pub(crate) fn pump(&self, page: &mut Page) -> bool {
        let captured = self.pump_capture(page) | self.pump_clipboard(page);
        let news = self.players.existing(|p| p.take()).unwrap_or_default();
        let captured = crate::wpt_media::deliver(page, news) | captured;
        let requests = std::mem::take(&mut *self.net.borrow_mut());
        let mut any = captured || !requests.is_empty();
        let agent = page.agent().clone();
        let registry = rustomium_bindings::workers::service::ServiceWorkers::of(&agent.cluster());
        let inbox = agent.inbox.id();
        for (id, request) in requests {
            // Requests of a controlled page go through its service worker
            // first (as the renderer routes them), falling back to the
            // network when it does not respond.
            let http = request.url.starts_with("http://") || request.url.starts_with("https://");
            let nested = !request.client.is_empty() && request.client != self.url;
            let (version, client) = if !http {
                (None, String::new())
            } else if nested {
                // A nested document: its own client (or, before it became
                // one, the registration of its URL) decides.
                match registry.client_of_agent_url(inbox, &request.client) {
                    Some((id, controller)) => (controller, id),
                    None => (
                        registry.controller_for_navigation(&request.client),
                        String::new(),
                    ),
                }
            } else {
                (
                    registry.controller_of_agent(inbox),
                    registry.client_id_of_agent(inbox).unwrap_or_default(),
                )
            };
            if let Some(version) = version {
                let done = self.intercepted.clone();
                let notify = agent.inbox.clone();
                let fallback = request.clone();
                self.pending.set(self.pending.get() + 1);
                registry.dispatch_fetch(
                    version,
                    request,
                    client,
                    false,
                    Box::new(move |r| {
                        lock(&done).push((id, fallback, r));
                        notify.notify();
                    }),
                );
                continue;
            }
            if let Some((wait, poll)) = crate::wpt_py::wait_of(&request) {
                let now = page.time();
                let step = if poll {
                    crate::wpt_py::POLL.min(wait)
                } else {
                    wait
                };
                let mut held = self.held.borrow_mut();
                held.push((now + step, now + wait, id, request));
                continue;
            }
            let r = as_result(respond(&self.root, self.client_url(&request), &request));
            page.net_response(id, r);
        }
        for (id, request) in self.release_held(page.time()) {
            any = true;
            let r = as_result(respond(&self.root, self.client_url(&request), &request));
            page.net_response(id, r);
        }
        let answered = std::mem::take(&mut *lock(&self.intercepted));
        any |= !answered.is_empty();
        for (id, request, r) in answered {
            self.pending.set(self.pending.get().saturating_sub(1));
            let r = match r {
                Some(Ok(r))
                    if rustomium_bindings::csp::answer_refused(
                        request.csp.as_deref(),
                        &request.url,
                        &r,
                    ) =>
                {
                    Err("blocked by the Content Security Policy".into())
                }
                Some(r) => r,
                None => as_result(respond(&self.root, self.client_url(&request), &request)),
            };
            page.net_response(id, r);
        }
        // Style sheets whose last byte arrived.
        let arrived = {
            let mut sheets = self.sheets.borrow_mut();
            let now = std::time::Instant::now();
            let arrived = sheets.late.values().any(|(due, _)| *due <= now);
            if arrived {
                sheets.version = None;
            }
            arrived
        };
        if arrived {
            page.with_dom(|dom, document| {
                self.sync(dom, document);
                let mut sheets = self.sheets.borrow_mut();
                let now = std::time::Instant::now();
                sheets
                    .late
                    .retain(|n, (due, _)| *due > now && dom.contains(*n));
            });
        }
        let mut events = self.load_images(page);
        events.append(&mut self.sheets.borrow_mut().events);
        any |= !events.is_empty();
        let events: Vec<(NodeId, &str)> = page.with_dom(|dom, _| {
            events
                .into_iter()
                .filter(|&(node, _)| dom.contains(node))
                .collect()
        });
        // The images are no longer loading for the collector
        // (`image_loading`) once `load_images` recorded their state: the
        // later ones stay pinned while the listeners of the earlier ones
        // run (a collection there would drop the wrapper, and with it the
        // listeners, of a `new Image()` nothing else refers to).
        page.dispatch_simple_events(&events, false);
        any
    }

    /// The held requests that get their answer now.
    fn release_held(&self, now: f64) -> Vec<(u64, NetRequest)> {
        let mut due = Vec::new();
        self.held
            .borrow_mut()
            .retain_mut(|(next, last, id, request)| {
                if *next > now {
                    return true;
                }
                if now < *last && !crate::wpt_py::ready(request) {
                    *next = (now + crate::wpt_py::POLL).min(*last);
                    return true;
                }
                due.push((*id, std::mem::take(request)));
                false
            });
        due
    }

    /// When a held request is looked at next (page clock).
    pub(crate) fn next_held(&self) -> Option<f64> {
        let held = self.held.borrow();
        held.iter().map(|(next, ..)| *next).reduce(f64::min)
    }

    /// Lets layout queries see the page's frame documents.
    pub(crate) fn set_env(&self, env: &Rc<rustomium_bindings::Env>) {
        *self.env.borrow_mut() = Rc::downgrade(env);
    }

    /// Advances the document's animations to the page's time and
    /// dispatches their events (as the renderer does each frame).
    pub(crate) fn tick_animations(&self, page: &mut Page) {
        let now = page.time();
        let events = page.with_dom(|dom, document| {
            self.sync(dom, document);
            self.layout.tick_animations(dom, document, now)
        });
        for (target, pseudo, ty, name, elapsed) in events {
            use rustomium_script::InitValue;
            page.call_hook(
                "animationEvent",
                &[
                    InitValue::Str(ty.to_owned()),
                    InitValue::Node(Some(target)),
                    InitValue::Str(name),
                    InitValue::Number(elapsed),
                    InitValue::Str(pseudo.to_owned()),
                ],
            );
        }
    }

    /// The style and layout of the page (input state for `:hover`).
    pub(crate) fn layout_host(&self) -> &rustomium_renderer::LayoutHost {
        &self.layout
    }

    /// When the document's animations need their next frame (page clock).
    pub(crate) fn animation_deadline(&self) -> Option<f64> {
        self.layout.animation_deadline()
    }

    /// Whether requests are waiting for a service worker's answer (the
    /// clock stops for it).
    pub(crate) fn waiting_for_worker(&self) -> bool {
        self.pending.get() > 0
    }

    /// Whether a style sheet that blocks rendering is still loading: no
    /// animation frame runs.
    pub(crate) fn render_blocked(&self) -> bool {
        let sheets = self.sheets.borrow();
        sheets.blocking.iter().any(|n| sheets.late.contains_key(n))
    }

    /// Whether requests are waiting for a service worker's answer, or
    /// WebRTC work or remote media players are in flight.
    pub(crate) fn waiting(&self) -> bool {
        self.pending.get() > 0
            || !self.sheets.borrow().late.is_empty()
            || rtc_busy()
            || self.players.existing(|p| p.busy()).unwrap_or(false)
    }

    /// Loads the images of `<img>` elements whose source changed (HTML
    /// "update the image data", synchronously) and returns the events to
    /// fire. Elements that lost their source become unavailable.
    fn load_images(&self, page: &Page) -> Vec<(NodeId, &'static str)> {
        type Wanted = (NodeId, NodeId, Option<(String, String)>, Option<String>);
        let wanted: Vec<Wanted> = page.with_dom(|dom, document| {
            // The page's documents, with their base URLs so far.
            let mut bases: HashMap<NodeId, (String, bool)> = HashMap::new();
            bases.insert(document, (self.url.clone(), false));
            if let Ok(windows) = page.env().windows.try_borrow() {
                let frames = windows.iter().filter(|w| w.frame.is_some());
                for d in frames.filter_map(|w| w.document.get()) {
                    let url = dom.document_data(d).and_then(|d| {
                        let url = d.url.as_deref().filter(|u| !u.starts_with("about:"));
                        url.or(d.fallback_base_url.as_deref())
                    });
                    let url = url.unwrap_or(&self.url).to_owned();
                    bases.insert(d, (url, false));
                }
            }
            let mut out = Vec::new();
            for n in dom.all_nodes() {
                let Some(e) = dom.element(n) else { continue };
                if e.namespace != Some(Namespace::Html) {
                    continue;
                }
                let document = dom.node_document(n);
                match &*e.local_name {
                    "base" if dom.is_connected(n) => {
                        if let Some((base, set)) = bases.get_mut(&document)
                            && !*set
                            && let Some(h) = e.attribute("href")
                            && let Some(u) = join(base, h)
                        {
                            (*base, *set) = (u, true);
                        }
                    }
                    "img" if bases.contains_key(&document) => {
                        let src = e
                            .attribute("src")
                            .map(str::to_owned)
                            .or_else(|| first_srcset(e.attribute("srcset")?));
                        let cors = e.attribute("crossorigin").map(str::to_owned);
                        out.push((document, n, src, cors));
                    }
                    _ => {}
                }
            }
            out.into_iter()
                .map(|(document, n, src, cors)| {
                    let src = src
                        .filter(|s| !s.trim().is_empty())
                        .and_then(|s| Some((join(&bases.get(&document)?.0, s.trim())?, s)));
                    (document, n, src, cors)
                })
                .collect()
        });
        let mut events = Vec::new();
        for (document, node, src, cors) in wanted {
            let Some((url, raw)) = src else {
                self.seen.borrow_mut().remove(&node);
                if self.images.borrow_mut().remove(&node).is_some() {
                    self.layout.set_broken_image(node);
                }
                self.raw.borrow_mut().remove(&node);
                continue;
            };
            let key = (url.clone(), cors.clone());
            if self.seen.borrow().get(&node) == Some(&key) {
                self.raw.borrow_mut().insert(node, raw);
                continue;
            }
            self.seen.borrow_mut().insert(node, key);
            self.raw.borrow_mut().insert(node, raw);
            let state = self.load_image(document, Some(node), &url, cors.as_deref());
            let ty = match &state {
                ImageState::Loaded(image, w, h, _) => {
                    self.layout
                        .set_image(node, image.clone(), *w as f32, *h as f32, None);
                    "load"
                }
                ImageState::NoPixels => "load",
                ImageState::Broken => {
                    self.layout.set_broken_image(node);
                    "error"
                }
            };
            self.images.borrow_mut().insert(node, state);
            events.push((node, ty));
        }
        events
    }

    /// Gives the layout engine the stylesheets of `<link rel=stylesheet>`
    /// elements (with their `@import`s) and the `@import`s of `<style>`
    /// elements, and registers their `@font-face` faces, when the DOM
    /// changed since the last query (as the renderer's loader would have
    /// by the time a script runs: the checkout answers at once).
    fn sync(&self, dom: &Dom, document: NodeId) {
        // `:focus` and `:focus-visible` follow the page's focus (as the
        // renderer's `forms_sync_focus`).
        if let Some(env) = self.env.borrow().upgrade()
            && let Ok(state) = env.state.try_borrow()
        {
            let focused = state
                .focused
                .filter(|&f| dom.contains(f) && dom.is_connected(f));
            let visible = focused.is_some_and(|f| {
                self.input.borrow().focus_visible()
                    || rustomium_forms::types::is_text_control(dom, f)
                    || rustomium_forms::types::is_html(dom, f, "select")
            });
            self.layout.set_focus(focused, visible);
        }
        // Frame documents get engines of their own (as the renderer's
        // `Document::sync_frames`).
        if let Some(env) = self.env.borrow().upgrade()
            && let Ok(windows) = env.windows.try_borrow()
        {
            let frames: Vec<(NodeId, NodeId)> = windows
                .iter()
                .filter_map(|w| Some((w.frame?, w.document.get()?)))
                .filter(|&(_, d)| dom.contains(d))
                .collect();
            self.layout.set_frames(frames.clone());
            *self.frame_docs.borrow_mut() = frames.into_iter().map(|(_, d)| d).collect();
        }
        let mut sheets = self.sheets.borrow_mut();
        if sheets.version == Some(dom.version()) {
            return;
        }
        sheets.version = Some(dom.version());
        let mut faces = Vec::new();
        let docs: Vec<NodeId> = std::iter::once(document)
            .chain(self.frame_docs.borrow().iter().copied())
            .collect();
        for doc in docs {
            let url = dom
                .document_data(doc)
                .and_then(|d| d.url.as_deref().or(d.fallback_base_url.as_deref()))
                .filter(|_| doc != document)
                .unwrap_or(&self.url)
                .to_owned();
            let mut of_document = Vec::new();
            self.sync_document(dom, doc, &url, &mut sheets, &mut of_document);
            faces.push((doc, of_document));
        }
        drop(sheets);
        for (doc, faces) in faces {
            self.register_faces(doc, &faces);
        }
    }

    /// [`WptView::sync`] for one document whose URL is `url`.
    fn sync_document(
        &self,
        dom: &Dom,
        document: NodeId,
        url: &str,
        sheets: &mut Sheets,
        faces: &mut Vec<Face>,
    ) {
        let mut base = url.to_owned();
        let mut base_set = false;
        for n in dom.descendants(document) {
            let Some(e) = dom.element(n) else { continue };
            let html = e.namespace == Some(Namespace::Html);
            if !html && e.namespace != Some(Namespace::Svg) {
                continue;
            }
            match &*e.local_name {
                "base" if html && !base_set => {
                    if let Some(u) = e.attribute("href").and_then(|h| join(url, h.trim())) {
                        base_set = true;
                        base = u;
                    }
                }
                "link" if html => {
                    let href = e.attribute("href").map(str::trim).unwrap_or("");
                    let wanted = (dom.link_wants_sheet(n) && !href.is_empty())
                        .then(|| join(&base, href))
                        .flatten();
                    let Some(wanted) = wanted else {
                        sheets.late.remove(&n);
                        if sheets.links.remove(&n).is_some() {
                            self.layout.remove_external_stylesheet(n);
                        }
                        continue;
                    };
                    if sheets.links.get(&n) == Some(&wanted) {
                        continue;
                    }
                    let blocking = e.attribute("blocking").is_some_and(|b| {
                        b.split_ascii_whitespace()
                            .any(|t| t.eq_ignore_ascii_case("render"))
                    });
                    if !blocking {
                        sheets.blocking.remove(&n);
                    }
                    match sheets.late.get(&n) {
                        Some((due, url)) if *url == wanted => {
                            if std::time::Instant::now() < *due {
                                continue;
                            }
                            sheets.late.remove(&n);
                        }
                        _ => {
                            let delay = trickle_delay(&wanted);
                            if !delay.is_zero() {
                                let due = std::time::Instant::now() + delay;
                                sheets.late.insert(n, (due, wanted));
                                // (Not from the body: rendering has begun.)
                                let body = |a: NodeId| dom.is_html_element(a, "body");
                                if blocking && !dom.ancestors(n).any(body) {
                                    sheets.blocking.insert(n);
                                }
                                continue;
                            }
                        }
                    }
                    sheets.links.insert(n, wanted.clone());
                    let sheet = self
                        .link_sheet_text(dom, document, n, &wanted)
                        .and_then(|text| self.load_sheet(document, &wanted, Ok(&text), 0, faces));
                    let event = if sheet.is_some() { "load" } else { "error" };
                    sheets.events.push((n, event));
                    match sheet {
                        Some(sheet) => self.layout.set_external_stylesheet(n, Arc::new(sheet)),
                        None => self.layout.remove_external_stylesheet(n),
                    }
                }
                "style" => {
                    if let Some(t) = e.attribute_ns(None, "type")
                        && !t.is_empty()
                        && !t.eq_ignore_ascii_case("text/css")
                    {
                        continue;
                    }
                    // The text the stylist reads for the element.
                    let text: String = dom
                        .children(n)
                        .filter_map(|c| {
                            dom.character_data(c)
                                .filter(|_| matches!(dom.data(c), NodeData::Text(_)))
                        })
                        .collect();
                    if sheets.styles.contains(&text) {
                        continue;
                    }
                    let lower = text.to_ascii_lowercase();
                    if !lower.contains("@import") && !lower.contains("@font-face") {
                        continue;
                    }
                    sheets.styles.insert(text.clone());
                    let media = e.attribute("media").unwrap_or("").trim();
                    let blocks = matches!(media, "" | "all" | "screen");
                    let env = self.env.borrow().upgrade();
                    self.sheet_blocks.set(
                        blocks
                            && env.is_some_and(|env| {
                                loadtiming::sheet_blocks_rendering(&env, dom, n)
                            }),
                    );
                    if let Some(sheet) = self.load_sheet(document, &base, Ok(&text), 0, faces) {
                        self.layout.set_style_element_sheet(&text, Arc::new(sheet));
                    }
                }
                _ => {}
            }
        }
    }

    /// The style sheet at `url` for `link`, an element of `document`, or
    /// `None` if a policy blocks it or it fails to load.
    fn link_sheet_text(
        &self,
        dom: &Dom,
        document: NodeId,
        link: NodeId,
        url: &str,
    ) -> Option<String> {
        use rustomium_script::CorsSetting;
        let cors = CorsSetting::from_attribute(dom.get_attribute(link, "crossorigin"));
        let integrity = dom.get_attribute(link, "integrity").unwrap_or_default();
        // (A layout query may come while the state is in use.)
        let env = self.env.borrow().upgrade()?;
        if env.state.try_borrow_mut().is_ok()
            && rustomium_bindings::integrity::blocks(
                &env,
                Some(document),
                rustomium_bindings::integrity::Destination::Style,
                url,
                cors != CorsSetting::NoCors,
                integrity,
            )
        {
            return None;
        }
        let origin = rustomium_bindings::frames::document_origin(&env, document);
        let mut url = url.to_owned();
        let effective = Effective::StyleSrcElem;
        let guard = self.check_policy(document, Some(link), effective, integrity, &mut url)?;
        let url = &*url;
        let served = subresource(
            &self.root,
            &origin,
            url,
            cors,
            integrity,
            guard.as_deref(),
            "text/css,*/*;q=0.1",
        );
        let shared = served.is_some() && cors != CorsSetting::NoCors;
        let media = dom.get_attribute(link, "media").unwrap_or("").trim();
        let blocks = matches!(media.to_ascii_lowercase().as_str(), "" | "all" | "screen");
        let blocks = blocks && loadtiming::sheet_blocks_rendering(&env, dom, link);
        self.sheet_blocks.set(blocks);
        self.timed_as(document, "link", true, blocks, shared);
        Some(sheet_text(&served?))
    }

    /// The Content Security Policy's checks of a request `document` makes
    /// (see the renderer's `Document::check_policy`): `None` if it is
    /// blocked, else what its redirects are checked against.
    #[allow(clippy::option_option)]
    fn check_policy(
        &self,
        document: NodeId,
        element: Option<NodeId>,
        effective: Effective,
        integrity: &str,
        url: &mut String,
    ) -> Option<Option<Box<csp::Guard>>> {
        let Some(env) = self.env.borrow().upgrade() else {
            return Some(None);
        };
        if env.state.try_borrow_mut().is_err() || !csp::settle(&env) {
            return Some(None);
        }
        let owner = Some(document);
        if let Some(u) = csp::upgraded(&env, owner, url) {
            *url = u;
        }
        let metadata = match element {
            Some(e) => csp::Metadata::of(&env, e, integrity, false),
            None => csp::Metadata::default(),
        };
        if csp::request(&env, owner, element, effective, &metadata, url) {
            return None;
        }
        Some(csp::guard(&env, owner, element, effective, &metadata))
    }

    /// What the server has at `url` for `document`, if its policy allows
    /// that.
    fn serve_allowed(&self, document: NodeId, effective: Effective, url: &str) -> Option<Served> {
        let mut url = url.to_owned();
        let guard = self.check_policy(document, None, effective, "", &mut url)?;
        let served = serve_page(&self.root, &self.url, &url, guard.as_deref());
        let sheet = matches!(effective, Effective::StyleSrcElem);
        let blocks = sheet && self.sheet_blocks.get();
        self.timed_as(document, "css", sheet, blocks, false);
        served.filter(|s| !s.refused)
    }

    /// The last request was one for `document`: its Resource Timing entry.
    fn timed(&self, document: NodeId, initiator: &'static str, shared: bool) {
        self.timed_as(document, initiator, false, false, shared);
    }

    fn timed_as(
        &self,
        document: NodeId,
        initiator: &'static str,
        sheet: bool,
        blocks: bool,
        shared: bool,
    ) {
        let timing = wpt_timing::take_shared(shared);
        // (A layout query may come while the state is in use.)
        if let Some(t) = timing
            && let Some(env) = self.env.borrow().upgrade()
            && env.state.try_borrow_mut().is_ok()
            && env.windows.try_borrow().is_ok()
            && let Some(realm) = loadtiming::realm_of(&env, Some(document))
        {
            if sheet {
                loadtiming::sheet_timed(&env, realm, &t);
            }
            loadtiming::queue_resource(&env, realm, initiator, blocks, *t, None);
        }
    }

    /// Registers `@font-face` faces found in the sheets of `document`.
    fn register_faces(&self, document: NodeId, faces: &[Face]) {
        if !faces.is_empty() {
            let mut fonts = self.fonts.borrow_mut();
            let fetch = |u: &rustomium_url::Url| {
                self.serve_allowed(document, Effective::FontSrc, &u.href())
                    .filter(|s| s.status == 200)
                    .map(|s| s.body)
            };
            for (face, base) in faces {
                crate::reftest::register_font_face(
                    &mut fonts,
                    face,
                    base,
                    &fetch,
                    ahem(&self.root),
                );
            }
            drop(fonts);
            self.layout.fonts_changed();
        }
    }

    /// The style sheet at `url`, imported with `modifiers`, or `None` if a
    /// policy blocks it or it fails to load.
    fn import_text(&self, document: NodeId, url: &str, modifiers: &UrlModifiers) -> Option<String> {
        use rustomium_script::CorsSetting;
        let integrity = modifiers.integrity.as_deref().unwrap_or_default();
        if integrity.is_empty() && modifiers.cross_origin.is_none() {
            let served = self
                .serve_allowed(document, Effective::StyleSrcElem, url)
                .filter(|s| (200..300).contains(&s.status))?;
            return Some(sheet_text(&served));
        }
        let cors = match modifiers.cross_origin {
            None => CorsSetting::NoCors,
            Some(false) => CorsSetting::Anonymous,
            Some(true) => CorsSetting::UseCredentials,
        };
        let env = self.env.borrow().upgrade()?;
        let origin = rustomium_bindings::frames::document_origin(&env, document);
        let mut url = url.to_owned();
        let effective = Effective::StyleSrcElem;
        let guard = self.check_policy(document, None, effective, integrity, &mut url)?;
        let served = subresource(
            &self.root,
            &origin,
            &url,
            cors,
            integrity,
            guard.as_deref(),
            "text/css,*/*;q=0.1",
        );
        let shared = served.is_some() && cors != CorsSetting::NoCors;
        self.timed_as(document, "css", true, self.sheet_blocks.get(), shared);
        Some(sheet_text(&served?))
    }

    /// Parses the stylesheet imported from `url` with some modifiers (or
    /// the text of a sheet with base `url`) and attaches its `@import`s; collects its `@font-face`
    /// rules with the URL their sources resolve against.
    fn load_sheet(
        &self,
        document: NodeId,
        url: &str,
        text: Result<&str, &UrlModifiers>,
        depth: u32,
        faces: &mut Vec<Face>,
    ) -> Option<rustomium_style::stylesheet::Stylesheet> {
        use rustomium_style::stylesheet::{Origin, Stylesheet};
        let owned;
        let text = match text {
            Ok(t) => t,
            Err(modifiers) => {
                owned = self.import_text(document, url, modifiers)?;
                &owned
            }
        };
        let base = rustomium_url::Url::parse(url).ok()?;
        let mut sheet = Stylesheet::parse(text, Origin::Author, Some(url));
        if depth < 8 {
            let imports: Vec<(usize, String, UrlModifiers)> = sheet
                .imports
                .iter()
                .enumerate()
                .filter(|(_, i)| i.supports && !i.source.url.trim().is_empty())
                .filter_map(|(index, i)| {
                    let url = base.join(i.source.url.trim()).ok()?.href();
                    Some((index, url, i.source.modifiers.clone()))
                })
                .collect();
            for (index, u, modifiers) in imports {
                if let Some(child) =
                    self.load_sheet(document, &u, Err(&modifiers), depth + 1, faces)
                {
                    sheet.set_import(index, Arc::new(child));
                }
            }
        }
        faces.extend(sheet.font_faces.iter().map(|f| (f.clone(), base.clone())));
        Some(sheet)
    }

    /// Loads the CSS images the last layouts used (see
    /// [`rustomium_renderer::LayoutHost::take_wanted_css_images`]). Returns
    /// whether any loaded.
    fn load_css_images(&self) -> bool {
        let mut any = false;
        let Some(page) = self.env.borrow().upgrade().and_then(|e| e.document.get()) else {
            return false;
        };
        for (document, u) in self.layout.take_wanted_css_images() {
            if !self.css_images.borrow_mut().insert(u.clone()) {
                continue;
            }
            let Some(url) = join(&self.url, &u) else {
                continue;
            };
            let document = document.unwrap_or(page);
            if let ImageState::Loaded(image, ..) = self.load_image(document, None, &url, None) {
                self.layout.set_css_image(u, image);
                any = true;
            }
        }
        any
    }

    fn load_image(
        &self,
        document: NodeId,
        element: Option<NodeId>,
        url: &str,
        cors: Option<&str>,
    ) -> ImageState {
        let mut url = url.to_owned();
        let checked = self.check_policy(document, element, Effective::ImgSrc, "", &mut url);
        let Some(guard) = checked else {
            return ImageState::Broken;
        };
        let url = &*url;
        let origin = match self.env.borrow().upgrade() {
            Some(env) => rustomium_bindings::frames::document_origin(&env, document),
            None => origin_of(&self.url).unwrap_or_default(),
        };
        let served = serve_page(&self.root, &self.url, url, guard.as_deref());
        let shared = cors.is_some_and(|mode| {
            let credentials = mode.eq_ignore_ascii_case("use-credentials");
            served
                .as_ref()
                .is_some_and(|s| cors_ok(s, &origin, credentials))
        });
        let env = self.env.borrow().upgrade();
        let initiator = match (env, element) {
            (Some(env), Some(e)) => loadtiming::initiator_of(&env, e),
            _ => "css",
        };
        self.timed(document, initiator, shared);
        let Some(served) = served.filter(|s| (200..300).contains(&s.status)) else {
            return ImageState::Broken;
        };
        let same_origin = url.starts_with("data:")
            || (origin_of(url).as_deref() == Some(&*origin)
                && origin_of(&served.url).as_deref() == Some(&*origin));
        let clean = match cors {
            _ if same_origin => true,
            // A CORS request: the image loads only if the check passes.
            Some(mode) => {
                let creds = mode.eq_ignore_ascii_case("use-credentials");
                if !cors_ok(&served, &origin, creds) {
                    return ImageState::Broken;
                }
                true
            }
            None => false,
        };
        match rustomium_renderer::image_decode::decode_image(&served.body) {
            Ok((image, _)) => {
                let (w, h) = (f64::from(image.width()), f64::from(image.height()));
                ImageState::Loaded(image, w, h, clean)
            }
            Err(_) if rustomium_renderer::svg::sniff(&served.body) => ImageState::NoPixels,
            Err(_) => ImageState::Broken,
        }
    }
}

fn first_srcset(srcset: &str) -> Option<String> {
    srcset
        .split(',')
        .next()
        .and_then(|c| c.split_whitespace().next())
        .map(str::to_owned)
}

fn join(base: &str, rel: &str) -> Option<String> {
    let b = rustomium_url::Url::parse(base).ok()?;
    Some(b.join(rel).ok()?.href())
}

impl WptView {
    /// The URL of the document that made `request` (a frame's own, else
    /// the test page's; `about:blank` and `about:srcdoc` frames inherit
    /// the page's origin): CORS checks are relative to its origin.
    fn client_url<'a>(&'a self, request: &'a NetRequest) -> &'a str {
        if request.client.is_empty() || request.client.starts_with("about:") {
            &self.url
        } else {
            &request.client
        }
    }
}

/// Media jobs in process (WPT has no media process): events go straight
/// to the jobs' sinks.
pub(crate) struct WptJobs {
    media: Arc<rustomium_media::capture::InProcessMedia>,
    sinks: Arc<std::sync::Mutex<HashMap<u64, rustomium_bindings::mediajobs::JobSink>>>,
    next: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for WptJobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WptJobs").finish_non_exhaustive()
    }
}

impl WptJobs {
    pub(crate) fn new(media: Arc<rustomium_media::capture::InProcessMedia>) -> Self {
        WptJobs {
            media,
            sinks: Arc::default(),
            next: std::sync::atomic::AtomicU64::new(1),
        }
    }

    fn sinks(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<u64, rustomium_bindings::mediajobs::JobSink>> {
        self.sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl rustomium_bindings::mediajobs::MediaJobs for WptJobs {
    fn start(&self, sink: rustomium_bindings::mediajobs::JobSink) -> Option<u64> {
        let job = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.sinks().insert(job, sink);
        Some(job)
    }

    fn command(&self, job: u64, cmd: rustomium_media::jobs::JobCommand) {
        if matches!(cmd, rustomium_media::jobs::JobCommand::Close) {
            self.sinks().remove(&job);
        }
        let sinks = Arc::downgrade(&self.sinks);
        let events: rustomium_media::jobs::JobEvents = Arc::new(move |job, event| {
            let Some(sinks) = sinks.upgrade() else { return };
            let sink = sinks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&job)
                .cloned();
            if let Some(sink) = sink {
                sink(event);
            }
        });
        self.media.job(job, cmd, &events);
    }
}

impl ViewHost for WptView {
    fn websocket_connect(
        &self,
        request: rustomium_bindings::websocket::SocketRequest,
        sink: rustomium_bindings::websocket::SocketSink,
    ) -> Result<Box<dyn rustomium_bindings::websocket::SocketHandle>, String> {
        crate::wpt_socket::connect(&request, sink)
    }
    /// User activation from the input test_driver performs (clicks,
    /// `bless()`, key presses).
    fn consume_user_activation(&self) -> bool {
        self.input.borrow_mut().transient_activation(true)
    }
    fn has_user_activation(&self) -> bool {
        self.input.borrow_mut().transient_activation(false)
    }
    fn has_sticky_activation(&self) -> bool {
        self.input.borrow().sticky_activation()
    }
    fn user_activations(&self) -> u64 {
        self.input.borrow().activations
    }
    /// WebRTC on a network service of this process (loopback tests connect
    /// two peer connections of the page over real UDP).
    fn rtc_open(
        &self,
        certificate: bool,
        sink: rustomium_bindings::webrtc::RtcSink,
    ) -> Result<Box<dyn rustomium_bindings::webrtc::RtcPort>, String> {
        let net = self.site_net().ok_or("no network service")?;
        #[derive(Debug)]
        struct Port(rustomium_net::RtcHandle, Arc<std::sync::atomic::AtomicBool>);
        impl rustomium_bindings::webrtc::RtcPort for Port {
            fn send(&self, command: rustomium_webrtc::transport::RtcCommand) {
                rtc_touch();
                if matches!(command, rustomium_webrtc::transport::RtcCommand::Close) {
                    rtc_peer_gone(&self.1);
                }
                self.0.send(command);
            }
            fn id(&self) -> Option<rustomium_webrtc::transport::RtcId> {
                Some(self.0.id())
            }
        }
        impl Drop for Port {
            fn drop(&mut self) {
                rtc_peer_gone(&self.1);
            }
        }
        rtc_touch();
        let live = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let port_live = live.clone();
        let sink: rustomium_bindings::webrtc::RtcSink = std::sync::Arc::new(move |e| {
            match &e {
                rustomium_webrtc::transport::RtcEvent::Ice(s) => {
                    use rustomium_webrtc::transport::IceState as S;
                    let now = matches!(s, S::Connected | S::Completed);
                    if now != live.swap(now, std::sync::atomic::Ordering::Relaxed) {
                        if now {
                            RTC_LIVE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        } else {
                            RTC_LIVE.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    if matches!(s, S::Disconnected | S::Failed) {
                        // The wait for a remote's silence is over.
                        RTC_SILENCE_UNTIL.store(0, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                rustomium_webrtc::transport::RtcEvent::Closed { .. }
                    if live.swap(false, std::sync::atomic::Ordering::Relaxed) =>
                {
                    RTC_LIVE.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                }
                _ => {}
            }
            // Media keeps flowing for as long as a call lasts: its reports
            // do not hold the virtual clock (only signalling does).
            if !matches!(
                e,
                rustomium_webrtc::transport::RtcEvent::Sources { .. }
                    | rustomium_webrtc::transport::RtcEvent::Flowing { .. }
                    | rustomium_webrtc::transport::RtcEvent::Stats { .. }
            ) {
                rtc_touch();
            }
            sink(e);
        });
        Ok(Box::new(Port(net.open_rtc(sink, certificate), port_live)))
    }

    fn webgl_transport(&self) -> Option<Rc<dyn rustomium_webgl::context::Transport>> {
        self.webgl.borrow().as_ref().map(|l| l.0.clone())
    }

    fn media_jobs(&self) -> Option<Arc<dyn rustomium_bindings::mediajobs::MediaJobs>> {
        let jobs: Arc<dyn rustomium_bindings::mediajobs::MediaJobs> = self.jobs.clone();
        Some(jobs)
    }

    /// A touch screen (as Chrome's touch emulation): `ontouch*` handlers
    /// exist, and test_driver touch input is dispatched.
    fn max_touch_points(&self) -> u32 {
        10
    }

    /// Copy events write the run's clipboard.
    fn write_clipboard(&self, text: &str, html: Option<&str>) -> bool {
        *self.clipboard.borrow_mut() = rustomium_bindings::editing::ClipboardData {
            text: Some(text.to_owned()),
            html: html.map(str::to_owned),
            png: None,
            custom: Vec::new(),
        };
        true
    }

    /// `navigator.clipboard.write()`: images are kept as PNG encoded from
    /// the decoded pixels (as the browser does).
    fn write_clipboard_items(&self, data: rustomium_bindings::editing::ClipboardWrite) -> bool {
        let png = data.image.and_then(|(width, height, data)| {
            rustomium_gfx::RgbaImage {
                width,
                height,
                data,
            }
            .to_png()
            .ok()
        });
        *self.clipboard.borrow_mut() = rustomium_bindings::editing::ClipboardData {
            text: data.text,
            html: data.html,
            png,
            custom: data.custom,
        };
        true
    }

    fn read_clipboard(&self, id: u64) -> bool {
        self.clipboard_reads.borrow_mut().push(id);
        true
    }

    /// WPT runs with the autoplay policy off (as browsers run it).
    fn autoplay_allowed(&self, _origin: &str) -> bool {
        true
    }

    /// Capture, pointer lock and fullscreen requests: granted, with fake
    /// devices (as WPT runs Chrome with
    /// `--use-fake-device-for-media-stream --use-fake-ui-for-media-stream`).
    fn browser_request(
        &self,
        id: u64,
        request: rustomium_bindings::browser::BrowserRequest,
    ) -> bool {
        use rustomium_bindings::browser::BrowserRequest;
        match request {
            BrowserRequest::Media { .. }
            | BrowserRequest::Devices { .. }
            | BrowserRequest::Share { .. }
            | BrowserRequest::PointerLock { .. }
            | BrowserRequest::Fullscreen { .. }
            | BrowserRequest::WebAuthn { .. } => {
                self.capture.borrow_mut().push((id, request));
                true
            }
            BrowserRequest::WebAuthnCancel | BrowserRequest::StorePassword { .. } => true,
            BrowserRequest::StopCapture { source } => {
                let mut s = self.sessions.borrow_mut();
                if let Some(i) = s.iter().position(|(x, _)| *x == source) {
                    let (_, session) = s.remove(i);
                    if self.display_rings.borrow_mut().remove(&source).is_some() {
                        self.players.existing(|p| p.remove_capture(source));
                    }
                    self.media.remove_source(source);
                    capture_broker().close(session);
                }
                true
            }
            _ => false,
        }
    }

    /// Media elements playing remote WebRTC tracks and screen captures
    /// get players (see `crate::wpt_media`); other loads are not taken.
    fn media_command(
        &self,
        element: u64,
        command: rustomium_media::element::Command,
        params: rustomium_media::client::LoadParams,
    ) -> bool {
        let rings = self.display_rings.borrow();
        if !crate::wpt_media::takes(&command, &params, |s| rings.contains_key(&s)) {
            self.players.existing(|p| p.destroy(element));
            return false;
        }
        let create = || {
            let net = wpt_net()?;
            Some(crate::wpt_media::WptPlayers::new(net, self.site_lock()))
        };
        let is_load = matches!(command, rustomium_media::element::Command::Load { .. });
        let done = if is_load {
            self.players.with(create, |p| {
                for (source, (ring, layout)) in rings.iter() {
                    p.add_capture(*source, ring, *layout);
                }
                p.command(element, command, &params);
            })
        } else {
            self.players
                .existing(|p| p.command(element, command, &params))
        };
        done.is_some()
    }

    fn media_destroy(&self, element: u64) {
        self.players.existing(|p| p.destroy(element));
    }

    fn media_grab_frame(
        &self,
        element: u64,
        request: u64,
        timeout: std::time::Duration,
    ) -> Option<(u64, Option<rustomium_media::protocol::GrabbedFrame>)> {
        self.players
            .existing(|p| p.grab_frame(element, request, timeout))
            .flatten()
    }

    /// Senders encode in process (WPT has no media process).
    fn media_send(&self, command: rustomium_media::protocol::RendererToMedia) -> bool {
        match self.site_net() {
            Some(net) => {
                self.media.command(command, net);
                true
            }
            None => false,
        }
    }

    /// Camera and microphone are granted (fake UI); the rest as before;
    /// `test_driver.set_permission()` overrides both.
    fn permission_state(
        &self,
        _origin: &str,
        name: &str,
    ) -> rustomium_bindings::browser::PermissionState {
        if let Some(&state) = self.permissions.borrow().get(name) {
            return state;
        }
        if name == "camera" || name == "microphone" || name == "clipboard-write" {
            rustomium_bindings::browser::PermissionState::Granted
        } else if name == "clipboard-read" {
            rustomium_bindings::browser::PermissionState::Prompt
        } else {
            rustomium_bindings::browser::PermissionState::Denied
        }
    }

    /// `decodeAudioData` with the media process's decoders, in-process.
    fn webaudio_decode(
        &self,
        bytes: Vec<u8>,
        done: rustomium_bindings::webaudio::DecodeDone,
    ) -> Result<(), rustomium_bindings::webaudio::DecodeDone> {
        std::thread::spawn(move || {
            let result = rustomium_media::decode::decode_all(bytes)
                .map(|(format, samples)| {
                    let n = format.channels.max(1) as usize;
                    let mut channels = vec![Vec::with_capacity(samples.len() / n); n];
                    for frame in samples.chunks_exact(n) {
                        for (c, v) in frame.iter().enumerate() {
                            channels[c].push(*v);
                        }
                    }
                    rustomium_bindings::webaudio::AudioData {
                        channels,
                        sample_rate: format.sample_rate as f32,
                    }
                })
                .map_err(|e| e.to_string());
            done(result);
        });
        Ok(())
    }

    fn viewport(&self) -> rustomium_script::ViewportInfo {
        self.layout.viewport()
    }

    fn scroll_offset(&self) -> (f64, f64) {
        self.layout.scroll_offset()
    }

    fn scroll_to(
        &self,
        dom: &Dom,
        document: NodeId,
        x: f64,
        y: f64,
        snap: rustomium_script::ScrollSnap,
    ) {
        self.sync(dom, document);
        self.layout.scroll_to(dom, document, x, y, snap);
    }

    fn scroll_element(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        x: f64,
        y: f64,
        snap: rustomium_script::ScrollSnap,
    ) {
        self.sync(dom, document);
        self.layout.scroll_element(dom, document, node, x, y, snap);
    }

    fn snap_position(
        &self,
        dom: &Dom,
        document: NodeId,
        node: Option<NodeId>,
        x: f64,
        y: f64,
        snap: rustomium_script::ScrollSnap,
    ) -> (f64, f64) {
        self.sync(dom, document);
        self.layout.snap_position(dom, document, node, x, y, snap)
    }

    fn scroll_style(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
    ) -> Option<rustomium_script::ScrollStyle> {
        self.sync(dom, document);
        self.layout.scroll_style(dom, document, node)
    }

    fn document_size(&self, dom: &Dom, document: NodeId) -> (f64, f64) {
        self.sync(dom, document);
        self.layout.document_size(dom, document)
    }

    fn element_metrics(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
    ) -> Option<rustomium_script::ElementMetrics> {
        self.sync(dom, document);
        self.layout.element_metrics(dom, document, node)
    }

    fn intersections(
        &self,
        dom: &Dom,
        document: NodeId,
        query: &rustomium_bindings::IntersectionQuery,
    ) -> Vec<rustomium_bindings::IntersectionGeometry> {
        self.sync(dom, document);
        self.layout.intersections(dom, document, query)
    }

    fn begin_observation(&self, dom: &Dom, document: NodeId, nodes: &[NodeId]) {
        self.sync(dom, document);
        self.layout.begin_observation(dom, document, nodes);
    }

    fn end_observation(&self) {
        self.layout.end_observation();
    }

    fn box_sizes(
        &self,
        dom: &Dom,
        document: NodeId,
        nodes: &[NodeId],
    ) -> Vec<Option<rustomium_bindings::BoxSizes>> {
        self.sync(dom, document);
        self.layout.box_sizes(dom, document, nodes)
    }

    fn painted(
        &self,
        dom: &Dom,
        document: NodeId,
        key: u64,
        content: bool,
    ) -> Option<rustomium_bindings::view::PaintedFrame> {
        self.sync(dom, document);
        let frame = self.layout.painted(dom, document, key, content);
        // The CSS images that layout used load at once (as `<img>`
        // images do here), and the frame shows them.
        if self.load_css_images() {
            return self.layout.painted(dom, document, key, content);
        }
        frame
    }

    fn hit_test(&self, dom: &Dom, document: NodeId, x: f64, y: f64) -> Option<NodeId> {
        self.sync(dom, document);
        self.layout.hit_test(dom, document, x, y)
    }

    fn pointer_state(&self) -> (Option<NodeId>, Option<NodeId>) {
        self.layout.pointer_state()
    }

    fn computed_style(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        pseudo: Option<&str>,
    ) -> Vec<(String, String)> {
        self.sync(dom, document);
        self.layout.computed_style(dom, document, node, pseudo)
    }

    fn computed_values(&self, dom: &Dom, document: NodeId, node: NodeId) -> Vec<(String, String)> {
        self.sync(dom, document);
        self.layout.computed_values(dom, document, node)
    }

    fn computed_style_without_layout(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        pseudo: Option<&str>,
    ) -> Vec<(String, String)> {
        self.sync(dom, document);
        self.layout
            .computed_style_without_layout(dom, document, node, pseudo)
    }

    fn computed_style_property(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        pseudo: Option<&str>,
        name: &str,
        layout: bool,
    ) -> Option<String> {
        self.sync(dom, document);
        self.layout
            .computed_style_property(dom, document, node, pseudo, name, layout)
    }

    fn caret_position(&self, dom: &Dom, document: NodeId, x: f64, y: f64) -> Option<(NodeId, u32)> {
        self.sync(dom, document);
        self.layout.caret_position(dom, document, x, y)
    }

    fn range_rects(
        &self,
        dom: &Dom,
        document: NodeId,
        range: &rustomium_dom::RangeBounds,
    ) -> Vec<rustomium_script::RectF> {
        self.sync(dom, document);
        self.layout.range_rects(dom, document, range)
    }

    fn inner_text(&self, dom: &Dom, document: NodeId, node: NodeId) -> Option<String> {
        self.sync(dom, document);
        self.layout.inner_text(dom, document, node)
    }

    fn selection_text(&self, dom: &Dom, document: NodeId) -> Option<String> {
        self.sync(dom, document);
        self.layout.selection_text(dom, document)
    }

    fn timeline_progress(
        &self,
        dom: &Dom,
        document: NodeId,
        timeline: rustomium_style::timeline::TimelineSource,
    ) -> Option<rustomium_style::scroll_timeline::Progress> {
        self.sync(dom, document);
        self.layout.timeline_progress(dom, document, timeline)
    }
    fn nearest_scroller(&self, dom: &Dom, document: NodeId, node: NodeId) -> Option<NodeId> {
        self.sync(dom, document);
        self.layout.nearest_scroller(dom, document, node)
    }
    fn css_animations(
        &self,
        dom: &Dom,
        document: NodeId,
    ) -> Vec<rustomium_bindings::animations::CssAnimationInfo> {
        self.sync(dom, document);
        self.layout.css_animations(dom, document)
    }

    fn css_animation_times(
        &self,
        dom: &Dom,
        document: NodeId,
        uid: u64,
    ) -> Option<(Option<f64>, Option<f64>, bool)> {
        self.sync(dom, document);
        self.layout.css_animation_times(dom, document, uid)
    }

    fn css_keyframes(
        &self,
        dom: &Dom,
        document: NodeId,
        uid: u64,
    ) -> Vec<rustomium_bindings::animations::CssKeyframeInfo> {
        self.sync(dom, document);
        self.layout.css_keyframes(dom, document, uid)
    }

    fn control_css_animation(
        &self,
        dom: &Dom,
        document: NodeId,
        uid: u64,
        control: rustomium_style::timeline::Control,
        silent: bool,
    ) {
        self.sync(dom, document);
        self.layout
            .control_css_animation(dom, document, uid, control, silent);
    }

    fn set_script_animation(&self, spec: rustomium_bindings::compat::ScriptAnimationSpec) {
        self.layout.set_script_animation(spec);
    }

    fn remove_script_animation(&self, id: u64) {
        self.layout.remove_script_animation(id);
    }

    fn cookies(&self, url: &str) -> Vec<rustomium_script::CookieInfo> {
        let Ok(url) = rustomium_url::Url::parse(url) else {
            return Vec::new();
        };
        let found = cookies().script_cookies(&url, std::time::SystemTime::now());
        let info = |c: rustomium_net::ScriptCookie| rustomium_script::CookieInfo {
            name: c.name,
            value: c.value,
            domain: c.domain,
            path: c.path,
            expires_ms: c.expires_ms,
            secure: c.secure,
            same_site: c.same_site,
            partitioned: c.partitioned,
        };
        found.into_iter().map(info).collect()
    }

    fn set_cookie(&self, url: &str, cookie: &str) {
        if let Ok(url) = rustomium_url::Url::parse(url) {
            let now = std::time::SystemTime::now();
            cookies().set_cookie(&url, cookie, CookieSource::Script, now);
        }
    }

    fn net_request(&self, id: u64, request: NetRequest) -> bool {
        self.net.borrow_mut().push((id, request));
        true
    }

    fn net_request_sync(&self, request: NetRequest) -> Result<NetResponse, String> {
        as_result(respond(&self.root, self.client_url(&request), &request))
    }

    fn image_status(&self, node: NodeId) -> Option<(bool, f64, f64)> {
        match self.images.borrow().get(&node)? {
            ImageState::Loaded(_, w, h, _) => Some((true, *w, *h)),
            ImageState::Broken => Some((false, 0.0, 0.0)),
            ImageState::NoPixels => Some((true, 0.0, 0.0)),
        }
    }

    fn image_loading(&self, node: NodeId) -> bool {
        // (Images load between tasks, see `load_images`: one without a
        // state yet is still to load. Asked during collections: busy
        // means unsure.)
        self.images
            .try_borrow()
            .map_or(true, |i| !i.contains_key(&node))
    }

    fn image_data(&self, node: NodeId) -> Option<rustomium_gfx::Image> {
        match self.images.borrow().get(&node)? {
            ImageState::Loaded(i, ..) => Some(i.clone()),
            ImageState::Broken | ImageState::NoPixels => None,
        }
    }

    fn image_source(&self, node: NodeId) -> Option<String> {
        self.raw.borrow().get(&node).cloned()
    }

    fn image_origin_clean(&self, node: NodeId) -> bool {
        !matches!(
            self.images.borrow().get(&node),
            Some(ImageState::Loaded(_, _, _, false))
        )
    }

    fn font_context(&self) -> Option<Rc<RefCell<FontContext>>> {
        Some(self.fonts.clone())
    }

    fn fonts_changed(&self) {
        self.layout.fonts_changed();
    }

    fn font_faces(
        &self,
        dom: &Dom,
        document: NodeId,
    ) -> Vec<rustomium_style::stylesheet::FontFaceRule> {
        self.layout.font_faces(dom, document)
    }

    fn svg_geometry(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
    ) -> Option<rustomium_script::SvgGeometry> {
        self.layout.svg_geometry(dom, document, node)
    }
}

type Intercepted = Vec<(u64, NetRequest, Option<Result<NetResponse, String>>)>;

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Real time of the last WebRTC command or event (ms since the first).
static RTC_ACTIVITY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn rtc_clock() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64
        + 1
}

fn rtc_touch() {
    RTC_ACTIVITY.store(rtc_clock(), std::sync::atomic::Ordering::Relaxed);
}

/// Connected peer connections (ICE "connected" or "completed").
static RTC_LIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Until when (`rtc_clock`) the clock follows real time because a
/// connected peer went away while others stay connected: they notice the
/// silence (consent freshness, 5 s of real time in the network service)
/// and report "disconnected".
static RTC_SILENCE_UNTIL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A peer connection closed: if it was connected and others still are,
/// wait (in real time) for them to notice.
fn rtc_peer_gone(live: &std::sync::atomic::AtomicBool) {
    use std::sync::atomic::Ordering;
    if live.swap(false, Ordering::Relaxed) {
        RTC_LIVE.fetch_sub(1, Ordering::Relaxed);
        if RTC_LIVE.load(Ordering::Relaxed) > 0 {
            RTC_SILENCE_UNTIL.store(rtc_clock() + 6000, Ordering::Relaxed);
        }
    }
}

/// WebRTC work is in flight (a command or event within the last 300 ms of
/// real time, or a connected peer's remote just went away): the virtual
/// clock waits, as for service workers, so the network service's ICE,
/// DTLS, SCTP and consent checks (real time) can answer.
fn rtc_busy() -> bool {
    let last = RTC_ACTIVITY.load(std::sync::atomic::Ordering::Relaxed);
    let now = rtc_clock();
    (last != 0 && now.saturating_sub(last) < 300)
        || (now < RTC_SILENCE_UNTIL.load(std::sync::atomic::Ordering::Relaxed)
            && RTC_LIVE.load(std::sync::atomic::Ordering::Relaxed) > 0)
}
