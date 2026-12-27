//! A small in-memory cookie jar.
//!
//! Spec: RFC 6265bis (<https://datatracker.ietf.org/doc/html/draft-ietf-httpbis-rfc6265bis>).
//! Parsing follows §5.6, storage §5.7, retrieval §5.8. A `Domain` attribute
//! naming a public suffix (per the Public Suffix List, [`rustomium_url::psl`])
//! is ignored or rejected as §5.7 step 9 requires.
//!
//! `SameSite` and third-party blocking (NET-004) are enforced by the fetch
//! layer: on a renderer connection cookies are only sent to and stored for
//! URLs of the renderer's locked site (see [`crate::site_lock`]), so every
//! cookie exchange a renderer can cause is same-site and `Strict`, `Lax`
//! and `None` cookies all behave as specified for same-site requests;
//! cross-site requests (third-party subresources, cross-site frames) carry
//! no cookies at all.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustomium_url::{Host, Url};

/// Longest cookie lifetime (400 days, §5.6.1).
const MAX_AGE_CAP: Duration = Duration::from_secs(400 * 24 * 60 * 60);
/// Name plus value may not exceed this (§5.6).
const MAX_NAME_VALUE: usize = 4096;
/// Attribute values longer than this are ignored (§5.6).
const MAX_ATTRIBUTE_VALUE: usize = 1024;
/// Per-domain and total limits; the least recently used cookies are evicted.
const MAX_PER_DOMAIN: usize = 180;
const MAX_TOTAL: usize = 3000;

/// The `SameSite` attribute. <https://datatracker.ietf.org/doc/html/draft-ietf-httpbis-rfc6265bis#section-4.1.2.7>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameSite {
    /// `SameSite=Strict`.
    Strict,
    /// `SameSite=Lax`.
    Lax,
    /// `SameSite=None` (requires `Secure`).
    None,
    /// No (valid) attribute given.
    Default,
}

/// A stored cookie.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cookie {
    /// Name (may be empty).
    pub name: String,
    /// Value.
    pub value: String,
    /// Canonicalized domain.
    pub domain: String,
    /// Only sent to exactly `domain` (no `Domain` attribute was given).
    pub host_only: bool,
    /// Path.
    pub path: String,
    /// Expiry time; `None` for a session cookie.
    pub expires: Option<SystemTime>,
    /// Only sent over secure connections.
    pub secure: bool,
    /// Hidden from scripts.
    pub http_only: bool,
    /// The `SameSite` attribute.
    pub same_site: SameSite,
    /// A `Partitioned` (CHIPS) cookie: the top-level site
    /// (`scheme://registrable-domain`) it was set under; it is only sent
    /// under that top-level site. `None`: an ordinary cookie.
    pub partition: Option<String>,
    creation: SystemTime,
    /// When it was set last (its creation stays that of the first time).
    written: SystemTime,
    last_access: SystemTime,
}

/// How long a cookie without `SameSite` also goes with cross-site `POST`
/// navigations of a tab: sign-ins that answer with a form find the cookies
/// set when they began (the "Lax-allowing-unsafe" mode).
/// <https://datatracker.ietf.org/doc/html/draft-ietf-httpbis-rfc6265bis#section-5.6.7.2>
pub const LAX_POST_AGE: Duration = Duration::from_secs(120);

/// How far a request is from the site of its cookies, for `SameSite`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Distance {
    /// Its own site asks: every cookie.
    #[default]
    SameSite,
    /// Another site navigated the tab here: no `Strict` cookies.
    TopLevel,
    /// The same with a method that changes something (`POST`): `None`, and
    /// those without the attribute that are not older than [`LAX_POST_AGE`].
    TopLevelUnsafe,
    /// Another site has it in a frame, or navigated that: `None` only.
    CrossSite,
}

/// The context a cookie is read or written in: the site of the top-level
/// document and whether the request (or document) is a third party of it
/// (an out-of-process iframe of another site, D-26).
///
/// Third parties only get `Partitioned` cookies (CHIPS), in the partition
/// of the top-level site; their ordinary cookies stay blocked. First
/// parties get their ordinary cookies and the partitioned ones of their own
/// top-level site.
///
/// <https://developer.mozilla.org/en-US/docs/Web/Privacy/Guides/Privacy_sandbox/Partitioned_cookies>
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CookieContext {
    /// The top-level site (`None`: the site of the URL itself).
    pub top_site: Option<String>,
    /// The request is a third party of the top-level site.
    pub third_party: bool,
    /// Who asks, for `SameSite`.
    pub distance: Distance,
}

impl CookieContext {
    /// A third party under `top_site`.
    pub fn third_party(top_site: impl Into<String>) -> CookieContext {
        CookieContext {
            top_site: Some(top_site.into()),
            third_party: true,
            distance: Distance::SameSite,
        }
    }

    /// The partition key for `url` in this context.
    fn key(&self, url: &Url) -> Option<String> {
        self.top_site
            .clone()
            .or_else(|| url.origin().site().map(|s| s.to_string()))
    }
}

/// Which API stores or reads cookies (`HttpOnly` cookies are hidden from scripts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CookieSource {
    /// HTTP `Set-Cookie` / `Cookie` headers.
    Http,
    /// `document.cookie` and similar script APIs.
    Script,
}

/// An in-memory cookie store (persisted by the browser through
/// [`PersistentCookie`] snapshots, see `cookie_persist.rs`).
#[derive(Debug, Default, Clone)]
pub struct CookieJar {
    cookies: Vec<Cookie>,
    /// Cookies were added, changed or removed since the last snapshot.
    dirty: bool,
}

#[path = "cookie_persist.rs"]
mod persist;
pub use persist::PersistentCookie;

/// Whether `url` is potentially trustworthy: `https:`/`wss:` or a loopback
/// host (`Secure` cookies and client hints).
pub(crate) fn is_secure_scheme(url: &Url) -> bool {
    if matches!(url.scheme(), "https" | "wss") {
        return true;
    }
    // Loopback hosts are potentially trustworthy: `Secure` cookies work on
    // `http://localhost` as in Chrome and Firefox.
    let host = url.hostname().to_ascii_lowercase();
    matches!(url.scheme(), "http" | "ws")
        && (host == "localhost"
            || host.ends_with(".localhost")
            || host
                .parse::<std::net::Ipv4Addr>()
                .is_ok_and(|a| a.is_loopback())
            || host == "[::1]")
}

/// The request host as a cookie domain, or `None` for hostless URLs.
fn canonical_host(url: &Url) -> Option<(String, bool)> {
    match url.host()? {
        Host::Domain(d) => Some((d.clone(), false)),
        Host::Ipv4(_) | Host::Ipv6(_) => Some((url.hostname(), true)),
        Host::Opaque(_) | Host::Empty => None,
    }
}

/// <https://datatracker.ietf.org/doc/html/draft-ietf-httpbis-rfc6265bis#section-5.1.3>
fn domain_matches(host: &str, host_is_ip: bool, domain: &str) -> bool {
    host == domain
        || (!host_is_ip
            && host.len() > domain.len()
            && host.ends_with(domain)
            && host.as_bytes()[host.len() - domain.len() - 1] == b'.')
}

/// <https://datatracker.ietf.org/doc/html/draft-ietf-httpbis-rfc6265bis#section-5.1.4>
fn default_path(url: &Url) -> String {
    let path = url.pathname();
    if !path.starts_with('/') {
        return "/".into();
    }
    match path.rfind('/') {
        Some(0) | None => "/".into(),
        Some(i) => path[..i].to_owned(),
    }
}

/// <https://datatracker.ietf.org/doc/html/draft-ietf-httpbis-rfc6265bis#section-5.1.4>
fn path_matches(request_path: &str, cookie_path: &str) -> bool {
    request_path == cookie_path
        || (request_path.starts_with(cookie_path)
            && (cookie_path.ends_with('/')
                || request_path.as_bytes().get(cookie_path.len()) == Some(&b'/')))
}

/// Parses a cookie date. <https://datatracker.ietf.org/doc/html/draft-ietf-httpbis-rfc6265bis#section-5.1.1>
pub fn parse_cookie_date(input: &str) -> Option<SystemTime> {
    let is_delimiter = |c: char| matches!(c, '\t' | '\u{20}'..='\u{2F}' | '\u{3B}'..='\u{40}' | '\u{5B}'..='\u{60}' | '\u{7B}'..='\u{7E}');
    let (mut time, mut day, mut month, mut year) = (None, None, None, None);
    for token in input.split(is_delimiter).filter(|t| !t.is_empty()) {
        if time.is_none()
            && let Some(t) = parse_time(token)
        {
            time = Some(t);
        } else if day.is_none()
            && let Some(d) = leading_digits(token, 1, 2)
        {
            day = Some(d);
        } else if month.is_none()
            && let Some(m) = parse_month(token)
        {
            month = Some(m);
        } else if year.is_none()
            && let Some(y) = leading_digits(token, 2, 4)
        {
            year = Some(y);
        }
    }
    let (h, mi, s) = time?;
    let (day, month, mut year) = (day?, month?, year?);
    if (70..=99).contains(&year) {
        year += 1900;
    } else if year <= 69 {
        year += 2000;
    }
    if !(1..=31).contains(&day) || year < 1601 || h > 23 || mi > 59 || s > 59 {
        return None;
    }
    let days_in_month = match month {
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if day > days_in_month {
        return None;
    }
    let days = days_from_civil(i64::from(year), i64::from(month), i64::from(day));
    let secs = days * 86_400 + i64::from(h) * 3600 + i64::from(mi) * 60 + i64::from(s);
    if secs >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_secs(secs as u64))
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_secs(secs.unsigned_abs()))
    }
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `min..=max` ASCII digits followed by anything that is not a digit.
fn leading_digits(token: &str, min: usize, max: usize) -> Option<u32> {
    let n = token.bytes().take_while(u8::is_ascii_digit).count();
    if n < min || n > max {
        return None;
    }
    token[..n].parse().ok()
}

fn parse_time(token: &str) -> Option<(u32, u32, u32)> {
    let mut parts = token.splitn(3, ':');
    let h = parts.next()?;
    let m = parts.next()?;
    let s = parts.next()?;
    let full = |p: &str| {
        let n = p.bytes().take_while(u8::is_ascii_digit).count();
        ((1..=2).contains(&n) && n == p.len())
            .then(|| p.parse().ok())
            .flatten()
    };
    Some((full(h)?, full(m)?, leading_digits(s, 1, 2)?))
}

fn parse_month(token: &str) -> Option<u32> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let prefix = token.get(..3)?.to_ascii_lowercase();
    MONTHS
        .iter()
        .position(|m| *m == prefix)
        .map(|i| i as u32 + 1)
}

impl CookieJar {
    /// An empty jar.
    pub fn new() -> CookieJar {
        CookieJar::default()
    }

    /// Number of stored cookies (including expired ones not yet evicted).
    pub fn len(&self) -> usize {
        self.cookies.len()
    }

    /// Whether the jar is empty.
    pub fn is_empty(&self) -> bool {
        self.cookies.is_empty()
    }

    /// Removes all cookies.
    pub fn clear(&mut self) {
        self.dirty |= !self.cookies.is_empty();
        self.cookies.clear();
    }

    /// Iterates over stored cookies.
    pub fn iter(&self) -> impl Iterator<Item = &Cookie> {
        self.cookies.iter()
    }

    /// Parses one `Set-Cookie` value received for `url` and stores it.
    /// Returns whether a cookie was stored (or deleted by expiry).
    ///
    /// <https://datatracker.ietf.org/doc/html/draft-ietf-httpbis-rfc6265bis#section-5.6>
    pub fn set_cookie(
        &mut self,
        url: &Url,
        header: &str,
        source: CookieSource,
        now: SystemTime,
    ) -> bool {
        self.set_cookie_in(url, header, source, now, &CookieContext::default())
    }

    /// [`CookieJar::set_cookie`] in `ctx`: a third party may only store
    /// `Partitioned; Secure` cookies (in the partition of its top-level
    /// site); `Partitioned` cookies of first parties go into their own
    /// site's partition.
    pub fn set_cookie_in(
        &mut self,
        url: &Url,
        header: &str,
        source: CookieSource,
        now: SystemTime,
        ctx: &CookieContext,
    ) -> bool {
        // §5.6 step 1: control characters other than HTAB void the cookie.
        if header.chars().any(|c| c.is_ascii_control() && c != '\t') {
            return false;
        }
        let (pair, attributes) = match header.find(';') {
            Some(i) => (&header[..i], &header[i + 1..]),
            None => (header, ""),
        };
        let (name, value) = match pair.find('=') {
            Some(i) => (&pair[..i], &pair[i + 1..]),
            None => ("", pair),
        };
        let trim = |s: &str| s.trim_matches([' ', '\t']).to_owned();
        let (name, value) = (trim(name), trim(value));
        if (name.is_empty() && value.is_empty()) || name.len() + value.len() > MAX_NAME_VALUE {
            return false;
        }

        let mut expires: Option<SystemTime> = None;
        let mut max_age: Option<SystemTime> = None;
        let mut domain_attr: Option<String> = None;
        let mut path_attr: Option<String> = None;
        let (mut secure, mut http_only, mut same_site) = (false, false, SameSite::Default);
        let mut partitioned = false;
        for av in attributes.split(';') {
            let (k, v) = match av.find('=') {
                Some(i) => (trim(&av[..i]), trim(&av[i + 1..])),
                None => (trim(av), String::new()),
            };
            if v.len() > MAX_ATTRIBUTE_VALUE {
                continue;
            }
            match k.to_ascii_lowercase().as_str() {
                "expires" => {
                    if let Some(t) = parse_cookie_date(&v) {
                        expires = Some(t);
                    }
                }
                "max-age" => {
                    let digits = v.strip_prefix('-').unwrap_or(&v);
                    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                        continue;
                    }
                    let delta: i64 =
                        v.parse()
                            .unwrap_or(if v.starts_with('-') { -1 } else { i64::MAX });
                    max_age = Some(if delta <= 0 {
                        UNIX_EPOCH
                    } else {
                        now + Duration::from_secs(delta as u64).min(MAX_AGE_CAP)
                    });
                }
                "domain" if !v.is_empty() => {
                    domain_attr = Some(v.trim_start_matches('.').to_ascii_lowercase());
                }
                "path" => {
                    path_attr = v.starts_with('/').then_some(v);
                }
                "secure" => secure = true,
                "httponly" => http_only = true,
                "partitioned" => partitioned = true,
                "samesite" => {
                    same_site = match v.to_ascii_lowercase().as_str() {
                        "strict" => SameSite::Strict,
                        "lax" => SameSite::Lax,
                        "none" => SameSite::None,
                        _ => SameSite::Default,
                    };
                }
                _ => {}
            }
        }

        // §5.7: storage model.
        let Some((host, host_is_ip)) = canonical_host(url) else {
            return false;
        };
        let expires = max_age.or(expires).map(|t| t.min(now + MAX_AGE_CAP));
        let (domain, host_only) = match domain_attr {
            Some(d) => {
                let Ok(d) = rustomium_url::domain_to_ascii(&d) else {
                    return false;
                };
                // A public suffix may only name the host itself (§5.7 step 9).
                let public_suffix = !host_is_ip
                    && (!d.contains('.')
                        || rustomium_url::psl::public_suffix(&d).is_some_and(|ps| ps == d));
                if public_suffix {
                    if d == host {
                        (host.clone(), true)
                    } else {
                        return false;
                    }
                } else if !domain_matches(&host, host_is_ip, &d) {
                    return false;
                } else {
                    (d, host_is_ip)
                }
            }
            None => (host.clone(), true),
        };
        let path = path_attr.unwrap_or_else(|| default_path(url));
        if secure && !is_secure_scheme(url) {
            return false;
        }
        if http_only && source == CookieSource::Script {
            return false;
        }
        if !secure
            && !is_secure_scheme(url)
            && self.cookies.iter().any(|c| {
                c.name == name
                    && c.secure
                    && (domain_matches(&c.domain, false, &domain)
                        || domain_matches(&domain, false, &c.domain))
                    && path_matches(&path, &c.path)
            })
        {
            return false;
        }
        if same_site == SameSite::None && !secure {
            return false;
        }
        // (Navigations of a tab may set any.)
        if ctx.distance == Distance::CrossSite && same_site != SameSite::None {
            return false;
        }
        // CHIPS: `Partitioned` needs `Secure`; third parties get nothing
        // else.
        if partitioned && !secure {
            return false;
        }
        if !partitioned && ctx.third_party {
            return false;
        }
        let partition = if partitioned {
            match ctx.key(url) {
                Some(k) => Some(k),
                None => return false,
            }
        } else {
            None
        };
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("__secure-") && !secure {
            return false;
        }
        if lower.starts_with("__host-") && !(secure && host_only && path == "/") {
            return false;
        }

        let mut creation = now;
        if let Some(i) = self.cookies.iter().position(|c| {
            c.name == name
                && c.domain == domain
                && c.host_only == host_only
                && c.path == path
                && c.partition == partition
        }) {
            if self.cookies[i].http_only && source == CookieSource::Script {
                return false;
            }
            creation = self.cookies[i].creation;
            self.cookies.remove(i);
        }
        self.dirty = true;
        if expires.is_some_and(|e| e <= now) {
            return true;
        }
        self.cookies.push(Cookie {
            name,
            value,
            domain,
            host_only,
            path,
            expires,
            secure,
            http_only,
            same_site,
            partition,
            creation,
            written: now,
            last_access: now,
        });
        self.evict(now);
        true
    }

    fn evict(&mut self, now: SystemTime) {
        self.cookies.retain(|c| c.expires.is_none_or(|e| e > now));
        let Some(newest) = self.cookies.last() else {
            return;
        };
        let domain = newest.domain.clone();
        let mut same_domain: Vec<usize> = (0..self.cookies.len())
            .filter(|&i| self.cookies[i].domain == domain)
            .collect();
        if same_domain.len() > MAX_PER_DOMAIN {
            same_domain.sort_by_key(|&i| self.cookies[i].last_access);
            let victim = same_domain[0];
            self.cookies.remove(victim);
        }
        while self.cookies.len() > MAX_TOTAL {
            let victim = (0..self.cookies.len())
                .min_by_key(|&i| self.cookies[i].last_access)
                .unwrap_or(0);
            self.cookies.remove(victim);
        }
    }

    /// The cookies sent to `url` in retrieval order (§5.8.3: longer paths
    /// first, then older first), updating their last-access times.
    fn matching(
        &mut self,
        url: &Url,
        source: CookieSource,
        now: SystemTime,
        ctx: &CookieContext,
    ) -> Vec<&mut Cookie> {
        let Some((host, host_is_ip)) = canonical_host(url) else {
            return Vec::new();
        };
        let key = ctx.key(url);
        let path = url.pathname();
        let secure = is_secure_scheme(url);
        self.cookies.retain(|c| c.expires.is_none_or(|e| e > now));
        let mut matching: Vec<&mut Cookie> = self
            .cookies
            .iter_mut()
            .filter(|c| {
                (if c.host_only {
                    c.domain == host
                } else {
                    domain_matches(&host, host_is_ip, &c.domain)
                }) && path_matches(&path, &c.path)
                    && (!c.secure || secure)
                    && (!c.http_only || source == CookieSource::Http)
                    && match &c.partition {
                        None => !ctx.third_party,
                        Some(p) => Some(p) == key.as_ref(),
                    }
                    && match ctx.distance {
                        Distance::SameSite => true,
                        Distance::TopLevel => c.same_site != SameSite::Strict,
                        Distance::TopLevelUnsafe => {
                            c.same_site == SameSite::None
                                || (c.same_site == SameSite::Default
                                    && now
                                        .duration_since(c.written)
                                        .is_ok_and(|age| age < LAX_POST_AGE))
                        }
                        Distance::CrossSite => c.same_site == SameSite::None,
                    }
            })
            .collect();
        matching.sort_by(|a, b| {
            b.path
                .len()
                .cmp(&a.path.len())
                .then(a.creation.cmp(&b.creation))
        });
        for c in &mut matching {
            c.last_access = now;
        }
        matching
    }

    /// The `Cookie` header value for a request to `url`, or `None` if no
    /// cookie applies. Updates last-access times.
    ///
    /// <https://datatracker.ietf.org/doc/html/draft-ietf-httpbis-rfc6265bis#section-5.8.3>
    pub fn cookie_header(
        &mut self,
        url: &Url,
        source: CookieSource,
        now: SystemTime,
    ) -> Option<String> {
        self.cookie_header_in(url, source, now, &CookieContext::default())
    }

    /// [`CookieJar::cookie_header`] in `ctx` (see [`CookieContext`]).
    pub fn cookie_header_in(
        &mut self,
        url: &Url,
        source: CookieSource,
        now: SystemTime,
        ctx: &CookieContext,
    ) -> Option<String> {
        let matching = self.matching(url, source, now, ctx);
        if matching.is_empty() {
            return None;
        }
        let mut out = String::new();
        for c in matching {
            if !out.is_empty() {
                out.push_str("; ");
            }
            if !c.name.is_empty() {
                out.push_str(&c.name);
                out.push('=');
            }
            out.push_str(&c.value);
        }
        Some(out)
    }

    /// The cookies a script of a document at `url` may see
    /// (`document.cookie`, the Cookie Store API): like
    /// [`CookieJar::cookie_header`] with [`CookieSource::Script`], so
    /// `HttpOnly` cookies are never included and `Secure` ones only for
    /// secure URLs.
    pub fn script_cookies(&mut self, url: &Url, now: SystemTime) -> Vec<ScriptCookie> {
        self.script_cookies_in(url, now, &CookieContext::default())
    }

    /// [`CookieJar::script_cookies`] in `ctx` (see [`CookieContext`]).
    pub fn script_cookies_in(
        &mut self,
        url: &Url,
        now: SystemTime,
        ctx: &CookieContext,
    ) -> Vec<ScriptCookie> {
        self.matching(url, CookieSource::Script, now, ctx)
            .into_iter()
            .map(|c| ScriptCookie {
                name: c.name.clone(),
                value: c.value.clone(),
                domain: (!c.host_only).then(|| c.domain.clone()),
                path: c.path.clone(),
                expires_ms: c.expires.map(|e| {
                    e.duration_since(UNIX_EPOCH)
                        .map_or(0.0, |d| d.as_millis() as f64)
                }),
                secure: c.secure,
                same_site: match c.same_site {
                    SameSite::Strict => "strict",
                    SameSite::Lax | SameSite::Default => "lax",
                    SameSite::None => "none",
                }
                .into(),
                partitioned: c.partition.is_some(),
            })
            .collect()
    }
}

/// A cookie as exposed to scripts (`document.cookie`, `cookieStore`).
///
/// <https://wicg.github.io/cookie-store/#dictdef-cookielistitem>
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ScriptCookie {
    /// Name (may be empty).
    pub name: String,
    /// Value.
    pub value: String,
    /// The `Domain` attribute's value; `None` for host-only cookies.
    pub domain: Option<String>,
    /// Path.
    pub path: String,
    /// Expiry in ms since the epoch; `None` for session cookies.
    pub expires_ms: Option<f64>,
    /// `Secure`.
    pub secure: bool,
    /// `strict`, `lax` or `none`.
    pub same_site: String,
    /// A `Partitioned` (CHIPS) cookie.
    #[serde(default)]
    pub partitioned: bool,
}

impl Eq for ScriptCookie {}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    /// CHIPS: a third party stores and gets only `Partitioned; Secure`
    /// cookies, keyed by the top-level site; first parties keep theirs.
    #[test]
    fn partitioned_cookies_are_keyed_by_the_top_level_site() {
        let now = SystemTime::now();
        let mut jar = CookieJar::new();
        let frame = url("https://www.google.com/recaptcha/api2/anchor");
        let under_a = CookieContext::third_party("https://a.github.io");
        let under_b = CookieContext::third_party("https://b.test");
        // Ordinary third-party cookies stay blocked.
        assert!(!jar.set_cookie_in(
            &frame,
            "plain=1; Secure; SameSite=None",
            CookieSource::Http,
            now,
            &under_a
        ));
        // Partitioned needs Secure.
        assert!(!jar.set_cookie_in(
            &frame,
            "p=0; Partitioned",
            CookieSource::Http,
            now,
            &under_a
        ));
        assert!(jar.set_cookie_in(
            &frame,
            "p=a; Secure; Partitioned; SameSite=None",
            CookieSource::Http,
            now,
            &under_a
        ));
        assert!(jar.set_cookie_in(
            &frame,
            "p=b; Secure; Partitioned",
            CookieSource::Http,
            now,
            &under_b
        ));
        // The google.com first party sets its own.
        assert!(jar.set_cookie(&frame, "first=1; Secure", CookieSource::Http, now));
        let header = |jar: &mut CookieJar, ctx: &CookieContext| {
            jar.cookie_header_in(&frame, CookieSource::Http, now, ctx)
        };
        assert_eq!(header(&mut jar, &under_a).as_deref(), Some("p=a"));
        assert_eq!(header(&mut jar, &under_b).as_deref(), Some("p=b"));
        // Top-level google.com sees its ordinary cookie, not the frames'.
        assert_eq!(
            jar.cookie_header(&frame, CookieSource::Http, now)
                .as_deref(),
            Some("first=1")
        );
        // Scripts of the frame (document.cookie, cookieStore) see the partition.
        let seen = jar.script_cookies_in(&frame, now, &under_a);
        assert_eq!(seen.len(), 1);
        assert!(seen[0].partitioned && seen[0].value == "a");
        assert!(jar.set_cookie_in(
            &frame,
            "s=1; Secure; Partitioned",
            CookieSource::Script,
            now,
            &under_a
        ));
        assert!(!jar.set_cookie_in(&frame, "s2=1; Secure", CookieSource::Script, now, &under_a));
        assert_eq!(header(&mut jar, &under_a).as_deref(), Some("p=a; s=1"));
        // A partitioned cookie set first-party lives in its own site's partition.
        let top = url("https://shop.test/");
        assert!(jar.set_cookie(&top, "q=1; Secure; Partitioned", CookieSource::Http, now));
        assert_eq!(
            jar.cookie_header(&top, CookieSource::Http, now).as_deref(),
            Some("q=1")
        );
        assert_eq!(
            jar.cookie_header_in(
                &top,
                CookieSource::Http,
                now,
                &CookieContext::third_party("https://other.test")
            ),
            None
        );
        // They survive a snapshot round trip with their partition.
        let snap = {
            let mut j = CookieJar::new();
            j.set_cookie_in(
                &frame,
                "keep=1; Secure; Partitioned; Max-Age=999",
                CookieSource::Http,
                now,
                &under_a,
            );
            j.persistent_snapshot(now)
        };
        assert_eq!(snap[0].partition, "https://a.github.io");
        let mut fresh = CookieJar::new();
        fresh.load_persistent(snap, now);
        assert_eq!(
            fresh
                .cookie_header_in(&frame, CookieSource::Http, now, &under_a)
                .as_deref(),
            Some("keep=1")
        );
        assert_eq!(
            fresh.cookie_header_in(&frame, CookieSource::Http, now, &under_b),
            None
        );
    }

    #[test]
    fn dates() {
        let t = parse_cookie_date("Wed, 21 Oct 2015 07:28:00 GMT").unwrap();
        assert_eq!(t, at(1_445_412_480));
        assert_eq!(
            parse_cookie_date("Sun, 06-Nov-94 08:49:37 GMT"),
            Some(at(784_111_777))
        );
        assert_eq!(parse_cookie_date("31 Feb 2020 00:00:00"), None);
        assert_eq!(parse_cookie_date("garbage"), None);
        assert_eq!(parse_cookie_date("1 Jan 1600 00:00:00"), None);
    }

    #[test]
    fn script_cookies() {
        let mut jar = CookieJar::new();
        let now = at(1_000_000);
        let u = url("https://www.example.com/a/b");
        assert!(jar.set_cookie(&u, "a=1; Path=/", CookieSource::Http, now));
        assert!(jar.set_cookie(&u, "h=2; Path=/; HttpOnly", CookieSource::Http, now));
        assert!(jar.set_cookie(
            &u,
            "s=3; Path=/; Secure; SameSite=Strict; Domain=example.com; Max-Age=60",
            CookieSource::Script,
            now
        ));
        // Scripts cannot create or overwrite HttpOnly cookies.
        assert!(!jar.set_cookie(&u, "x=1; HttpOnly", CookieSource::Script, now));
        assert!(!jar.set_cookie(&u, "h=evil; Path=/", CookieSource::Script, now));
        // Prefix rules apply to scripts too.
        assert!(!jar.set_cookie(&u, "__Host-a=1; Secure; Path=/a", CookieSource::Script, now));
        assert!(jar.set_cookie(&u, "__Host-a=1; Secure; Path=/", CookieSource::Script, now));
        assert!(!jar.set_cookie(&u, "__Secure-b=1", CookieSource::Script, now));
        let list = jar.script_cookies(&u, now);
        let names: Vec<&str> = list.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["a", "s", "__Host-a"]);
        let s = &list[1];
        assert_eq!(s.domain.as_deref(), Some("example.com"));
        assert_eq!(s.same_site, "strict");
        assert!(s.secure);
        assert_eq!(s.expires_ms, Some(1_000_060_000.0));
        assert_eq!(list[0].domain, None);
        // Insecure documents see no Secure cookies.
        let plain = jar.script_cookies(&url("http://www.example.com/"), now);
        assert_eq!(plain.len(), 1);
        assert_eq!(plain[0].name, "a");
    }

    #[test]
    fn store_and_send() {
        let mut jar = CookieJar::new();
        let now = at(1_000_000);
        let u = url("https://www.example.com/a/b");
        assert!(jar.set_cookie(&u, "a=1", CookieSource::Http, now));
        assert!(jar.set_cookie(
            &u,
            "b=2; Domain=.Example.COM; Path=/; Secure; HttpOnly; SameSite=Lax",
            CookieSource::Http,
            now
        ));
        assert!(jar.set_cookie(&u, "c=3; Path=/a/b", CookieSource::Http, now));
        // Domain mismatch and public-suffix-like domain are rejected.
        assert!(!jar.set_cookie(&u, "d=4; Domain=other.com", CookieSource::Http, now));
        assert!(!jar.set_cookie(&u, "e=5; Domain=com", CookieSource::Http, now));
        // Multi-label public suffixes (PSL) are rejected too.
        let mut psl_jar = CookieJar::new();
        let uk = url("https://shop.example.co.uk/");
        assert!(!psl_jar.set_cookie(&uk, "f=6; Domain=co.uk", CookieSource::Http, now));
        assert!(psl_jar.set_cookie(&uk, "g=7; Domain=example.co.uk", CookieSource::Http, now));
        let gh = url("https://user.github.io/");
        assert!(!psl_jar.set_cookie(&gh, "h=8; Domain=github.io", CookieSource::Http, now));
        assert_eq!(jar.len(), 3);

        assert_eq!(
            jar.cookie_header(&u, CookieSource::Http, now).as_deref(),
            Some("c=3; a=1; b=2")
        );
        assert_eq!(
            jar.cookie_header(&url("https://example.com/"), CookieSource::Http, now)
                .as_deref(),
            Some("b=2")
        );
        // Not secure: the Secure cookie is withheld. Scripts never see HttpOnly.
        assert_eq!(
            jar.cookie_header(&url("http://example.com/"), CookieSource::Http, now),
            None
        );
        assert_eq!(
            jar.cookie_header(&url("https://example.com/"), CookieSource::Script, now),
            None
        );
        let b = jar.iter().find(|c| c.name == "b").unwrap();
        assert!(b.http_only && b.secure && !b.host_only && b.same_site == SameSite::Lax);
    }

    #[test]
    fn expiry_and_replacement() {
        let mut jar = CookieJar::new();
        let now = at(1_000_000);
        let u = url("http://example.com/");
        jar.set_cookie(&u, "a=1; Max-Age=10", CookieSource::Http, now);
        jar.set_cookie(&u, "a=2; Max-Age=10", CookieSource::Http, now);
        assert_eq!(
            jar.cookie_header(&u, CookieSource::Http, now).as_deref(),
            Some("a=2")
        );
        assert_eq!(
            jar.cookie_header(&u, CookieSource::Http, at(1_000_011)),
            None
        );
        jar.set_cookie(&u, "x=1", CookieSource::Http, now);
        jar.set_cookie(
            &u,
            "x=; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
            CookieSource::Http,
            now,
        );
        assert_eq!(jar.cookie_header(&u, CookieSource::Http, now), None);
    }

    #[test]
    fn rejects_bad_cookies() {
        let mut jar = CookieJar::new();
        let now = at(0);
        let http = url("http://example.com/");
        assert!(!jar.set_cookie(&http, "a=1; Secure", CookieSource::Http, now));
        assert!(!jar.set_cookie(&http, "a\u{1}=1", CookieSource::Http, now));
        assert!(!jar.set_cookie(&http, "=", CookieSource::Http, now));
        assert!(!jar.set_cookie(&http, "__Host-a=1; Secure; Path=/", CookieSource::Http, now));
        let https = url("https://example.com/x/y");
        assert!(!jar.set_cookie(&https, "__Host-a=1; Secure", CookieSource::Http, now));
        assert!(jar.set_cookie(
            &https,
            "__Host-a=1; Secure; Path=/",
            CookieSource::Http,
            now
        ));
        assert!(!jar.set_cookie(&https, "n=1; SameSite=None", CookieSource::Http, now));
        assert!(!jar.set_cookie(&https, "h=1; HttpOnly", CookieSource::Script, now));
        assert!(!jar.set_cookie(&url("data:,x"), "a=1", CookieSource::Http, now));
    }

    #[test]
    fn paths() {
        assert!(path_matches("/a/b", "/a"));
        assert!(path_matches("/a/b", "/a/"));
        assert!(!path_matches("/ab", "/a"));
        assert_eq!(default_path(&url("http://x/a/b/c")), "/a/b");
        assert_eq!(default_path(&url("http://x/a")), "/");
    }
}
