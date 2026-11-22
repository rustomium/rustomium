//! The HTTP cache (RFC 9111, NET-003): a private cache owned by the network
//! service, with the Fetch Standard's cache modes.
//!
//! **Where the bytes live (D-16).** The network service is sandboxed and
//! never touches the disk. The cache it owns has two tiers:
//!
//! - a **memory tier** in the service ([`MemoryCache`], LRU by bytes), the
//!   whole cache for private sessions and a hot front otherwise;
//! - a **persistent tier brokered by the browser**: on a memory miss the
//!   service asks the browser on its control connection
//!   ([`FromNetwork::HttpCacheLookup`](crate::FromNetwork::HttpCacheLookup),
//!   answered with [`ToNetwork::HttpCacheEntry`](crate::ToNetwork::HttpCacheEntry)),
//!   and sends new and updated entries there
//!   ([`FromNetwork::HttpCacheStore`](crate::FromNetwork::HttpCacheStore) /
//!   `HttpCacheRemove`). The browser keeps them in the profile
//!   (`rustomium_storage::http_cache_store`: SQLite, LRU eviction, size
//!   limit, clearing by time range). The sandbox policy is unchanged: the
//!   service still has no file system access at all, and a compromised
//!   service can only write cache entries, which it could forge as
//!   responses anyway.
//!
//! **Keys and partitioning (PRIV-002).** Every entry is keyed by the
//! top-level site, the frame (request origin's) site and the URL without
//! fragment ([`cache_key`]). For renderer connections the top-level site is
//! the connection's site lock, never what the renderer claims; browser
//! navigations use the site of their own URL. Documents with opaque
//! origins (`data:`, sandboxed) and `file:` documents do not use the cache.
//!
//! **Semantics.** Storing ([`is_storable`]): `GET` responses with a final
//! status, no `no-store` (request or response), no `Vary: *`, with explicit
//! freshness, a validator or a heuristically cacheable status;
//! `Set-Cookie` is never stored and bodies are stored decoded. `private`
//! is fine (this is a private cache) and `s-maxage` is ignored.
//! Freshness ([`freshness_lifetime`], [`current_age`]): `max-age`, then
//! `Expires` − `Date`, then the 10 % heuristic on `Last-Modified` (capped
//! at a week) for heuristically cacheable statuses. Validation:
//! `If-None-Match` from `ETag`, `If-Modified-Since` from `Last-Modified`;
//! a `304` updates the stored headers ([`merge_not_modified`]). `no-cache`
//! (response) and `must-revalidate` force validation when stale or
//! always; `immutable` fresh responses are not revalidated by requests
//! with `Cache-Control: max-age=0` (reloads). `Vary` is honoured by
//! comparing the request header values stored with the entry. Unsafe
//! methods invalidate the URL's entry.
//!
//! **Cache modes** ([`CacheMode`], <https://fetch.spec.whatwg.org/#concept-request-cache-mode>):
//! `default`, `no-store`, `reload`, `no-cache`, `force-cache`,
//! `only-if-cached`; request `Cache-Control` / `Pragma` directives map onto
//! them. A request with author conditional headers bypasses the cache.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::headers::Headers;

/// <https://fetch.spec.whatwg.org/#concept-request-cache-mode>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CacheMode {
    /// Use fresh responses, validate stale ones, store new ones.
    #[default]
    Default,
    /// Neither use nor update the cache.
    NoStore,
    /// Go to the network, store the response.
    Reload,
    /// Always validate a stored response (conditional request).
    NoCache,
    /// Use any stored response, fresh or stale; else the network.
    ForceCache,
    /// Use any stored response; else fail (no network).
    OnlyIfCached,
}

impl CacheMode {
    /// Parses a Fetch `RequestCache` value (`"no-store"`, …).
    pub fn parse(s: &str) -> Option<CacheMode> {
        Some(match s {
            "default" => CacheMode::Default,
            "no-store" => CacheMode::NoStore,
            "reload" => CacheMode::Reload,
            "no-cache" => CacheMode::NoCache,
            "force-cache" => CacheMode::ForceCache,
            "only-if-cached" => CacheMode::OnlyIfCached,
            _ => return None,
        })
    }
}

/// A stored response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedResponse {
    /// The URL the response is for (without fragment).
    pub url: String,
    /// Status.
    pub status: u16,
    /// Reason phrase.
    pub status_text: String,
    /// Response headers (no `Set-Cookie`; `Content-Encoding` removed since
    /// the body is stored decoded).
    pub headers: Headers,
    /// `HTTP/1.1`, `HTTP/2`.
    pub http_version: String,
    /// The decoded body.
    pub body: Vec<u8>,
    /// When the request was sent (ms since the epoch).
    pub request_time_ms: i64,
    /// When the response arrived (ms since the epoch).
    pub response_time_ms: i64,
    /// The request header values selected by `Vary` (lower-case names).
    pub vary: Vec<(String, Option<String>)>,
}

/// Largest body stored in the cache.
pub const MAX_ENTRY_BODY: usize = 16 * 1024 * 1024;
/// Default size of the persistent cache.
pub const DEFAULT_DISK_CACHE_BYTES: u64 = 512 * 1024 * 1024;
/// Default size of the memory tier (and of a private session's cache).
pub const DEFAULT_MEMORY_CACHE_BYTES: u64 = 64 * 1024 * 1024;

impl CachedResponse {
    /// Approximate bytes used (body, headers, URL).
    pub fn size(&self) -> u64 {
        (self.body.len() + self.headers.byte_size() + self.url.len() + 64) as u64
    }

    /// Checks an entry that crossed a process boundary or came from disk.
    pub fn is_sane(&self) -> bool {
        self.body.len() <= MAX_ENTRY_BODY
            && self.url.len() <= crate::protocol::MAX_URL_LENGTH
            && (100..=599).contains(&self.status)
            && self.headers.len() <= 512
            && self.vary.len() <= 64
            && self.status_text.len() <= 1024
            && self.http_version.len() <= 16
    }
}

/// Milliseconds since the epoch.
pub fn now_ms() -> i64 {
    to_ms(SystemTime::now())
}

fn to_ms(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(i64::MAX as u128) as i64)
}

/// Parses an HTTP-date (IMF-fixdate, RFC 850 and asctime forms) to ms.
pub fn parse_http_date(s: &str) -> Option<i64> {
    crate::cookies::parse_cookie_date(s).map(to_ms)
}

/// The cache key: partition (top-level site, frame site) and URL without
/// fragment.
pub fn cache_key(top_site: &str, frame_site: &str, url: &str) -> String {
    let url = url.split('#').next().unwrap_or(url);
    format!("{top_site} {frame_site} {url}")
}

/// Parsed `Cache-Control` directives (response or request).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheControl {
    /// `no-store`.
    pub no_store: bool,
    /// `no-cache` (with or without field names: treated as unqualified).
    pub no_cache: bool,
    /// `private`.
    pub private: bool,
    /// `public`.
    pub public: bool,
    /// `max-age`.
    pub max_age: Option<u64>,
    /// `s-maxage` (ignored by this private cache).
    pub s_maxage: Option<u64>,
    /// `must-revalidate`.
    pub must_revalidate: bool,
    /// `immutable` (RFC 8246).
    pub immutable: bool,
    /// `only-if-cached` (request).
    pub only_if_cached: bool,
    /// `max-stale` (request; `Some(u64::MAX)` without a value).
    pub max_stale: Option<u64>,
    /// `min-fresh` (request).
    pub min_fresh: Option<u64>,
}

impl CacheControl {
    /// Parses all `Cache-Control` headers of `headers`.
    pub fn parse(headers: &Headers) -> CacheControl {
        let mut cc = CacheControl::default();
        let Some(value) = headers.get_combined("cache-control") else {
            return cc;
        };
        for part in split_directives(&value) {
            let (name, arg) = match part.split_once('=') {
                Some((n, a)) => (n.trim(), Some(a.trim().trim_matches('"'))),
                None => (part.trim(), None),
            };
            let seconds = || arg.and_then(|a| a.parse::<u64>().ok());
            match name.to_ascii_lowercase().as_str() {
                "no-store" => cc.no_store = true,
                "no-cache" => cc.no_cache = true,
                "private" => cc.private = true,
                "public" => cc.public = true,
                // A malformed max-age is treated as stale (RFC 9111 §4.2.1).
                "max-age" => cc.max_age = Some(seconds().unwrap_or(0)),
                "s-maxage" => cc.s_maxage = seconds(),
                "must-revalidate" | "proxy-revalidate" => cc.must_revalidate = true,
                "immutable" => cc.immutable = true,
                "only-if-cached" => cc.only_if_cached = true,
                "max-stale" => cc.max_stale = Some(seconds().unwrap_or(u64::MAX)),
                "min-fresh" => cc.min_fresh = seconds(),
                _ => {}
            }
        }
        cc
    }
}

/// Splits a directive list at commas outside quoted strings.
fn split_directives(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut start, mut quoted) = (0, false);
    for (i, c) in s.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ',' if !quoted => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out.into_iter().filter(|p| !p.trim().is_empty()).collect()
}

/// Statuses that may be stored and get heuristic freshness
/// (RFC 9110 §15.1).
pub fn heuristically_cacheable(status: u16) -> bool {
    matches!(
        status,
        200 | 203 | 204 | 206 | 300 | 301 | 308 | 404 | 405 | 410 | 414 | 501
    )
}

/// Whether a response may be stored (RFC 9111 §3).
pub fn is_storable(method: &str, request: &Headers, status: u16, response: &Headers) -> bool {
    if method != "GET" || !(200..=599).contains(&status) || matches!(status, 206 | 304) {
        return false;
    }
    if CacheControl::parse(request).no_store {
        return false;
    }
    let cc = CacheControl::parse(response);
    if cc.no_store {
        return false;
    }
    if let Some(vary) = response.get_combined("vary")
        && vary.split(',').any(|v| {
            let v = v.trim();
            v == "*" || v.eq_ignore_ascii_case("cookie")
        })
    {
        return false;
    }
    let explicit = cc.max_age.is_some() || response.contains("expires") || cc.public;
    let validator = response.contains("etag") || response.contains("last-modified");
    explicit || (heuristically_cacheable(status) && validator)
}

/// The freshness lifetime in ms (RFC 9111 §4.2.1): `max-age`, then
/// `Expires` − `Date`, then a heuristic.
pub fn freshness_lifetime(entry: &CachedResponse) -> i64 {
    let cc = CacheControl::parse(&entry.headers);
    if let Some(age) = cc.max_age {
        return (age.min(i64::MAX as u64 / 1000) as i64) * 1000;
    }
    let date = entry
        .headers
        .get("date")
        .and_then(|d| parse_http_date(&d))
        .unwrap_or(entry.response_time_ms);
    if let Some(expires) = entry.headers.get("expires") {
        // An invalid Expires (e.g. "0") means already expired.
        return parse_http_date(&expires).map_or(0, |e| (e - date).max(0));
    }
    if heuristically_cacheable(entry.status)
        && let Some(lm) = entry
            .headers
            .get("last-modified")
            .and_then(|l| parse_http_date(&l))
    {
        const WEEK: i64 = 7 * 24 * 3_600_000;
        return ((date - lm).max(0) / 10).min(WEEK);
    }
    0
}

/// The current age in ms (RFC 9111 §4.2.3).
pub fn current_age(entry: &CachedResponse, now: i64) -> i64 {
    let date = entry
        .headers
        .get("date")
        .and_then(|d| parse_http_date(&d))
        .unwrap_or(entry.response_time_ms);
    let age_value = entry
        .headers
        .get("age")
        .and_then(|a| a.trim().parse::<i64>().ok())
        .unwrap_or(0)
        .clamp(0, i64::MAX / 2000)
        * 1000;
    let apparent_age = (entry.response_time_ms - date).max(0);
    let response_delay = (entry.response_time_ms - entry.request_time_ms).max(0);
    let corrected_age_value = age_value + response_delay;
    let corrected_initial_age = apparent_age.max(corrected_age_value);
    let resident_time = (now - entry.response_time_ms).max(0);
    corrected_initial_age + resident_time
}

/// Whether `entry` may be used without validation for a request with
/// headers `request` at `now`.
pub fn is_fresh(entry: &CachedResponse, request: &Headers, now: i64) -> bool {
    let response_cc = CacheControl::parse(&entry.headers);
    if response_cc.no_cache {
        return false;
    }
    let lifetime = freshness_lifetime(entry);
    let age = current_age(entry, now);
    let fresh = lifetime > age;
    let request_cc = CacheControl::parse(request);
    if request_cc.no_cache {
        return false;
    }
    if let Some(max_age) = request_cc.max_age {
        // Reloads send max-age=0; immutable fresh responses stay usable.
        if !(response_cc.immutable && fresh) && age > (max_age as i64).saturating_mul(1000) {
            return false;
        }
    }
    if let Some(min_fresh) = request_cc.min_fresh
        && lifetime - age < (min_fresh as i64).saturating_mul(1000)
    {
        return false;
    }
    if fresh {
        return true;
    }
    // Stale: only with the request's max-stale, and never must-revalidate.
    match request_cc.max_stale {
        Some(s) if !response_cc.must_revalidate => {
            age - lifetime <= (s.min(i64::MAX as u64 / 1000) as i64).saturating_mul(1000)
        }
        _ => false,
    }
}

/// Whether `entry` can be validated (has `ETag` or `Last-Modified`).
pub fn has_validator(entry: &CachedResponse) -> bool {
    entry.headers.contains("etag") || entry.headers.contains("last-modified")
}

/// The conditional request headers for validating `entry`.
pub fn conditional_headers(entry: &CachedResponse) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    if let Some(etag) = entry.headers.get_combined("etag") {
        out.push(("if-none-match", etag));
    }
    if let Some(lm) = entry.headers.get("last-modified") {
        out.push(("if-modified-since", lm));
    }
    out
}

/// Whether the request carries author conditional headers (the cache is
/// bypassed, Fetch "HTTP-network-or-cache fetch" step 8.21).
pub fn has_conditional_headers(request: &Headers) -> bool {
    [
        "if-modified-since",
        "if-none-match",
        "if-unmodified-since",
        "if-match",
        "if-range",
    ]
    .iter()
    .any(|h| request.contains(h))
}

/// Headers a `304` must not change (RFC 9111 §3.2).
const NOT_UPDATED: &[&str] = &[
    "content-length",
    "content-encoding",
    "transfer-encoding",
    "content-range",
    "set-cookie",
];

/// Updates a stored response with the headers of a `304 Not Modified`
/// (RFC 9111 §4.3.4) and the new request/response times.
pub fn merge_not_modified(
    entry: &mut CachedResponse,
    response: &Headers,
    request_time_ms: i64,
    response_time_ms: i64,
) {
    let names: Vec<String> = response
        .iter()
        .map(|(n, _)| n.to_owned())
        .filter(|n| !NOT_UPDATED.contains(&n.as_str()))
        .collect();
    for name in &names {
        entry.headers.remove(name);
    }
    for (name, value) in response.iter() {
        if names.iter().any(|n| n == name) {
            entry.headers.append(name, value.to_vec());
        }
    }
    entry.request_time_ms = request_time_ms;
    entry.response_time_ms = response_time_ms;
}

/// The header names listed in `Vary` (lower case).
pub fn vary_names(response: &Headers) -> Vec<String> {
    response
        .get_combined("vary")
        .map(|v| {
            v.split(',')
                .map(|n| n.trim().to_ascii_lowercase())
                .filter(|n| !n.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Whether the request's header values (`value_of(name)`) match the ones
/// stored with `entry` for its `Vary` headers.
pub fn vary_matches(entry: &CachedResponse, value_of: &dyn Fn(&str) -> Option<String>) -> bool {
    entry
        .vary
        .iter()
        .all(|(name, stored)| normalize(value_of(name)) == normalize(stored.clone()))
}

fn normalize(v: Option<String>) -> Option<String> {
    v.map(|s| {
        s.split(',')
            .map(str::trim)
            .collect::<Vec<_>>()
            .join(",")
            .to_ascii_lowercase()
    })
}

/// Prepares response headers for storing: no `Set-Cookie`, no
/// `Content-Encoding` (the body is decoded), the decoded length.
pub fn storable_headers(headers: &Headers, body_len: usize) -> Headers {
    let mut h = headers.clone();
    for name in [
        "set-cookie",
        "set-cookie2",
        "content-encoding",
        "transfer-encoding",
    ] {
        h.remove(name);
    }
    h.set("content-length", body_len.to_string().into_bytes());
    h
}

/// Whether a request with `method` that got `status` invalidates stored
/// responses for its URL (RFC 9111 §4.4).
pub fn invalidates(method: &str, status: u16) -> bool {
    !matches!(method, "GET" | "HEAD" | "OPTIONS" | "TRACE") && (200..400).contains(&status)
}

/// One memory-tier entry.
#[derive(Debug)]
struct Slot {
    entry: CachedResponse,
    size: u64,
    used: u64,
}

/// The memory tier: an LRU map bounded by bytes.
#[derive(Debug)]
pub struct MemoryCache {
    map: HashMap<String, Slot>,
    bytes: u64,
    max_bytes: u64,
    clock: u64,
}

impl MemoryCache {
    /// An empty cache holding at most `max_bytes`.
    pub fn new(max_bytes: u64) -> MemoryCache {
        MemoryCache {
            map: HashMap::new(),
            bytes: 0,
            max_bytes,
            clock: 0,
        }
    }

    /// Bytes in use.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Changes the size limit (evicting as needed).
    pub fn set_max_bytes(&mut self, max_bytes: u64) {
        self.max_bytes = max_bytes;
        self.evict();
    }

    /// The entry for `key` (marks it used).
    pub fn get(&mut self, key: &str) -> Option<CachedResponse> {
        self.clock += 1;
        let clock = self.clock;
        self.map.get_mut(key).map(|s| {
            s.used = clock;
            s.entry.clone()
        })
    }

    /// Stores `entry` under `key` (replacing an older one).
    pub fn put(&mut self, key: String, entry: CachedResponse) {
        let size = entry.size();
        self.remove(&key);
        if size > self.max_bytes / 4 {
            return;
        }
        self.clock += 1;
        self.bytes += size;
        self.map.insert(
            key,
            Slot {
                entry,
                size,
                used: self.clock,
            },
        );
        self.evict();
    }

    /// Removes the entry for `key`.
    pub fn remove(&mut self, key: &str) {
        if let Some(s) = self.map.remove(key) {
            self.bytes -= s.size;
        }
    }

    /// Removes entries stored at or after `since_ms` (`None`: all).
    pub fn clear_since(&mut self, since_ms: Option<i64>) {
        match since_ms {
            None => {
                self.map.clear();
                self.bytes = 0;
            }
            Some(t) => {
                self.map.retain(|_, s| s.entry.response_time_ms < t);
                self.bytes = self.map.values().map(|s| s.size).sum();
            }
        }
    }

    fn evict(&mut self) {
        while self.bytes > self.max_bytes {
            let Some(oldest) = self
                .map
                .iter()
                .min_by_key(|(_, s)| s.used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove(&oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_700_000_000_000;

    fn headers(list: &[(&str, &str)]) -> Headers {
        let mut h = Headers::new();
        for (n, v) in list {
            h.append(n, v.as_bytes());
        }
        h
    }

    fn entry(list: &[(&str, &str)]) -> CachedResponse {
        CachedResponse {
            url: "https://a.example/x".into(),
            status: 200,
            status_text: "OK".into(),
            headers: headers(list),
            http_version: "HTTP/1.1".into(),
            body: b"hello".to_vec(),
            request_time_ms: T0,
            response_time_ms: T0,
            vary: Vec::new(),
        }
    }

    fn http_date(ms: i64) -> String {
        // IMF-fixdate for tests.
        const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        let secs = ms / 1000;
        let days = secs / 86_400;
        let rem = secs % 86_400;
        let z = days + 719_468;
        let era = z / 146_097;
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + i64::from(m <= 2);
        format!(
            "{}, {d:02} {} {y} {:02}:{:02}:{:02} GMT",
            DAYS[(days % 7) as usize],
            MONTHS[(m - 1) as usize],
            rem / 3600,
            rem % 3600 / 60,
            rem % 60
        )
    }

    #[test]
    fn dates_parse() {
        let s = http_date(T0);
        assert_eq!(parse_http_date(&s), Some(T0));
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777_000)
        );
        assert_eq!(
            parse_http_date("Sunday, 06-Nov-94 08:49:37 GMT"),
            Some(784_111_777_000)
        );
        assert_eq!(
            parse_http_date("Sun Nov  6 08:49:37 1994"),
            Some(784_111_777_000)
        );
    }

    #[test]
    fn cache_control_parsing() {
        let cc = CacheControl::parse(&headers(&[
            ("cache-control", "public, max-age=60, s-maxage=600"),
            ("cache-control", "no-cache=\"set-cookie, x\", immutable"),
        ]));
        assert!(cc.public && cc.no_cache && cc.immutable);
        assert_eq!(cc.max_age, Some(60));
        assert_eq!(cc.s_maxage, Some(600));
        let bad = CacheControl::parse(&headers(&[("cache-control", "max-age=abc")]));
        assert_eq!(bad.max_age, Some(0));
    }

    #[test]
    fn freshness_from_max_age_expires_and_heuristic() {
        // max-age wins over Expires; s-maxage is ignored.
        let e = entry(&[
            ("cache-control", "max-age=100, s-maxage=9999"),
            ("expires", &http_date(T0 + 5_000_000)),
        ]);
        assert_eq!(freshness_lifetime(&e), 100_000);
        assert!(is_fresh(&e, &Headers::new(), T0 + 99_000));
        assert!(!is_fresh(&e, &Headers::new(), T0 + 101_000));
        // Expires relative to Date.
        let e = entry(&[
            ("date", &http_date(T0)),
            ("expires", &http_date(T0 + 60_000)),
        ]);
        assert_eq!(freshness_lifetime(&e), 60_000);
        // Invalid Expires: stale.
        assert_eq!(freshness_lifetime(&entry(&[("expires", "0")])), 0);
        // Heuristic: 10 % of Date - Last-Modified.
        let e = entry(&[
            ("date", &http_date(T0)),
            ("last-modified", &http_date(T0 - 1_000_000_000)),
        ]);
        assert_eq!(freshness_lifetime(&e), 100_000_000);
        // Capped at a week.
        let e = entry(&[
            ("date", &http_date(T0)),
            ("last-modified", &http_date(T0 - 1_000_000_000_000)),
        ]);
        assert_eq!(freshness_lifetime(&e), 7 * 24 * 3_600_000);
        // No heuristic for non-heuristically-cacheable statuses.
        let mut e = entry(&[("last-modified", &http_date(T0 - 1_000_000_000))]);
        e.status = 302;
        assert_eq!(freshness_lifetime(&e), 0);
    }

    #[test]
    fn age_accounts_for_age_header_and_delay() {
        let mut e = entry(&[("age", "30"), ("date", &http_date(T0))]);
        e.request_time_ms = T0 - 2_000;
        // corrected = 30 s + 2 s delay; resident 10 s.
        assert_eq!(current_age(&e, T0 + 10_000), 42_000);
    }

    #[test]
    fn no_cache_must_revalidate_and_request_directives() {
        let e = entry(&[("cache-control", "max-age=100, no-cache")]);
        assert!(!is_fresh(&e, &Headers::new(), T0));
        let e = entry(&[("cache-control", "max-age=100")]);
        let reload = headers(&[("cache-control", "max-age=0")]);
        assert!(is_fresh(&e, &Headers::new(), T0 + 1000));
        assert!(!is_fresh(&e, &reload, T0 + 1000));
        assert!(!is_fresh(
            &e,
            &headers(&[("cache-control", "no-cache")]),
            T0
        ));
        // immutable survives a max-age=0 reload while fresh.
        let im = entry(&[("cache-control", "max-age=100, immutable")]);
        assert!(is_fresh(&im, &reload, T0 + 1000));
        assert!(!is_fresh(&im, &reload, T0 + 200_000));
        // max-stale allows stale responses unless must-revalidate.
        let stale_ok = headers(&[("cache-control", "max-stale=60")]);
        assert!(is_fresh(&e, &stale_ok, T0 + 150_000));
        let mr = entry(&[("cache-control", "max-age=100, must-revalidate")]);
        assert!(!is_fresh(&mr, &stale_ok, T0 + 150_000));
        // min-fresh.
        assert!(!is_fresh(
            &e,
            &headers(&[("cache-control", "min-fresh=50")]),
            T0 + 60_000
        ));
    }

    #[test]
    fn storability() {
        let none = Headers::new();
        assert!(is_storable(
            "GET",
            &none,
            200,
            &headers(&[("cache-control", "max-age=10")])
        ));
        assert!(is_storable(
            "GET",
            &none,
            200,
            &headers(&[("etag", "\"a\"")])
        ));
        assert!(is_storable(
            "GET",
            &none,
            200,
            &headers(&[("cache-control", "private, max-age=10")])
        ));
        assert!(!is_storable("GET", &none, 200, &Headers::new()));
        assert!(!is_storable(
            "POST",
            &none,
            200,
            &headers(&[("cache-control", "max-age=10")])
        ));
        assert!(!is_storable(
            "GET",
            &none,
            200,
            &headers(&[("cache-control", "no-store, max-age=10")])
        ));
        assert!(!is_storable(
            "GET",
            &headers(&[("cache-control", "no-store")]),
            200,
            &headers(&[("cache-control", "max-age=10")])
        ));
        assert!(!is_storable(
            "GET",
            &none,
            200,
            &headers(&[("cache-control", "max-age=10"), ("vary", "*")])
        ));
        assert!(!is_storable(
            "GET",
            &none,
            206,
            &headers(&[("cache-control", "max-age=10")])
        ));
        // 302 only with explicit freshness.
        assert!(!is_storable(
            "GET",
            &none,
            302,
            &headers(&[("etag", "\"a\"")])
        ));
        assert!(is_storable(
            "GET",
            &none,
            302,
            &headers(&[("cache-control", "max-age=5")])
        ));
    }

    #[test]
    fn validation_headers_and_304_merge() {
        let mut e = entry(&[
            ("etag", "\"v1\""),
            ("last-modified", "Sun, 06 Nov 1994 08:49:37 GMT"),
            ("content-length", "5"),
            ("x-old", "1"),
        ]);
        assert!(has_validator(&e));
        let c = conditional_headers(&e);
        assert_eq!(c[0], ("if-none-match", "\"v1\"".to_owned()));
        assert_eq!(c[1].0, "if-modified-since");
        merge_not_modified(
            &mut e,
            &headers(&[
                ("etag", "\"v2\""),
                ("cache-control", "max-age=30"),
                ("content-length", "0"),
            ]),
            T0 + 5,
            T0 + 10,
        );
        assert_eq!(e.headers.get("etag").as_deref(), Some("\"v2\""));
        assert_eq!(e.headers.get("content-length").as_deref(), Some("5"));
        assert_eq!(e.headers.get("x-old").as_deref(), Some("1"));
        assert_eq!(e.response_time_ms, T0 + 10);
        assert!(is_fresh(&e, &Headers::new(), T0 + 20_000));
        assert!(has_conditional_headers(&headers(&[(
            "If-None-Match",
            "\"x\""
        )])));
    }

    #[test]
    fn vary_selects_matching_requests() {
        let mut e = entry(&[("vary", "Accept-Language, Accept")]);
        assert_eq!(vary_names(&e.headers), ["accept-language", "accept"]);
        e.vary = vec![
            ("accept-language".into(), Some("en-US, en".into())),
            ("accept".into(), None),
        ];
        let en = |n: &str| (n == "accept-language").then(|| "en-US,en".to_owned());
        let de = |n: &str| (n == "accept-language").then(|| "de".to_owned());
        assert!(vary_matches(&e, &en));
        assert!(!vary_matches(&e, &de));
    }

    #[test]
    fn keys_are_partitioned() {
        let a = cache_key(
            "https://a.example",
            "https://a.example",
            "https://cdn.test/x.js#f",
        );
        let b = cache_key(
            "https://b.example",
            "https://b.example",
            "https://cdn.test/x.js",
        );
        assert_ne!(a, b);
        assert!(a.ends_with("https://cdn.test/x.js"));
    }

    #[test]
    fn memory_cache_evicts_least_recently_used() {
        let mut m = MemoryCache::new(1000);
        let mut e = entry(&[]);
        e.body = vec![0; 150];
        let size = e.size();
        for k in ["a", "b", "c", "d"] {
            m.put(k.into(), e.clone());
        }
        assert_eq!(m.bytes(), 4 * size);
        m.get("a");
        // Adding more evicts "b" (least recently used), not "a".
        m.put("e".into(), e.clone());
        m.put("f".into(), e.clone());
        assert!(m.bytes() <= 1000);
        assert!(m.get("a").is_some());
        assert!(m.get("b").is_none());
        // Too large for the cache: not stored.
        let mut big = entry(&[]);
        big.body = vec![0; 600];
        m.put("big".into(), big);
        assert!(m.get("big").is_none());
        // Clearing by time.
        let mut late = e.clone();
        late.response_time_ms = T0 + 1_000_000;
        m.put("late".into(), late);
        m.clear_since(Some(T0 + 1));
        assert!(m.get("late").is_none());
        assert!(m.get("a").is_some());
        m.clear_since(None);
        assert!(m.is_empty() && m.bytes() == 0);
    }

    #[test]
    fn invalidation_and_storable_headers() {
        assert!(invalidates("POST", 200));
        assert!(!invalidates("POST", 500));
        assert!(!invalidates("GET", 200));
        let h = storable_headers(
            &headers(&[
                ("set-cookie", "a=b"),
                ("content-encoding", "gzip"),
                ("content-length", "20"),
                ("etag", "x"),
            ]),
            100,
        );
        assert!(!h.contains("set-cookie") && !h.contains("content-encoding"));
        assert_eq!(h.get("content-length").as_deref(), Some("100"));
    }
}
