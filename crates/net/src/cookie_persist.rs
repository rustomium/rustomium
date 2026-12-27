//! Persistent cookies: snapshots of the jar for the browser to store.
//!
//! The network service is sandboxed and cannot write the profile, so it
//! never touches disk itself. Instead the browser loads the stored cookies
//! at startup ([`ToNetwork::LoadCookies`](crate::ToNetwork::LoadCookies)),
//! and the service sends a snapshot of the persistent (non-session,
//! unexpired) cookies whenever the jar changed
//! ([`FromNetwork::Cookies`](crate::FromNetwork::Cookies), at most every few
//! seconds and at shutdown); the browser writes it into the profile's cookie
//! database (encrypted, see `rustomium_storage::cookie_store`). Session
//! cookies stay in memory and die with the browser, as RFC 6265bis §5.7
//! step 23 requires. Private sessions never load or snapshot cookies.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::{Cookie, CookieJar, SameSite};

/// A cookie as it is stored on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistentCookie {
    /// Name.
    pub name: String,
    /// Value.
    pub value: String,
    /// Canonicalized domain.
    pub domain: String,
    /// Host-only flag.
    pub host_only: bool,
    /// Path.
    pub path: String,
    /// Expiry (ms since the epoch).
    pub expires_ms: i64,
    /// `Secure`.
    pub secure: bool,
    /// `HttpOnly`.
    pub http_only: bool,
    /// `SameSite`: 0 default, 1 strict, 2 lax, 3 none.
    pub same_site: u8,
    /// Creation time (ms since the epoch).
    pub creation_ms: i64,
    /// Last access (ms since the epoch).
    pub last_access_ms: i64,
    /// The top-level site of a `Partitioned` cookie (empty: none).
    #[serde(default)]
    pub partition: String,
}

fn to_ms(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(i64::MAX as u128) as i64)
}

fn from_ms(ms: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms.max(0) as u64)
}

/// Largest name + value accepted from storage (as from the network).
const MAX_NAME_VALUE: usize = 4096;

impl PersistentCookie {
    /// Checks a stored cookie before it enters the jar (the database could
    /// have been tampered with).
    pub fn is_sane(&self) -> bool {
        self.name.len() + self.value.len() <= MAX_NAME_VALUE
            && !self.domain.is_empty()
            && self.domain.len() <= 255
            && self.path.starts_with('/')
            && self.path.len() <= 1024
            && self.same_site <= 3
            && self.partition.len() <= 300
            && !(self.name.is_empty() && self.value.is_empty())
            && !self
                .name
                .chars()
                .chain(self.value.chars())
                .any(|c| c.is_ascii_control() && c != '\t')
    }
}

impl CookieJar {
    /// The persistent cookies that have not expired at `now`.
    pub fn persistent_snapshot(&self, now: SystemTime) -> Vec<PersistentCookie> {
        self.cookies
            .iter()
            .filter_map(|c| {
                let expires = c.expires?;
                (expires > now).then(|| PersistentCookie {
                    name: c.name.clone(),
                    value: c.value.clone(),
                    domain: c.domain.clone(),
                    host_only: c.host_only,
                    path: c.path.clone(),
                    expires_ms: to_ms(expires),
                    secure: c.secure,
                    http_only: c.http_only,
                    same_site: match c.same_site {
                        SameSite::Default => 0,
                        SameSite::Strict => 1,
                        SameSite::Lax => 2,
                        SameSite::None => 3,
                    },
                    creation_ms: to_ms(c.creation),
                    last_access_ms: to_ms(c.last_access),
                    partition: c.partition.clone().unwrap_or_default(),
                })
            })
            .collect()
    }

    /// Adds stored cookies (skipping expired, malformed and duplicate ones).
    pub fn load_persistent(&mut self, cookies: Vec<PersistentCookie>, now: SystemTime) {
        for p in cookies {
            if !p.is_sane() || from_ms(p.expires_ms) <= now {
                continue;
            }
            let duplicate = self.cookies.iter().any(|c| {
                c.name == p.name
                    && c.domain == p.domain
                    && c.host_only == p.host_only
                    && c.path == p.path
                    && c.partition.as_deref().unwrap_or("") == p.partition
            });
            if duplicate {
                continue;
            }
            self.cookies.push(Cookie {
                name: p.name,
                value: p.value,
                domain: p.domain.to_ascii_lowercase(),
                host_only: p.host_only,
                path: p.path,
                expires: Some(from_ms(p.expires_ms)),
                secure: p.secure,
                http_only: p.http_only,
                same_site: match p.same_site {
                    1 => SameSite::Strict,
                    2 => SameSite::Lax,
                    3 => SameSite::None,
                    _ => SameSite::Default,
                },
                partition: (!p.partition.is_empty()).then(|| p.partition.clone()),
                creation: from_ms(p.creation_ms),
                written: from_ms(p.creation_ms),
                last_access: from_ms(p.last_access_ms),
            });
        }
        self.cookies.sort_by_key(|c| c.creation);
        if self.cookies.len() > super::MAX_TOTAL {
            let excess = self.cookies.len() - super::MAX_TOTAL;
            self.cookies.drain(..excess);
        }
    }

    /// Removes cookies created at or after `since` (all for `None`).
    pub fn clear_since(&mut self, since: Option<SystemTime>) {
        let before = self.cookies.len();
        match since {
            None => self.cookies.clear(),
            Some(t) => self.cookies.retain(|c| c.creation < t),
        }
        self.dirty |= self.cookies.len() != before;
    }

    /// Whether the jar changed since the last call (and resets the flag).
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }
}

#[cfg(test)]
mod tests {
    use rustomium_url::Url;

    use super::super::CookieSource;
    use super::*;

    #[test]
    fn snapshot_round_trip_keeps_only_persistent_cookies() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let u = Url::parse("https://www.example.com/").unwrap();
        let mut jar = CookieJar::new();
        assert!(jar.set_cookie(&u, "session=1", CookieSource::Http, now));
        assert!(jar.set_cookie(
            &u,
            "kept=2; Max-Age=3600; Secure; SameSite=Lax",
            CookieSource::Http,
            now
        ));
        assert!(jar.take_dirty());
        assert!(!jar.take_dirty());
        let snap = jar.persistent_snapshot(now);
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].name, "kept");
        let mut fresh = CookieJar::new();
        fresh.load_persistent(snap.clone(), now);
        assert_eq!(fresh.persistent_snapshot(now), snap);
        assert_eq!(
            fresh.cookie_header(&u, CookieSource::Http, now).as_deref(),
            Some("kept=2")
        );
        // Expired cookies are not loaded.
        let mut later = CookieJar::new();
        later.load_persistent(snap, now + Duration::from_secs(7200));
        assert!(later.is_empty());
    }

    #[test]
    fn hostile_stored_cookies_are_skipped() {
        let now = UNIX_EPOCH + Duration::from_secs(10);
        let bad = PersistentCookie {
            name: "a\nb".into(),
            value: "x".repeat(10_000),
            domain: String::new(),
            host_only: true,
            path: "nope".into(),
            expires_ms: i64::MAX,
            secure: false,
            http_only: false,
            same_site: 9,
            creation_ms: 0,
            last_access_ms: 0,
            partition: String::new(),
        };
        let mut jar = CookieJar::new();
        jar.load_persistent(vec![bad], now);
        assert!(jar.is_empty());
    }

    #[test]
    fn clear_since_removes_newer_cookies() {
        let u = Url::parse("https://example.com/").unwrap();
        let mut jar = CookieJar::new();
        let t0 = UNIX_EPOCH + Duration::from_secs(100);
        jar.set_cookie(&u, "old=1; Max-Age=999999", CookieSource::Http, t0);
        jar.set_cookie(
            &u,
            "new=1; Max-Age=999999",
            CookieSource::Http,
            t0 + Duration::from_secs(50),
        );
        jar.take_dirty();
        jar.clear_since(Some(t0 + Duration::from_secs(10)));
        assert_eq!(jar.len(), 1);
        assert!(jar.take_dirty());
    }
}
