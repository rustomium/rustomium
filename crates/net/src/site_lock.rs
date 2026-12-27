//! Site locks: binding a renderer's network connection to the site it was
//! launched for (SEC-001, SEC-004), so the service never trusts the origin
//! a renderer claims.
//!
//! The browser assigns every renderer a [`SiteLock`] (scheme + registrable
//! domain per the Public Suffix List, see [`rustomium_url::psl`]) and opens
//! a dedicated connection to the network service for it
//! ([`crate::NetClient::connect`]); the service binds the lock to that
//! connection. For every request on a locked connection the service
//! ([`SiteLock::apply`]):
//!
//! - rejects a claimed `origin` outside the lock (a compromised renderer
//!   pretending to be another site): the request fails, the connection is
//!   closed and the browser is told, so it can terminate the renderer;
//! - derives the origin where none is claimed: navigations keep none, other
//!   requests get the opaque origin `null` (never "browser-initiated");
//! - refuses `file:` URLs unless the lock is [`SiteLock::File`];
//! - drops a `Referer` from another site;
//! - attaches and stores cookies only for URLs of the locked site
//!   (third-party cookies are blocked, NET-004), so `SameSite` holds
//!   trivially for all but navigations, whose [`crate::Initiator`] decides
//!   (see [`crate::cookies::Distance`]); documents with opaque origins and
//!   `file:` documents get no cookies at all.
//!
//! The connection the browser itself uses is unlocked.

use rustomium_ipc::ValidationError;
use rustomium_url::{Site, Url};
use serde::{Deserialize, Serialize};

use crate::protocol::{CredentialsMode, FetchRequest, RequestMode};

/// What a renderer process may act as.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SiteLock {
    /// Documents of one site, serialized as `scheme://registrable-domain`
    /// (e.g. `https://example.co.uk`; the host itself for IP addresses and
    /// hosts without a registrable domain).
    Site(String),
    /// `file:` documents (may load other `file:` URLs).
    File,
    /// Documents with opaque origins (`data:`, `about:blank`, internal and
    /// error pages): requests carry the opaque origin and no cookies.
    Opaque,
}

impl SiteLock {
    /// The lock for a document at `url`.
    pub fn for_url(url: &Url) -> SiteLock {
        match url.scheme() {
            "file" => SiteLock::File,
            _ => url
                .origin()
                .site()
                .map_or(SiteLock::Opaque, |s| SiteLock::Site(s.to_string())),
        }
    }

    /// The lock for a document at `url` (a string; unparsable: opaque).
    pub fn for_url_str(url: &str) -> SiteLock {
        Url::parse(url).map_or(SiteLock::Opaque, |u| SiteLock::for_url(&u))
    }

    /// The locked site, for [`SiteLock::Site`].
    pub fn site(&self) -> Option<Site> {
        match self {
            SiteLock::Site(s) => Site::parse(s),
            _ => None,
        }
    }

    /// Whether `url` belongs to the locked site (same site; any `file:`
    /// URL for [`SiteLock::File`]; nothing for [`SiteLock::Opaque`]).
    pub fn contains(&self, url: &Url) -> bool {
        match self {
            SiteLock::File => url.scheme() == "file",
            SiteLock::Opaque => false,
            SiteLock::Site(_) => url.origin().site().is_some_and(|s| Some(s) == self.site()),
        }
    }

    /// Whether a document of this lock may claim `origin` (an ASCII
    /// serialization): the opaque origin `null` always, tuple origins only
    /// of the locked site.
    pub fn allows_origin(&self, origin: &str) -> bool {
        if origin == "null" {
            return true;
        }
        match Url::parse(origin) {
            Ok(u) => {
                matches!(self, SiteLock::Site(_))
                    && u.origin().ascii_serialization() == origin
                    && self.contains(&u)
            }
            Err(_) => false,
        }
    }

    /// Whether cookies may be sent to or set by `url` for requests on this
    /// connection: only first-party (same-site) URLs.
    pub fn allows_cookies_for(&self, url: &Url) -> bool {
        matches!(self, SiteLock::Site(_)) && self.contains(url)
    }

    /// Checks `request` against the lock and rewrites what the service
    /// derives itself (see the module documentation). `Err` means the
    /// renderer broke its lock and must be terminated.
    pub fn apply(&self, request: &mut FetchRequest) -> Result<(), String> {
        let url = Url::parse(&request.url).map_err(|_| "invalid URL".to_owned())?;
        if url.scheme() == "file" && *self != SiteLock::File {
            return Err(format!("file: URL from a renderer locked to {self}"));
        }
        match &request.origin {
            Some(origin) if !self.allows_origin(origin) => {
                return Err(format!(
                    "claimed origin {origin} is outside the renderer's site lock {self}"
                ));
            }
            Some(_) => {}
            None if request.mode == RequestMode::Navigate => {}
            None => request.origin = Some("null".into()),
        }
        if let Some(referrer) = &request.referrer {
            let same_site = Url::parse(referrer).is_ok_and(|r| self.contains(&r));
            if !same_site {
                request.referrer = None;
            }
        }
        if matches!(self, SiteLock::File | SiteLock::Opaque) {
            request.credentials = CredentialsMode::Omit;
        }
        // Unlimited downloads are for the browser's own connection.
        request.download = false;
        Ok(())
    }

    /// Checks that a lock received in a message is well-formed.
    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            SiteLock::Site(s) if s.len() > 300 || Site::parse(s).is_none() => {
                Err(ValidationError::new("invalid site lock"))
            }
            _ => Ok(()),
        }
    }
}

/// A connection's binding: the renderer's [`SiteLock`] and the site of the
/// tab's top-level document it works for. An out-of-process iframe
/// (docs/design-oopif.md, D-26) runs in a renderer locked to the frame's
/// own site, so its requests may claim its own origin, but it stays a
/// *third party* of the page that embeds it: its cookies stay blocked and
/// its cache entries (and storage) are partitioned by the top-level site.
///
/// Dereferences to the lock, so the origin rules ([`SiteLock::apply`],
/// [`SiteLock::allows_origin`]) are the lock's; [`BoundLock::allows_cookies_for`]
/// adds the third-party rule.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BoundLock {
    /// What the renderer may act as.
    pub lock: SiteLock,
    /// The top-level site (`None`: the lock itself, a top-level renderer).
    pub top_level: Option<SiteLock>,
}

impl BoundLock {
    /// A top-level renderer's binding.
    pub fn top(lock: SiteLock) -> BoundLock {
        BoundLock {
            lock,
            top_level: None,
        }
    }

    /// A frame renderer's binding: `lock` embedded under `top_level`.
    pub fn frame(lock: SiteLock, top_level: SiteLock) -> BoundLock {
        let top_level = (top_level != lock).then_some(top_level);
        BoundLock { lock, top_level }
    }

    /// Whether the renderer's documents are third parties of the
    /// top-level document (another site embeds them).
    pub fn third_party(&self) -> bool {
        self.top_level.as_ref().is_some_and(|t| *t != self.lock)
    }

    /// The top-level site's lock.
    pub fn top_level(&self) -> &SiteLock {
        self.top_level.as_ref().unwrap_or(&self.lock)
    }

    /// Whether cookies may be sent to or set by `url` for requests on this
    /// connection: only first-party URLs of a first-party renderer
    /// (third-party cookies are blocked, NET-004).
    pub fn allows_cookies_for(&self, url: &Url) -> bool {
        !self.third_party() && self.lock.allows_cookies_for(url)
    }

    /// The cookie context of requests to `url` on this connection (`None`:
    /// no cookies at all, `url` is not of the locked site). A frame
    /// renderer of another site than the top-level one is a third party:
    /// it only gets `Partitioned` cookies, in the partition of the
    /// top-level site (CHIPS); first parties get their own cookies.
    pub fn cookie_context(&self, url: &Url) -> Option<crate::cookies::CookieContext> {
        if !self.lock.allows_cookies_for(url) {
            return None;
        }
        let site = |l: &SiteLock| match l {
            SiteLock::Site(s) => s.clone(),
            other => other.to_string(),
        };
        Some(crate::cookies::CookieContext {
            top_site: Some(site(self.top_level())),
            third_party: self.third_party(),
            distance: crate::cookies::Distance::SameSite,
        })
    }

    /// [`SiteLock::apply`], except that a frame renderer may also send the
    /// top-level site as its referrer (reduced to its origin, as the
    /// default referrer policy does across sites): the page that embeds
    /// it. Other cross-site referrers are dropped.
    pub fn apply(&self, request: &mut FetchRequest) -> Result<(), String> {
        let referrer = request.referrer.clone();
        self.lock.apply(request)?;
        if request.referrer.is_none()
            && let (Some(r), Some(top)) = (referrer, &self.top_level)
            && let Ok(u) = Url::parse(&r)
            && top.contains(&u)
        {
            request.referrer = Some(format!("{}/", u.origin().ascii_serialization()));
        }
        Ok(())
    }

    /// Checks that a binding received in a message is well-formed.
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.lock.validate()?;
        if let Some(t) = &self.top_level {
            t.validate()?;
        }
        Ok(())
    }
}

impl std::ops::Deref for BoundLock {
    type Target = SiteLock;
    fn deref(&self) -> &SiteLock {
        &self.lock
    }
}

impl From<SiteLock> for BoundLock {
    fn from(lock: SiteLock) -> BoundLock {
        BoundLock::top(lock)
    }
}

impl std::fmt::Display for SiteLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SiteLock::Site(s) => f.write_str(s),
            SiteLock::File => f.write_str("file://"),
            SiteLock::Opaque => f.write_str("(opaque)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Destination;

    fn lock(u: &str) -> SiteLock {
        SiteLock::for_url_str(u)
    }

    #[test]
    fn locks_for_urls() {
        assert_eq!(
            lock("https://www.example.co.uk/a"),
            SiteLock::Site("https://example.co.uk".into())
        );
        assert_eq!(
            lock("http://127.0.0.1:8000/"),
            SiteLock::Site("http://127.0.0.1".into())
        );
        assert_eq!(lock("file:///C:/x.html"), SiteLock::File);
        assert_eq!(lock("data:text/html,x"), SiteLock::Opaque);
        assert_eq!(lock("about:blank"), SiteLock::Opaque);
        assert_eq!(lock("rustomium://newtab/"), SiteLock::Opaque);
        assert_eq!(lock("not a url"), SiteLock::Opaque);
        assert_eq!(
            lock("https://a.example.com/"),
            lock("https://b.example.com:444/")
        );
        assert_ne!(lock("https://a.github.io/"), lock("https://b.github.io/"));
        assert!(SiteLock::Site("https://".into()).validate().is_err());
        assert!(lock("https://example.com/").validate().is_ok());
    }

    #[test]
    fn origins_and_cookies() {
        let l = lock("https://www.example.com/");
        assert!(l.allows_origin("https://example.com"));
        assert!(l.allows_origin("https://sub.example.com:8443"));
        assert!(l.allows_origin("null"));
        assert!(!l.allows_origin("https://evil.com"));
        assert!(!l.allows_origin("http://example.com"));
        assert!(!l.allows_origin("https://example.com/path"));
        assert!(!l.allows_origin("garbage"));
        assert!(!SiteLock::Opaque.allows_origin("https://example.com"));
        assert!(!SiteLock::File.allows_origin("https://example.com"));
        let u = |s: &str| Url::parse(s).unwrap();
        assert!(l.allows_cookies_for(&u("https://cdn.example.com/x")));
        assert!(!l.allows_cookies_for(&u("https://tracker.test/")));
        assert!(!SiteLock::Opaque.allows_cookies_for(&u("https://example.com/")));
    }

    /// A frame renderer locked to its own site under another top-level
    /// site may claim its origin but gets no cookies (third party).
    #[test]
    fn frame_bindings_are_third_parties() {
        let u = |s: &str| Url::parse(s).unwrap();
        let frame = BoundLock::frame(
            lock("https://www.google.com/"),
            lock("https://a.github.io/"),
        );
        assert!(frame.third_party());
        assert!(frame.allows_origin("https://www.google.com"));
        assert!(!frame.allows_origin("https://a.github.io"));
        assert!(!frame.allows_cookies_for(&u("https://www.google.com/recaptcha")));
        assert_eq!(*frame.top_level(), lock("https://a.github.io/"));
        // Embedded under its own site: first party.
        let same = BoundLock::frame(lock("https://www.google.com/"), lock("https://google.com/"));
        assert!(!same.third_party());
        assert_eq!(same.top_level, None);
        assert!(same.allows_cookies_for(&u("https://www.google.com/")));
        let top = BoundLock::top(lock("https://example.com/"));
        assert!(top.allows_cookies_for(&u("https://example.com/")));
        // The embedding page may be the referrer (its origin only).
        let mut r = FetchRequest::navigate("https://www.google.com/recaptcha/api2/anchor");
        r.referrer = Some("https://a.github.io/page?secret".into());
        frame.apply(&mut r).unwrap();
        assert_eq!(r.referrer.as_deref(), Some("https://a.github.io/"));
        let mut r = FetchRequest::navigate("https://www.google.com/");
        r.referrer = Some("https://evil.test/".into());
        frame.apply(&mut r).unwrap();
        assert_eq!(r.referrer, None);
        assert!(frame.validate().is_ok());
    }

    #[test]
    fn apply_rewrites_and_rejects() {
        let l = lock("https://example.com/");
        // A foreign origin is a violation.
        let mut r = FetchRequest::get("https://bank.test/")
            .with_mode(RequestMode::Cors)
            .with_origin("https://bank.test");
        assert!(l.apply(&mut r).is_err());
        // No origin on a subresource: opaque, never browser-initiated.
        let mut r =
            FetchRequest::get("https://example.com/img").with_destination(Destination::Image);
        l.apply(&mut r).unwrap();
        assert_eq!(r.origin.as_deref(), Some("null"));
        // Navigations keep no origin.
        let mut r = FetchRequest::navigate("https://example.com/");
        l.apply(&mut r).unwrap();
        assert_eq!(r.origin, None);
        // Cross-site referrers are dropped, same-site ones kept.
        let mut r = FetchRequest::get("https://x.test/");
        r.origin = Some("https://example.com".into());
        r.referrer = Some("https://victim.test/secret".into());
        l.apply(&mut r).unwrap();
        assert_eq!(r.referrer, None);
        let mut r = FetchRequest::get("https://x.test/");
        r.origin = Some("https://example.com".into());
        r.referrer = Some("https://www.example.com/".into());
        l.apply(&mut r).unwrap();
        assert!(r.referrer.is_some());
        // file: only for file: renderers.
        let mut r = FetchRequest::navigate("file:///etc/passwd");
        assert!(l.apply(&mut r).is_err());
        let mut r = FetchRequest::navigate("file:///etc/passwd");
        assert!(SiteLock::File.apply(&mut r).is_ok());
        assert_eq!(r.credentials, CredentialsMode::Omit);
    }
}
