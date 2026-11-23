//! The WPT server, in-process (for `cargo xtask wpt`): the WPT checkout is
//! served at every `*.web-platform.test` origin with wptserve's behaviors
//! that tests rely on and that are cheap to provide: MIME types by
//! extension, `<file>.headers` files, `.sub.` substitution and the
//! `?pipe=header(…)|status(…)|sub` pipes. Python handlers (`.py`) are not
//! run (404). Window pages also get a view host ([`WptView`]) that runs
//! `fetch()` / `XMLHttpRequest` against this server (with CORS between the
//! test origins), loads and decodes `<img>` images like the renderer does
//! (`rustomium_renderer::image_decode`), and registers `@font-face` /
//! `FontFace` fonts for canvas text.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use rustomium_bindings::{NetRequest, NetResponse};
use rustomium_dom::{Namespace, NodeId};
use rustomium_script::{Page, ViewHost};
use rustomium_text::{FontContext, WebFontFace};

/// A response of the in-process server.
#[derive(Debug, Clone)]
pub(crate) struct Served {
    /// Final URL (without the fragment).
    pub(crate) url: String,
    pub(crate) status: u16,
    /// Response headers (names lower-cased), in order.
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl Served {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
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

fn percent_decode(s: &str) -> String {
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

/// The wptserve pipes of a URL (`?pipe=a(..)|b(..)`), decoded.
fn pipes(url: &str) -> Vec<String> {
    let Some(q) = url
        .split_once('?')
        .map(|(_, q)| q.split('#').next().unwrap_or(q))
    else {
        return Vec::new();
    };
    q.split('&')
        .filter_map(|part| part.strip_prefix("pipe="))
        .flat_map(|p| {
            percent_decode(p)
                .split('|')
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The URL path (without query and fragment) of a `*.web-platform.test`
/// URL.
fn url_path(url: &str) -> &str {
    let path_only = url.split(['?', '#']).next().unwrap_or(url);
    let after = path_only.split_once("://").map_or("", |(_, r)| r);
    after.find('/').map_or("/", |i| &after[i..])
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
    let body = if path.ends_with(".any.worker.js") {
        crate::wpt::any_worker_script(root, path)?.into_bytes()
    } else {
        let host = crate::wpt::WptHost {
            root: root.to_path_buf(),
        };
        let file = host.path_for(url)?;
        if !file.is_file() {
            return None;
        }
        if let Ok(h) = std::fs::read_to_string(format!("{}.headers", file.display())) {
            for line in h.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    set_header(&mut headers, k.trim(), v.trim(), false);
                }
            }
        }
        let bytes = std::fs::read(&file).ok()?;
        if no_query.contains(".sub.") {
            crate::wpt::substitute(&String::from_utf8_lossy(&bytes), no_query).into_bytes()
        } else {
            bytes
        }
    };
    let mut body = body;
    for pipe in pipes(url) {
        let (name, args) = match pipe.split_once('(') {
            Some((n, a)) => (n.trim(), a.strip_suffix(')').unwrap_or(a)),
            None => (pipe.trim(), ""),
        };
        match name {
            "header" => {
                let mut parts = args.splitn(3, ',');
                let (Some(k), Some(v)) = (parts.next(), parts.next()) else {
                    continue;
                };
                let append = parts
                    .next()
                    .is_some_and(|a| a.trim().eq_ignore_ascii_case("true"));
                set_header(&mut headers, k.trim(), v.trim(), append);
            }
            "status" => {
                if let Ok(s) = args.trim().parse::<u16>() {
                    status = s;
                }
            }
            "sub" => {
                body =
                    crate::wpt::substitute(&String::from_utf8_lossy(&body), no_query).into_bytes();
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
    })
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
/// (Fetch §4.9, without credentials handling beyond `*`).
fn cors_ok(served: &Served, origin: &str, credentials: bool) -> bool {
    match served.header("access-control-allow-origin") {
        Some("*") => !credentials,
        Some(o) => o.trim() == origin,
        None => false,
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
    let Some(served) = serve(root, &request.url) else {
        if same_origin || request.mode == "no-cors" {
            return not_found();
        }
        return NetResponse {
            status: 0,
            kind: "error".into(),
            url: request.url.clone(),
            ..NetResponse::default()
        };
    };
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
        _ => NetResponse {
            status: 0,
            kind: "error".into(),
            url: request.url.clone(),
            ..NetResponse::default()
        },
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

/// The view host of a WPT window: networking, images and fonts (no layout).
#[derive(Debug)]
pub(crate) struct WptView {
    root: PathBuf,
    url: String,
    fonts: Rc<RefCell<FontContext>>,
    images: RefCell<HashMap<NodeId, ImageState>>,
    /// The URL (and crossorigin attribute) each `<img>` was last loaded
    /// for.
    seen: RefCell<HashMap<NodeId, (String, Option<String>)>>,
    net: RefCell<Vec<(u64, NetRequest)>>,
    /// Answers of service workers to intercepted requests, and how many are
    /// outstanding.
    intercepted: std::sync::Arc<std::sync::Mutex<Intercepted>>,
    pending: std::cell::Cell<usize>,
    /// The source attribute value of each loaded image.
    raw: RefCell<HashMap<NodeId, String>>,
}

impl WptView {
    pub(crate) fn new(root: &Path, url: &str) -> WptView {
        WptView {
            root: root.to_path_buf(),
            url: url.to_owned(),
            fonts: Rc::new(RefCell::new(FontContext::bundled_only())),
            images: RefCell::default(),
            seen: RefCell::default(),
            net: RefCell::default(),
            raw: RefCell::default(),
            intercepted: std::sync::Arc::default(),
            pending: std::cell::Cell::new(0),
        }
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
        let requests = std::mem::take(&mut *self.net.borrow_mut());
        let mut any = !requests.is_empty();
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
            let r = as_result(respond(&self.root, &self.url, &request));
            page.net_response(id, r);
        }
        let answered = std::mem::take(&mut *lock(&self.intercepted));
        any |= !answered.is_empty();
        for (id, request, r) in answered {
            self.pending.set(self.pending.get().saturating_sub(1));
            let r = match r {
                Some(r) => r,
                None => as_result(respond(&self.root, &self.url, &request)),
            };
            page.net_response(id, r);
        }
        let events = self.load_images(page);
        any |= !events.is_empty();
        for (node, ty) in events {
            if page.with_dom(|dom, _| dom.contains(node)) {
                page.dispatch_simple_event(node, ty, false);
            }
        }
        any
    }

    /// Whether requests are waiting for a service worker's answer.
    pub(crate) fn waiting(&self) -> bool {
        self.pending.get() > 0
    }

    /// Loads the images of `<img>` elements whose source changed (HTML
    /// "update the image data", synchronously) and returns the events to
    /// fire. Elements that lost their source become unavailable.
    fn load_images(&self, page: &Page) -> Vec<(NodeId, &'static str)> {
        type Wanted = (NodeId, Option<(String, String)>, Option<String>);
        let wanted: Vec<Wanted> = page.with_dom(|dom, document| {
            let mut base = self.url.clone();
            let mut out = Vec::new();
            for n in dom.all_nodes() {
                let Some(e) = dom.element(n) else { continue };
                if e.namespace != Some(Namespace::Html) || dom.node_document(n) != document {
                    continue;
                }
                match &*e.local_name {
                    "base" if dom.is_connected(n) => {
                        if let Some(h) = e.attribute("href")
                            && let Some(u) = join(&self.url, h)
                        {
                            base = u;
                        }
                    }
                    "img" => {
                        let src = e
                            .attribute("src")
                            .map(str::to_owned)
                            .or_else(|| first_srcset(e.attribute("srcset")?));
                        out.push((n, src, e.attribute("crossorigin").map(str::to_owned)));
                    }
                    _ => {}
                }
            }
            out.into_iter()
                .map(|(n, src, cors)| {
                    let src = src
                        .filter(|s| !s.trim().is_empty())
                        .and_then(|s| Some((join(&base, s.trim())?, s)));
                    (n, src, cors)
                })
                .collect()
        });
        let mut events = Vec::new();
        for (node, src, cors) in wanted {
            let Some((url, raw)) = src else {
                self.seen.borrow_mut().remove(&node);
                self.images.borrow_mut().remove(&node);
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
            let state = self.load_image(&url, cors.as_deref());
            let ty = match state {
                ImageState::Loaded(..) | ImageState::NoPixels => "load",
                ImageState::Broken => "error",
            };
            self.images.borrow_mut().insert(node, state);
            events.push((node, ty));
        }
        events
    }

    fn load_image(&self, url: &str, cors: Option<&str>) -> ImageState {
        let same_origin = url.starts_with("data:") || origin_of(url) == origin_of(&self.url);
        let Some(served) = serve(&self.root, url).filter(|s| (200..300).contains(&s.status)) else {
            return ImageState::Broken;
        };
        let clean = match cors {
            _ if same_origin => true,
            // A CORS request: the image loads only if the check passes.
            Some(mode) => {
                let creds = mode.eq_ignore_ascii_case("use-credentials");
                let origin = origin_of(&self.url).unwrap_or_default();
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

impl ViewHost for WptView {
    fn net_request(&self, id: u64, request: NetRequest) -> bool {
        self.net.borrow_mut().push((id, request));
        true
    }

    fn net_request_sync(&self, request: NetRequest) -> Result<NetResponse, String> {
        as_result(respond(&self.root, &self.url, &request))
    }

    fn image_status(&self, node: NodeId) -> Option<(bool, f64, f64)> {
        match self.images.borrow().get(&node)? {
            ImageState::Loaded(_, w, h, _) => Some((true, *w, *h)),
            ImageState::Broken => Some((false, 0.0, 0.0)),
            ImageState::NoPixels => Some((true, 0.0, 0.0)),
        }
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

    fn register_font(
        &self,
        family: &str,
        data: &[u8],
        _descriptors: &rustomium_bindings::fonts::FontDescriptors,
    ) -> Result<(), String> {
        self.fonts
            .borrow_mut()
            .register_web_font(data, &WebFontFace::new(family))
            .map_err(|e| e.to_string())
    }
}

type Intercepted = Vec<(u64, NetRequest, Option<Result<NetResponse, String>>)>;

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
