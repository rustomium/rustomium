//! Omnibox input → URL ("URL fixup").
//!
//! - Absolute URLs with a scheme we handle are used as typed.
//! - Local paths (`C:\x.html`, `/home/x.html`, `./x.html`, or an existing
//!   relative path) become `file:` URLs.
//! - Host-like input (`example.com`, `localhost:8080/x`, `192.168.1.1`)
//!   gets `https://` (or `http://` for localhost and IP addresses).
//! - Anything else is a search with the configured provider.

use std::path::{Path, PathBuf};

use rustomium_url::Url;
use rustomium_url::form_urlencoded;

/// The default search provider (UI-022 adds a first-run choice later).
pub(crate) const DEFAULT_SEARCH_TEMPLATE: &str = "https://duckduckgo.com/?q=%s";

/// Schemes that are navigated to as typed.
const KNOWN_SCHEMES: [&str; 6] = ["http", "https", "file", "about", "data", "rustomium"];

/// Builds the search URL for `query` from a template containing `%s`.
pub(crate) fn search_url(template: &str, query: &str) -> String {
    let encoded = form_urlencoded::serialize([("q", query)]);
    let encoded = encoded.strip_prefix("q=").unwrap_or(&encoded);
    if template.contains("%s") {
        template.replace("%s", encoded)
    } else {
        format!("{template}{encoded}")
    }
}

/// Converts a local path to a `file:` URL.
pub(crate) fn path_to_file_url(path: &Path) -> Option<String> {
    let s = path.to_string_lossy().replace('\\', "/");
    let s = s.strip_prefix("//?/").unwrap_or(&s).to_owned();
    let url = if let Some(unc) = s.strip_prefix("//") {
        format!("file://{unc}")
    } else if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    };
    Url::parse(&url).ok().map(|u| u.href())
}

fn looks_like_windows_path(s: &str) -> bool {
    let b = s.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
        || s.starts_with("\\\\")
}

fn is_ipv4(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() == 4
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.parse::<u8>().is_ok())
}

/// Whether `input` (no scheme, no spaces) looks like a host with an optional
/// port and path.
fn host_like(input: &str) -> Option<bool> {
    let end = input.find(['/', '?', '#']).unwrap_or(input.len());
    let authority = &input[..end];
    let host = match authority.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => h,
        Some((_, _)) => return None,
        None => authority,
    };
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    if host.eq_ignore_ascii_case("localhost") || is_ipv4(host) {
        return Some(true);
    }
    if host.starts_with('[') && host.ends_with(']') {
        return Some(true);
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 || labels.iter().any(|l| l.is_empty()) {
        return None;
    }
    let tld = labels.last().copied().unwrap_or("");
    // Common file extensions are not top-level domains.
    const NOT_TLDS: [&str; 14] = [
        "html", "htm", "txt", "md", "pdf", "png", "jpg", "jpeg", "gif", "css", "js", "json", "rs",
        "exe",
    ];
    if NOT_TLDS.iter().any(|t| tld.eq_ignore_ascii_case(t)) {
        return None;
    }
    let valid_label =
        |l: &str| l.chars().all(|c| c.is_alphanumeric() || c == '-') && !l.starts_with('-');
    if tld.chars().count() >= 2
        && tld.chars().all(char::is_alphabetic)
        && labels.iter().all(|l| valid_label(l))
    {
        return Some(false);
    }
    // Punycode TLDs (xn--…).
    if tld.starts_with("xn--") && labels.iter().all(|l| valid_label(l)) {
        return Some(false);
    }
    None
}

/// Whether `input` is a `data:` URL: the scheme, then a media type
/// without whitespace up to the comma.
fn is_data_url(input: &str) -> bool {
    input
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("data:"))
        && input
            .split_once(',')
            .is_some_and(|(head, _)| !head.contains(char::is_whitespace))
}

/// Turns omnibox input into a URL to navigate to. `cwd` resolves relative
/// paths (command line); `None` disables relative path lookup.
pub(crate) fn fixup(input: &str, search_template: &str, cwd: Option<&Path>) -> Option<String> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }
    if looks_like_windows_path(input) || (input.starts_with('/') && !input.starts_with("//")) {
        return path_to_file_url(Path::new(input));
    }
    if let Some(cwd) = cwd {
        let candidate: PathBuf = cwd.join(input);
        if (input.starts_with("./")
            || input.starts_with(".\\")
            || input.starts_with("..")
            || candidate.is_file())
            && let Ok(abs) = std::path::absolute(&candidate)
        {
            return path_to_file_url(&abs);
        }
    }
    // A `data:` URL keeps the spaces of its data (`data:text/html,<p
    // id=a>`); its media type has none (`data: x` is a search).
    if is_data_url(input)
        && let Ok(url) = Url::parse(input)
    {
        return Some(url.href());
    }
    if !input.contains(char::is_whitespace) {
        if let Ok(url) = Url::parse(input)
            && KNOWN_SCHEMES.contains(&url.scheme())
        {
            // `localhost:8080` parses with scheme "localhost"; that is not known.
            return Some(url.href());
        }
        if let Some(plain_http) = host_like(input) {
            let scheme = if plain_http { "http" } else { "https" };
            if let Ok(url) = Url::parse(&format!("{scheme}://{input}")) {
                return Some(url.href());
            }
        }
    }
    Some(search_url(search_template, input))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fix(s: &str) -> String {
        fixup(s, DEFAULT_SEARCH_TEMPLATE, None).expect("non-empty")
    }

    #[test]
    fn urls_and_hosts() {
        assert_eq!(fix("https://example.com"), "https://example.com/");
        assert_eq!(fix("example.com"), "https://example.com/");
        assert_eq!(
            fix("  en.wikipedia.org/wiki/Rust  "),
            "https://en.wikipedia.org/wiki/Rust"
        );
        assert_eq!(fix("localhost:8080/x"), "http://localhost:8080/x");
        assert_eq!(fix("192.168.1.1"), "http://192.168.1.1/");
        assert_eq!(fix("about:blank"), "about:blank");
        assert_eq!(fix("rustomium://newtab"), "rustomium://newtab");
        assert_eq!(fix("HTTP://EXAMPLE.COM/A"), "http://example.com/A");
        assert_eq!(fix("news.ycombinator.com"), "https://news.ycombinator.com/");
        assert_eq!(
            fix("data:text/html,<p id=a>x  y</p>"),
            "data:text/html,<p id=a>x  y</p>"
        );
        assert_eq!(fix("DATA:,a b"), "data:,a b");
    }

    #[test]
    fn searches() {
        assert_eq!(
            fix("rust programming"),
            "https://duckduckgo.com/?q=rust+programming"
        );
        assert_eq!(fix("rust"), "https://duckduckgo.com/?q=rust");
        assert_eq!(
            fix("what is 1+1?"),
            "https://duckduckgo.com/?q=what+is+1%2B1%3F"
        );
        assert_eq!(fix("foo.bar baz"), "https://duckduckgo.com/?q=foo.bar+baz");
        assert_eq!(fix("v1.2"), "https://duckduckgo.com/?q=v1.2");
        assert_eq!(
            fix("data: the new oil, really"),
            "https://duckduckgo.com/?q=data%3A+the+new+oil%2C+really"
        );
        assert_eq!(
            fix("javascript:alert(1)"),
            "https://duckduckgo.com/?q=javascript%3Aalert%281%29"
        );
        assert_eq!(
            fixup("cats", "https://search.example/?query=%s&x=1", None).as_deref(),
            Some("https://search.example/?query=cats&x=1")
        );
        assert_eq!(fixup("   ", DEFAULT_SEARCH_TEMPLATE, None), None);
    }

    #[test]
    fn paths() {
        if cfg!(windows) {
            assert_eq!(fix(r"C:\pages\a b.html"), "file:///C:/pages/a%20b.html");
            assert_eq!(fix("C:/x.html"), "file:///C:/x.html");
        } else {
            assert_eq!(fix("/tmp/a b.html"), "file:///tmp/a%20b.html");
        }
        let dir = std::env::temp_dir().join(format!("rustomium-fixup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join("page.html"), "x").expect("write");
        let url = fixup("page.html", DEFAULT_SEARCH_TEMPLATE, Some(&dir)).expect("url");
        assert!(
            url.starts_with("file:///") && url.ends_with("/page.html"),
            "{url}"
        );
        // Without a cwd, a bare file name is a search (or host-like).
        assert_eq!(fix("page.html"), "https://duckduckgo.com/?q=page.html");
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
