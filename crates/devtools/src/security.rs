//! The checks Chrome's DevTools HTTP handler makes before serving a
//! request, so web pages cannot reach the debugging port:
//!
//! - **Host**: a page on a DNS-rebinding host (`attacker.example`
//!   resolving to 127.0.0.1) sends `Host: attacker.example`. Only IP
//!   literals and `localhost` are served (a missing header is allowed, as
//!   in Chrome: browsers always send one).
//! - **Origin**: a page can open a WebSocket to `ws://127.0.0.1:<port>`
//!   (WebSockets are not subject to CORS), but the browser then sends its
//!   `Origin`. Upgrades carrying an `Origin` are rejected unless it was
//!   allowed with `--remote-allow-origins` (`*` allows all). Clients that
//!   are not browsers (Puppeteer, Playwright, curl) send no `Origin`.
//!   Chrome's own frontend, opened from `devtools://devtools/…`, sends
//!   `Origin: devtools://devtools`, which no web page can claim; it is
//!   allowed by default.
//! - `/json/new` must be a `PUT` (as in Chrome 111+), so a page cannot
//!   open tabs with a simple cross-site `GET` (an `<img>`).

use std::net::IpAddr;

/// The origins of Chrome's built-in DevTools frontend.
const BUILTIN_ORIGINS: &[&str] = &["devtools://devtools"];

/// Whether a request with this `Host` header value may be served.
pub fn host_allowed(host: Option<&str>) -> bool {
    let Some(host) = host.map(str::trim) else {
        return true;
    };
    let name = strip_port(host);
    if name.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let bare = name
        .strip_prefix('[')
        .and_then(|n| n.strip_suffix(']'))
        .unwrap_or(name);
    bare.parse::<IpAddr>().is_ok()
}

/// `host[:port]` or `[v6]:port` without the port.
fn strip_port(host: &str) -> &str {
    if host.starts_with('[') {
        return match host.find(']') {
            Some(i) => &host[..=i],
            None => host,
        };
    }
    match host.rsplit_once(':') {
        // A bare IPv6 address has several colons: no port then.
        Some((name, port)) if !name.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) => {
            name
        }
        _ => host,
    }
}

/// The origins allowed by `--remote-allow-origins` (comma-separated, `*`
/// for all).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AllowedOrigins {
    any: bool,
    list: Vec<String>,
}

impl AllowedOrigins {
    /// Parses the flag's value.
    pub fn parse(value: &str) -> AllowedOrigins {
        let mut out = AllowedOrigins::default();
        for item in value.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if item == "*" {
                out.any = true;
            } else {
                out.list
                    .push(item.trim_end_matches('/').to_ascii_lowercase());
            }
        }
        out
    }

    /// Whether a request with this `Origin` header may be served.
    pub fn allows(&self, origin: Option<&str>) -> bool {
        let Some(origin) = origin.map(str::trim) else {
            return true;
        };
        if self.any {
            return true;
        }
        let origin = origin.trim_end_matches('/').to_ascii_lowercase();
        BUILTIN_ORIGINS.contains(&origin.as_str()) || self.list.contains(&origin)
    }
}

/// Whether `address` may be listened on: loopback only (the protocol
/// gives full control over the browser and has no authentication).
pub fn listen_address_allowed(address: IpAddr) -> bool {
    address.is_loopback()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        for ok in [
            None,
            Some("127.0.0.1:9222"),
            Some("localhost:9222"),
            Some("LOCALHOST"),
            Some("[::1]:9222"),
            Some("::1"),
            Some("192.168.1.5"),
        ] {
            assert!(host_allowed(ok), "{ok:?}");
        }
        for bad in [
            Some("attacker.example"),
            Some("attacker.example:9222"),
            Some("localhost.attacker.example"),
            Some("127.0.0.1.nip.io:9222"),
            Some(""),
            Some("[::1"),
        ] {
            assert!(!host_allowed(bad), "{bad:?}");
        }
    }

    #[test]
    fn origins() {
        let none = AllowedOrigins::default();
        assert!(none.allows(None));
        assert!(none.allows(Some("devtools://devtools")));
        assert!(!none.allows(Some("https://evil.example")));
        assert!(!none.allows(Some("null")));
        assert!(!none.allows(Some("http://127.0.0.1:9222")));
        let some = AllowedOrigins::parse("http://localhost:3000, https://a.example/");
        assert!(some.allows(Some("http://localhost:3000")));
        assert!(some.allows(Some("HTTPS://A.EXAMPLE")));
        assert!(!some.allows(Some("https://b.example")));
        assert!(AllowedOrigins::parse("*").allows(Some("https://evil.example")));
    }

    #[test]
    fn listen_addresses() {
        assert!(listen_address_allowed("127.0.0.1".parse().unwrap()));
        assert!(listen_address_allowed("::1".parse().unwrap()));
        assert!(!listen_address_allowed("0.0.0.0".parse().unwrap()));
        assert!(!listen_address_allowed("192.168.1.5".parse().unwrap()));
    }
}
