//! When the steps of a load happened: what the network service measures for
//! Resource Timing and Navigation Timing.
//! <https://fetch.spec.whatwg.org/#fetch-timing-info>
//!
//! Times are microseconds of Unix time (0: the step did not happen or is
//! not exposed), so they mean the same in every process; the page turns
//! them into times since its own time origin.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// The current Unix time in microseconds.
pub fn unix_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
}

/// Where a response came from
/// (<https://fetch.spec.whatwg.org/#concept-response-cache-state>).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheState {
    /// The network.
    #[default]
    Network,
    /// The HTTP cache, without asking the server.
    Local,
    /// The HTTP cache, after the server said it is still good.
    Validated,
}

/// The connection a request used
/// (<https://fetch.spec.whatwg.org/#connection-timing-info>).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionTiming {
    /// The name lookup started.
    pub lookup_start: u64,
    /// The name lookup ended.
    pub lookup_end: u64,
    /// Connecting started.
    pub connect_start: u64,
    /// The TLS handshake started (0: none).
    pub secure_start: u64,
    /// The connection, with its TLS session, was there.
    pub connect_end: u64,
}

impl ConnectionTiming {
    /// The times as a request that was ready at `since` may see them: a
    /// connection made before it took no time.
    /// <https://fetch.spec.whatwg.org/#clamp-and-coarsen-connection-timing-info>
    pub fn clamped(self, since: u64) -> ConnectionTiming {
        let secure = self.secure_start != 0;
        if self.connect_start < since {
            return ConnectionTiming {
                lookup_start: since,
                lookup_end: since,
                connect_start: since,
                secure_start: if secure { since } else { 0 },
                connect_end: since,
            };
        }
        // (No lookup, as for an address: it took no time.)
        let lookup_start = match self.lookup_start {
            0 => self.connect_start,
            t => t.max(since),
        };
        let lookup_end = match self.lookup_end {
            0 => self.connect_start,
            t => t.max(lookup_start),
        };
        ConnectionTiming {
            lookup_start,
            lookup_end,
            connect_start: self.connect_start.max(lookup_end),
            secure_start: if secure {
                self.secure_start.max(self.connect_start)
            } else {
                0
            },
            connect_end: self.connect_end.max(self.connect_start),
        }
    }
}

/// The steps of a load and what is known of its response.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadTiming {
    /// The URL that was asked for (before redirects).
    pub url: String,
    /// The load started.
    pub start: u64,
    /// The first redirect was requested.
    pub redirect_start: u64,
    /// The last redirect was received.
    pub redirect_end: u64,
    /// How many redirects there were.
    pub redirects: u32,
    /// The request went to a service worker.
    pub worker_start: u64,
    /// The final URL was requested (from the cache, or the network).
    pub fetch_start: u64,
    /// The connection.
    pub connection: ConnectionTiming,
    /// The request was sent.
    pub request_start: u64,
    /// The response started to arrive.
    pub response_start: u64,
    /// The response was there, or the load failed.
    pub response_end: u64,
    /// The ALPN id of the protocol (`http/1.1`, `h2`).
    pub protocol: String,
    /// Where the response came from.
    pub cache: CacheState,
    /// The response's status (0: not exposed).
    pub status: u16,
    /// The size of the body as it was sent.
    pub encoded_size: u64,
    /// The size of the body.
    pub decoded_size: u64,
    /// `Content-Type`.
    pub content_type: String,
    /// `Content-Encoding`.
    pub content_encoding: String,
    /// `Server-Timing`.
    pub server_timing: String,
    /// The page that asked may see the steps (`Timing-Allow-Origin`).
    /// <https://fetch.spec.whatwg.org/#concept-tao-check>
    pub allowed: bool,
    /// No other origin was involved: the page that asked may know what the
    /// response was. (Only navigations need to say: the service keeps it
    /// from others.)
    pub same_origin: bool,
    /// The document of a navigation may know of the redirects.
    pub redirects_allowed: bool,
}

impl LoadTiming {
    /// A load of `url` that starts now.
    pub fn begin(url: &str) -> LoadTiming {
        let now = unix_us();
        LoadTiming {
            url: url.to_owned(),
            start: now,
            fetch_start: now,
            ..LoadTiming::default()
        }
    }

    /// What may be known of the steps when the page may not see them
    /// (<https://fetch.spec.whatwg.org/#create-an-opaque-timing-info>).
    pub fn hide_steps(&mut self) {
        *self = LoadTiming {
            fetch_start: self.start,
            cache: CacheState::Network,
            allowed: false,
            url: std::mem::take(&mut self.url),
            content_type: std::mem::take(&mut self.content_type),
            start: self.start,
            response_end: self.response_end,
            status: self.status,
            encoded_size: self.encoded_size,
            decoded_size: self.decoded_size,
            same_origin: self.same_origin,
            redirects_allowed: self.redirects_allowed,
            redirects: self.redirects,
            ..LoadTiming::default()
        };
    }

    /// Hides what the response was.
    pub fn hide_response(&mut self) {
        self.status = 0;
        self.encoded_size = 0;
        self.decoded_size = 0;
        self.content_type.clear();
        self.content_encoding.clear();
    }

    /// The load failed, now.
    pub fn failed(mut self) -> LoadTiming {
        self.response_end = unix_us();
        self.hide_steps();
        self.hide_response();
        self
    }

    /// The load was asked for at `start`, before the service heard of it.
    pub fn asked_at(mut self, start: u64) -> LoadTiming {
        if start < self.start {
            for t in [&mut self.fetch_start, &mut self.redirect_start] {
                if *t == self.start {
                    *t = start;
                }
            }
            self.start = start;
        }
        self
    }

    /// Moves every step so that the load started at `start`.
    pub fn starting_at(mut self, start: u64) -> LoadTiming {
        let from = self.start;
        let c = &mut self.connection;
        for t in [
            &mut self.start,
            &mut self.redirect_start,
            &mut self.redirect_end,
            &mut self.worker_start,
            &mut self.fetch_start,
            &mut c.lookup_start,
            &mut c.lookup_end,
            &mut c.connect_start,
            &mut c.secure_start,
            &mut c.connect_end,
            &mut self.request_start,
            &mut self.response_start,
            &mut self.response_end,
        ] {
            if *t != 0 {
                *t = t.saturating_sub(from).saturating_add(start);
            }
        }
        self
    }

    /// `transferSize`
    /// (<https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-transfersize>).
    pub fn transfer_size(&self) -> u64 {
        const HEADERS: u64 = 300;
        match self.cache {
            _ if !self.allowed => 0,
            CacheState::Local => 0,
            CacheState::Validated => HEADERS,
            CacheState::Network => self.encoded_size.saturating_add(HEADERS),
        }
    }

    /// `contentType`: the type's essence, the same for all names of a type.
    /// <https://mimesniff.spec.whatwg.org/#minimize-a-supported-mime-type>
    pub fn minimized_type(&self) -> String {
        let essence = self
            .content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let Some((kind, subtype)) = essence.split_once('/') else {
            return String::new();
        };
        if kind.is_empty() || subtype.is_empty() || subtype.contains('/') {
            return String::new();
        }
        match essence.as_str() {
            "application/ecmascript"
            | "application/javascript"
            | "application/x-ecmascript"
            | "application/x-javascript"
            | "text/ecmascript"
            | "text/javascript"
            | "text/javascript1.0"
            | "text/javascript1.1"
            | "text/javascript1.2"
            | "text/javascript1.3"
            | "text/javascript1.4"
            | "text/javascript1.5"
            | "text/jscript"
            | "text/livescript"
            | "text/x-ecmascript"
            | "text/x-javascript" => "text/javascript".into(),
            "text/json" => "application/json".into(),
            "image/svg+xml" => essence,
            "text/xml" | "application/xml" => "application/xml".into(),
            _ if subtype.ends_with("+json") => "application/json".into(),
            _ if subtype.ends_with("+xml") => "application/xml".into(),
            _ if matches!(kind, "image" | "audio" | "video" | "text" | "font")
                || matches!(
                    subtype,
                    "json" | "wasm" | "pdf" | "ogg" | "octet-stream" | "zip" | "gzip"
                ) =>
            {
                essence
            }
            _ => String::new(),
        }
    }

    /// `contentEncoding`: a known coding, `multiple` or `@unknown`.
    pub fn filtered_encoding(&self) -> &'static str {
        let v = self.content_encoding.trim().to_ascii_lowercase();
        match v.as_str() {
            "" => "",
            v if v.contains(',') => "multiple",
            "gzip" | "x-gzip" => "gzip",
            "br" => "br",
            "zstd" => "zstd",
            "deflate" => "deflate",
            "dcb" => "dcb",
            "dcz" => "dcz",
            _ => "@unknown",
        }
    }

    /// The metrics of `Server-Timing`: name, duration (ms), description.
    /// <https://w3c.github.io/server-timing/#the-server-timing-header-field>
    pub fn server_metrics(&self) -> Vec<(String, f64, String)> {
        parse_server_timing(&self.server_timing)
    }
}

/// Splits `s` at `separator`, not within quoted strings.
fn split_quoted(s: &str, separator: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut quoted, mut escaped, mut from) = (false, false, 0);
    for (i, c) in s.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            c if c == separator && !quoted => {
                parts.push(&s[from..i]);
                from = i + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&s[from..]);
    parts
}

fn parse_server_timing(header: &str) -> Vec<(String, f64, String)> {
    let is_token = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c);
    let token = |s: &str| -> String { s.trim().chars().take_while(|&c| is_token(c)).collect() };
    let mut metrics = Vec::new();
    for metric in split_quoted(header, ',') {
        let mut params = split_quoted(metric, ';').into_iter();
        let name = token(params.next().unwrap_or(""));
        if name.is_empty() {
            continue;
        }
        let (mut duration, mut description) = (None, None);
        for p in params {
            let (key, value) = p.split_once('=').unwrap_or((p, ""));
            let value = value.trim_start();
            let value = match value.strip_prefix('"') {
                Some(rest) => {
                    let mut out = String::new();
                    let mut chars = rest.chars();
                    while let Some(c) = chars.next() {
                        match c {
                            '"' => break,
                            '\\' => out.extend(chars.next()),
                            c => out.push(c),
                        }
                    }
                    out
                }
                None => token(value),
            };
            // (The first of each counts.)
            match key.trim().to_ascii_lowercase().as_str() {
                "dur" if duration.is_none() => {
                    duration = Some(value.parse::<f64>().ok().filter(|d| d.is_finite()));
                }
                "desc" if description.is_none() => description = Some(value),
                _ => {}
            }
        }
        metrics.push((
            name,
            duration.flatten().unwrap_or(0.0),
            description.unwrap_or_default(),
        ));
        if metrics.len() >= 256 {
            break;
        }
    }
    metrics
}

/// Whether a response with this `Timing-Allow-Origin` lets `origin`
/// (serialized) see its timing.
pub fn allows_origin(header: Option<&str>, origin: &str) -> bool {
    header.is_some_and(|h| {
        h.split(',')
            .map(str::trim)
            .any(|v| v == "*" || (v == origin && origin != "null"))
    })
}

/// Whether a document at `destination` may know of the redirects of its
/// navigation (their origins and `Timing-Allow-Origin`): all were its own,
/// or each of them allows it.
/// <https://html.spec.whatwg.org/#create-navigation-params-by-fetching>
pub fn redirects_allowed(redirects: &[(String, Option<String>)], destination: &str) -> bool {
    redirects.iter().all(|(o, _)| o == destination)
        || redirects
            .iter()
            .all(|(_, allow)| allows_origin(allow.as_deref(), destination))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_allow_origin() {
        let o = "https://a.test";
        assert!(!allows_origin(None, o));
        assert!(allows_origin(Some("*"), o));
        assert!(allows_origin(Some("https://b.test, https://a.test"), o));
        assert!(!allows_origin(Some("https://a.test *"), o));
        assert!(!allows_origin(Some("HTTPS://A.TEST"), o));
        assert!(!allows_origin(Some("null"), "null"));
    }

    #[test]
    fn documents_know_redirects_of_their_own_or_all_that_allow_it() {
        let hop = |o: &str, a: Option<&str>| (o.to_owned(), a.map(str::to_owned));
        let (a, b) = ("https://a.test", "https://b.test");
        assert!(redirects_allowed(&[], a));
        assert!(redirects_allowed(&[hop(a, None)], a));
        assert!(!redirects_allowed(&[hop(b, None)], a));
        assert!(redirects_allowed(&[hop(b, Some("*"))], a));
        assert!(!redirects_allowed(&[hop(a, None), hop(b, Some("*"))], a));
        assert!(!redirects_allowed(&[hop(a, Some(a))], b));
    }

    #[test]
    fn a_reused_connection_took_no_time() {
        let c = ConnectionTiming {
            lookup_start: 10,
            lookup_end: 20,
            connect_start: 20,
            secure_start: 30,
            connect_end: 50,
        };
        assert_eq!(c.clamped(5), c);
        let reused = c.clamped(60);
        assert_eq!((reused.lookup_start, reused.connect_end), (60, 60));
        assert_eq!(reused.secure_start, 60);
        // An address needs no lookup.
        let direct = ConnectionTiming {
            lookup_start: 0,
            lookup_end: 0,
            secure_start: 0,
            ..c
        };
        let direct = direct.clamped(5);
        assert_eq!((direct.lookup_start, direct.lookup_end), (20, 20));
        assert_eq!(direct.secure_start, 0);
    }

    #[test]
    fn hidden_steps_leave_start_and_end() {
        let mut t = LoadTiming {
            start: 5,
            fetch_start: 7,
            request_start: 9,
            response_end: 20,
            encoded_size: 3,
            protocol: "h2".into(),
            allowed: true,
            ..LoadTiming::default()
        };
        assert_eq!(t.transfer_size(), 303);
        let moved = t.clone().starting_at(105);
        assert_eq!((moved.fetch_start, moved.redirect_start), (107, 0));
        t.hide_steps();
        assert_eq!((t.start, t.fetch_start, t.response_end), (5, 5, 20));
        assert_eq!((t.request_start, t.protocol.as_str()), (0, ""));
        assert_eq!((t.transfer_size(), t.encoded_size), (0, 3));
    }

    #[test]
    fn server_timing_metrics() {
        let m = parse_server_timing(
            "miss, db;dur=53.2, app;desc=\"a, \\\"b\\\"\";dur=47;dur=1, ;x, cache;desc=hit;dur=x",
        );
        let names: Vec<&str> = m.iter().map(|m| m.0.as_str()).collect();
        assert_eq!(names, ["miss", "db", "app", "cache"]);
        assert_eq!(m[1].1, 53.2);
        assert_eq!((m[2].1, m[2].2.as_str()), (47.0, "a, \"b\""));
        assert_eq!((m[3].1, m[3].2.as_str()), (0.0, "hit"));
    }

    #[test]
    fn types_and_encodings_are_reduced() {
        let t = |content_type: &str, content_encoding: &str| LoadTiming {
            content_type: content_type.into(),
            content_encoding: content_encoding.into(),
            ..LoadTiming::default()
        };
        assert_eq!(t("text/html; charset=x", "").minimized_type(), "text/html");
        assert_eq!(
            t("application/x-javascript", "").minimized_type(),
            "text/javascript"
        );
        assert_eq!(
            t("application/ld+json", "").minimized_type(),
            "application/json"
        );
        assert_eq!(t("image/svg+xml", "").minimized_type(), "image/svg+xml");
        assert_eq!(t("nonsense", "").minimized_type(), "");
        assert_eq!(t("", "GZip ").filtered_encoding(), "gzip");
        assert_eq!(t("", "gzip, br").filtered_encoding(), "multiple");
        assert_eq!(t("", "mine").filtered_encoding(), "@unknown");
    }
}
