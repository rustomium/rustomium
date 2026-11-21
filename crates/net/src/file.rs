//! `file:` URLs. The Fetch standard leaves these implementation-defined
//! (<https://fetch.spec.whatwg.org/#scheme-fetch>); like other browsers we
//! read the file (or list the directory) and answer with status 200.

use std::path::PathBuf;

use rustomium_url::percent::percent_decode;
use rustomium_url::{Host, Url};

use crate::error::NetError;
use crate::fetch::{Emit, emit_basic};

/// Converts a `file:` URL to a local path.
pub fn url_to_path(url: &Url) -> Result<PathBuf, NetError> {
    let bad = || NetError::File(format!("not a local file URL: {url}"));
    if url.scheme() != "file" {
        return Err(bad());
    }
    let segments = url.path_segments().ok_or_else(bad)?;
    let mut decoded = Vec::with_capacity(segments.len());
    for s in segments {
        let bytes = percent_decode(s.as_bytes());
        let s = String::from_utf8(bytes).map_err(|_| bad())?;
        // An encoded separator or NUL must not change which file is opened.
        if s.contains(['/', '\0']) || (cfg!(windows) && s.contains('\\')) {
            return Err(bad());
        }
        decoded.push(s);
    }
    let host = match url.host() {
        None | Some(Host::Empty) => None,
        Some(h) => Some(h.to_string()),
    };
    if cfg!(windows) {
        match (host, decoded.first()) {
            // file://server/share/x -> \\server\share\x
            (Some(host), _) => Ok(PathBuf::from(format!("\\\\{host}\\{}", decoded.join("\\")))),
            // file:///C:/x -> C:\x
            (None, Some(drive))
                if drive.len() == 2
                    && drive.ends_with(':')
                    && drive.as_bytes()[0].is_ascii_alphabetic() =>
            {
                Ok(PathBuf::from(format!(
                    "{drive}\\{}",
                    decoded[1..].join("\\")
                )))
            }
            _ => Err(bad()),
        }
    } else {
        if host.is_some() {
            return Err(bad());
        }
        Ok(PathBuf::from(format!("/{}", decoded.join("/"))))
    }
}

/// A content type guessed from the file extension.
fn content_type_for(path: &std::path::Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "html" | "htm" => "text/html",
        "xhtml" => "application/xhtml+xml",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "json" => "application/json",
        "txt" => "text/plain",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "wasm" => "application/wasm",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn read(path: PathBuf, display: String, max: u64) -> Result<(String, Vec<u8>), NetError> {
    let err = |e: std::io::Error| NetError::File(format!("{display}: {e}"));
    let meta = std::fs::metadata(&path).map_err(err)?;
    if meta.is_dir() {
        let mut names: Vec<(String, bool)> = std::fs::read_dir(&path)
            .map_err(err)?
            .filter_map(Result::ok)
            .map(|e| {
                let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
                (e.file_name().to_string_lossy().into_owned(), is_dir)
            })
            .collect();
        names.sort();
        let title = escape_html(&display);
        let mut html = format!(
            "<!DOCTYPE html>\n<meta charset=\"utf-8\">\n<title>Index of {title}</title>\n<h1>Index of {title}</h1>\n<ul>\n<li><a href=\"../\">../</a></li>\n"
        );
        for (name, is_dir) in names {
            let slash = if is_dir { "/" } else { "" };
            let href = rustomium_url::percent::utf8_percent_encode(
                &name,
                rustomium_url::percent::EncodeSet::Component,
            );
            html.push_str(&format!(
                "<li><a href=\"{href}{slash}\">{}{slash}</a></li>\n",
                escape_html(&name)
            ));
        }
        html.push_str("</ul>\n");
        return Ok(("text/html;charset=utf-8".into(), html.into_bytes()));
    }
    if meta.len() > max {
        return Err(NetError::BodyTooLarge);
    }
    let bytes = std::fs::read(&path).map_err(err)?;
    if bytes.len() as u64 > max {
        return Err(NetError::BodyTooLarge);
    }
    Ok((content_type_for(&path).into(), bytes))
}

/// Fetches a `file:` URL.
pub(crate) async fn fetch(url: &Url, max: u64, emit: &mut Emit<'_>) -> Result<(), NetError> {
    let path = url_to_path(url)?;
    let display = path.display().to_string();
    let (content_type, body) = tokio::task::spawn_blocking(move || read(path, display, max))
        .await
        .map_err(|e| NetError::File(e.to_string()))??;
    emit_basic(emit, url, &content_type, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        let p = |s: &str| url_to_path(&Url::parse(s).unwrap());
        if cfg!(windows) {
            assert_eq!(
                p("file:///C:/a%20b/c.html").unwrap(),
                PathBuf::from("C:\\a b\\c.html")
            );
            assert_eq!(
                p("file://server/share/x").unwrap(),
                PathBuf::from("\\\\server\\share\\x")
            );
            assert!(p("file:///no-drive").is_err());
            assert!(p("file:///C:/a%5Cb").is_err());
        } else {
            assert_eq!(
                p("file:///a%20b/c.html").unwrap(),
                PathBuf::from("/a b/c.html")
            );
            assert!(p("file://server/x").is_err());
        }
        assert!(p("file:///C:/a%2Fb").is_err());
        assert!(p("file:///C:/%FF").is_err());
    }

    #[test]
    fn content_types() {
        assert_eq!(
            content_type_for(std::path::Path::new("a/B.HTML")),
            "text/html"
        );
        assert_eq!(
            content_type_for(std::path::Path::new("x")),
            "application/octet-stream"
        );
    }
}
