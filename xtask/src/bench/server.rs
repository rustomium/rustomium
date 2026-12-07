//! A small static-file HTTP/1.1 server on 127.0.0.1 so both browsers load
//! identical bytes with no network variance. Keep-alive, `GET`/`HEAD`,
//! `Cache-Control: no-store` (or, for the HTTP cache benchmark, cacheable
//! responses with validators, see [`Caching`]); one thread per connection.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// How responses may be cached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Caching {
    /// `Cache-Control: no-store` (page-load benchmarks measure the network).
    NoStore,
    /// `max-age=3600` with `ETag` and `Last-Modified`: repeat loads are
    /// served from the cache.
    Fresh,
    /// `max-age=0` with validators: repeat loads revalidate (304).
    Revalidate,
}

/// A running server; stops when dropped.
#[derive(Debug)]
pub(crate) struct Server {
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    /// Serves files under `root` on an ephemeral loopback port.
    pub(crate) fn start(root: PathBuf) -> Result<Server, String> {
        Server::start_with(root, Caching::NoStore)
    }

    /// Serves files under `root` with the given caching headers.
    pub(crate) fn start_with(root: PathBuf, caching: Caching) -> Result<Server, String> {
        Server::start_with_latency(root, caching, Duration::ZERO)
    }

    /// Serves files under `root`, delaying each response by `latency`
    /// (a simulated network round trip per request).
    pub(crate) fn start_with_latency(
        root: PathBuf,
        caching: Caching,
        latency: Duration,
    ) -> Result<Server, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("cannot bind a local port: {e}"))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let root = Arc::new(root);
        let thread = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if flag.load(Ordering::Acquire) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                let root = Arc::clone(&root);
                std::thread::spawn(move || {
                    let _ = serve_connection(conn, &root, caching, latency);
                });
            }
        });
        Ok(Server {
            port,
            stop,
            thread: Some(thread),
        })
    }

    /// `http://127.0.0.1:<port>`.
    pub(crate) fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let Some(t) = self.thread.take() else { return };
        // Wake the accept loop with a connection. Loopback can drop a SYN
        // (seen on Windows under load): the connect then waits for
        // retransmissions or fails after ~21 s, and an unconditional join
        // would hang for good. So connect with a short timeout, retry a few
        // times, and leave the thread behind if it does not end.
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], self.port));
        for _ in 0..10 {
            let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(500));
            for _ in 0..20 {
                if t.is_finished() {
                    let _ = t.join();
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

fn serve_connection(
    conn: TcpStream,
    root: &Path,
    caching: Caching,
    latency: Duration,
) -> std::io::Result<()> {
    conn.set_read_timeout(Some(Duration::from_secs(15)))?;
    let _ = conn.set_nodelay(true);
    let mut reader = BufReader::new(conn.try_clone()?);
    let mut writer = conn;
    loop {
        let mut request_line = String::new();
        if reader.read_line(&mut request_line)? == 0 {
            return Ok(());
        }
        let mut close = false;
        let mut content_length = 0usize;
        let mut if_none_match = None;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                let value = value.trim();
                match name.trim().to_ascii_lowercase().as_str() {
                    "connection" if value.eq_ignore_ascii_case("close") => close = true,
                    "content-length" => content_length = value.parse().unwrap_or(0),
                    "if-none-match" => if_none_match = Some(value.to_owned()),
                    _ => {}
                }
            }
        }
        if content_length > 0 {
            std::io::copy(
                &mut (&mut reader).take(content_length as u64),
                &mut std::io::sink(),
            )?;
        }
        if !latency.is_zero() {
            std::thread::sleep(latency);
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default();
        let target = parts.next().unwrap_or("/");
        if request_line.trim_end().ends_with("HTTP/1.0") {
            close = true;
        }
        let (mut status, content_type, mut body) = match method {
            "GET" | "HEAD" => respond(root, target),
            _ => (405, "text/plain", b"method not allowed".to_vec()),
        };
        let cache_headers = match caching {
            Caching::NoStore => "Cache-Control: no-store\r\n".to_owned(),
            Caching::Fresh | Caching::Revalidate => {
                let etag = format!("\"{:x}-{:x}\"", body.len(), fnv(&body));
                if status == 200 && if_none_match.as_deref() == Some(etag.as_str()) {
                    status = 304;
                    body.clear();
                }
                let max_age = if caching == Caching::Fresh { 3600 } else { 0 };
                format!(
                    "Cache-Control: max-age={max_age}\r\nETag: {etag}\r\nLast-Modified: Sun, 06 Nov 1994 08:49:37 GMT\r\n"
                )
            }
        };
        let reason = match status {
            200 => "OK",
            304 => "Not Modified",
            404 => "Not Found",
            405 => "Method Not Allowed",
            _ => "Bad Request",
        };
        let head = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
             {cache_headers}Access-Control-Allow-Origin: *\r\nConnection: {}\r\n\r\n",
            body.len(),
            if close { "close" } else { "keep-alive" }
        );
        // One write: a separate small head segment can stall on delayed ACKs.
        let mut out = head.into_bytes();
        if method != "HEAD" {
            out.extend_from_slice(&body);
        }
        writer.write_all(&out)?;
        writer.flush()?;
        if close {
            // Half-close so the peer reads the whole response before FIN
            // (closing outright can surface as a reset on Windows).
            let _ = writer.shutdown(std::net::Shutdown::Write);
            return Ok(());
        }
    }
}

/// FNV-1a: a cheap content hash for `ETag`s.
fn fnv(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Status, content type and body for a request target.
fn respond(root: &Path, target: &str) -> (u16, &'static str, Vec<u8>) {
    let Some(path) = resolve(root, target) else {
        return (400, "text/plain", b"bad path".to_vec());
    };
    let path = if path.is_dir() {
        path.join("index.html")
    } else {
        path
    };
    match std::fs::read(&path) {
        Ok(body) => (200, content_type(&path), body),
        Err(_) => (404, "text/plain", b"not found".to_vec()),
    }
}

/// Maps a request target to a file under `root` (`None` for `..` escapes).
pub(crate) fn resolve(root: &Path, target: &str) -> Option<PathBuf> {
    let path = target.split(['?', '#']).next().unwrap_or("/");
    let decoded = percent_decode(path)?;
    let mut out = root.to_path_buf();
    for c in Path::new(decoded.trim_start_matches('/')).components() {
        match c {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(out)
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 3 <= b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Content type by file extension.
pub(crate) fn content_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "xht" | "xhtml" => "application/xhtml+xml; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "txt" => "text/plain; charset=utf-8",
        "xml" => "application/xml",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_safely() {
        let root = Path::new("/srv");
        assert_eq!(
            resolve(root, "/a/b.html?x=1"),
            Some(root.join("a").join("b.html"))
        );
        assert_eq!(resolve(root, "/a%20b.css"), Some(root.join("a b.css")));
        assert_eq!(resolve(root, "/../etc/passwd"), None);
        assert_eq!(resolve(root, "/a/%2e%2e/%2e%2e/x"), None);
        assert_eq!(
            content_type(Path::new("x.MJS")),
            "text/javascript; charset=utf-8"
        );
    }

    #[test]
    fn serves_files_over_http() {
        let dir = std::env::temp_dir().join(format!("rustomium-bench-srv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.html"), "<p>hi</p>").unwrap();
        let server = Server::start(dir.clone()).unwrap();
        // One request per connection (`Connection: close`): pipelining two
        // requests made the test timing-dependent under load.
        let fetch = |path: &str| -> std::io::Result<String> {
            let mut s = TcpStream::connect(server.origin().trim_start_matches("http://"))?;
            s.write_all(
                format!(
                    "GET {path} HTTP/1.1
Host: x
Connection: close

"
                )
                .as_bytes(),
            )?;
            let mut text = String::new();
            s.read_to_string(&mut text)?;
            Ok(text)
        };
        // Retry transient socket errors: under a fully loaded machine a
        // loopback connection is occasionally reset.
        let get = |path: &str| {
            let mut last = None;
            for _ in 0..5 {
                match fetch(path) {
                    Ok(text) if !text.is_empty() => return text,
                    Ok(_) => {}
                    Err(e) => last = Some(e),
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            panic!("request to {path} failed: {last:?}");
        };
        let ok = get("/");
        assert!(ok.starts_with("HTTP/1.1 200 OK"), "{ok}");
        assert!(ok.contains("<p>hi</p>"));
        let missing = get("/missing");
        assert!(missing.starts_with("HTTP/1.1 404 Not Found"), "{missing}");
        drop(server);
        let _ = std::fs::remove_dir_all(dir);
    }
}
