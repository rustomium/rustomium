//! [`WebContext`]: the network service, cookie jar and custom URL schemes
//! shared by web views (a "profile").

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};

use rustomium_ipc::ThreadLauncher;
use rustomium_net::{NetClient, NetConfig};

use crate::WebViewError;

/// Options for [`WebContext::new`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebContextOptions {
    /// The `User-Agent` header (`None`: rustOmium's default).
    pub user_agent: Option<String>,
    /// The `Accept-Language` header (`None`: `en-US,en;q=0.9`).
    pub accept_language: Option<String>,
    /// Whether `file:` URLs may be loaded (by the host with
    /// [`WebView::load_url`](crate::WebView::load_url), and by `file:`
    /// pages). Web pages can never navigate to `file:` URLs.
    pub allow_file_urls: bool,
}

impl Default for WebContextOptions {
    fn default() -> Self {
        WebContextOptions {
            user_agent: None,
            accept_language: None,
            allow_file_urls: true,
        }
    }
}

/// A request for a URL of a custom scheme, given to the handler registered
/// with [`WebContext::register_scheme`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemeRequest {
    /// The absolute URL, e.g. `app://bundle/css/site.css?v=2`.
    pub url: String,
    /// The method (`GET` for documents and subresources).
    pub method: String,
    /// Request headers.
    pub headers: Vec<(String, String)>,
    /// The body (`fetch()` with a body).
    pub body: Option<Vec<u8>>,
}

impl SchemeRequest {
    /// The URL's host (`bundle` in `app://bundle/x`), empty if none.
    pub fn host(&self) -> String {
        rustomium_url::Url::parse(&self.url)
            .map(|u| u.hostname())
            .unwrap_or_default()
    }

    /// The URL's path, percent-decoded, always starting with `/` (`/css/site.css`).
    pub fn path(&self) -> String {
        let path = rustomium_url::Url::parse(&self.url)
            .map(|u| u.pathname())
            .unwrap_or_default();
        let decoded = percent_decode(&path);
        if decoded.starts_with('/') {
            decoded
        } else {
            format!("/{decoded}")
        }
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(h), Some(l)) = (
                bytes.get(i + 1).copied().and_then(hex),
                bytes.get(i + 2).copied().and_then(hex),
            )
        {
            out.push((h * 16 + l) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The response of a custom scheme handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemeResponse {
    /// HTTP-style status (200: OK, 404: not found, ...).
    pub status: u16,
    /// The MIME type (`text/html; charset=utf-8`, `image/png`, ...).
    pub content_type: String,
    /// Extra response headers.
    pub headers: Vec<(String, String)>,
    /// The body (at most 48 MiB).
    pub body: Vec<u8>,
}

impl SchemeResponse {
    /// A `200 OK` response.
    pub fn ok(content_type: impl Into<String>, body: impl Into<Vec<u8>>) -> SchemeResponse {
        SchemeResponse {
            status: 200,
            content_type: content_type.into(),
            headers: Vec::new(),
            body: body.into(),
        }
    }

    /// A `200 OK` response whose MIME type is guessed from `path`'s
    /// extension ([`mime_type_for_path`]).
    pub fn file(path: &str, body: impl Into<Vec<u8>>) -> SchemeResponse {
        SchemeResponse::ok(mime_type_for_path(path), body)
    }

    /// A `404 Not Found` response.
    pub fn not_found() -> SchemeResponse {
        SchemeResponse {
            status: 404,
            content_type: "text/plain; charset=utf-8".into(),
            headers: Vec::new(),
            body: b"not found".to_vec(),
        }
    }

    /// Adds a response header.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

/// The MIME type for a file name's extension (common web formats;
/// `application/octet-stream` otherwise).
pub fn mime_type_for_path(path: &str) -> &'static str {
    let ext = path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "txt" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "xml" => "application/xml",
        _ => "application/octet-stream",
    }
}

type Handler = Arc<dyn Fn(&SchemeRequest) -> SchemeResponse + Send + Sync>;

pub(crate) struct ContextInner {
    pub(crate) net: NetClient,
    schemes: Arc<RwLock<HashMap<String, Handler>>>,
}

/// The services shared by a group of web views, like a browser profile:
/// one network service (on threads of this process), its in-memory cookie
/// jar and HTTP connection pool, and the custom URL schemes.
///
/// Cheap to clone; the network service stops when the last clone and the
/// last web view using it are dropped. [`WebView::new`](crate::WebView::new)
/// creates a private context per view; share one with
/// [`WebView::with_context`](crate::WebView::with_context).
#[derive(Clone)]
pub struct WebContext {
    pub(crate) inner: Arc<ContextInner>,
}

impl fmt::Debug for WebContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let schemes: Vec<String> = self
            .inner
            .schemes
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        f.debug_struct("WebContext")
            .field("schemes", &schemes)
            .finish_non_exhaustive()
    }
}

impl WebContext {
    /// Starts a network service with `options`.
    pub fn new(options: WebContextOptions) -> Result<WebContext, WebViewError> {
        let mut config = NetConfig {
            allow_file_urls: options.allow_file_urls,
            scheme_handlers: true,
            ..NetConfig::default()
        };
        if let Some(ua) = options.user_agent {
            config.user_agent = ua;
        }
        if let Some(lang) = options.accept_language {
            config.accept_language = lang;
        }
        let net = NetClient::launch(&ThreadLauncher::default(), config)
            .map_err(|e| WebViewError::Launch(e.to_string()))?;
        let schemes: Arc<RwLock<HashMap<String, Handler>>> = Arc::default();
        let table = schemes.clone();
        net.set_scheme_handler(Some(Arc::new(
            move |request: rustomium_net::SchemeRequest| {
                let url = rustomium_url::Url::parse(&request.url).ok()?;
                let handler = table
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(url.scheme())
                    .cloned()?;
                let request = SchemeRequest {
                    url: request.url,
                    method: request.method,
                    headers: request
                        .headers
                        .iter()
                        .map(|(k, v)| (k.to_owned(), String::from_utf8_lossy(v).into_owned()))
                        .collect(),
                    body: request.body,
                };
                let response = handler(&request);
                let mut headers = rustomium_net::Headers::new();
                for (k, v) in &response.headers {
                    if rustomium_net::headers::is_valid_header_name(k)
                        && rustomium_net::headers::is_valid_header_value(v.as_bytes())
                    {
                        headers.append(k, v.as_bytes());
                    }
                }
                if rustomium_net::headers::is_valid_header_value(response.content_type.as_bytes()) {
                    headers.set("content-type", response.content_type.as_bytes());
                }
                Some(rustomium_net::SchemeResponse {
                    status: response.status.clamp(100, 999),
                    headers,
                    body: response.body,
                })
            },
        )));
        Ok(WebContext {
            inner: Arc::new(ContextInner { net, schemes }),
        })
    }

    /// Serves URLs of `scheme` (e.g. `"app"` for `app://bundle/index.html`)
    /// with `handler`, for every web view of this context. Typical use:
    /// serving an application's bundled HTML, CSS, scripts and images.
    ///
    /// The handler runs on a helper thread (one per request), so it must
    /// be `Send + Sync`; keep it fast. A panic becomes a failed request.
    ///
    /// Documents of a custom scheme may load subresources of the same
    /// scheme; web pages (`http:`, `https:`, ...) cannot load or navigate
    /// to them. Fails for schemes the platform defines (`http`, `file`,
    /// `data`, `about`, `blob`, `javascript`, ...) and invalid names.
    pub fn register_scheme<F>(&self, scheme: &str, handler: F) -> Result<(), WebViewError>
    where
        F: Fn(&SchemeRequest) -> SchemeResponse + Send + Sync + 'static,
    {
        let scheme = scheme.to_ascii_lowercase();
        if !rustomium_net::is_custom_scheme(&scheme) {
            return Err(WebViewError::InvalidScheme(scheme));
        }
        self.inner
            .schemes
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(scheme, Arc::new(handler));
        Ok(())
    }

    /// Stops serving `scheme`; later requests fail.
    pub fn unregister_scheme(&self, scheme: &str) {
        self.inner
            .schemes
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&scheme.to_ascii_lowercase());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_mime_types() {
        let r = SchemeRequest {
            url: "app://bundle/img/a%20b.png?x=1".into(),
            method: "GET".into(),
            headers: Vec::new(),
            body: None,
        };
        assert_eq!(r.host(), "bundle");
        assert_eq!(r.path(), "/img/a b.png");
        assert_eq!(mime_type_for_path(&r.path()), "image/png");
        assert_eq!(
            mime_type_for_path("/index.HTML"),
            "text/html; charset=utf-8"
        );
        assert_eq!(mime_type_for_path("/noext"), "application/octet-stream");
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
    }
}
