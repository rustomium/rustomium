//! Origins. Spec: <https://html.spec.whatwg.org/multipage/browsers.html#origin>.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::host::Host;
use crate::psl::Site;

/// An opaque origin: equal only to itself (and its copies).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OpaqueOrigin(u64);

/// <https://html.spec.whatwg.org/multipage/browsers.html#concept-origin>
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Origin {
    /// <https://html.spec.whatwg.org/multipage/browsers.html#concept-origin-opaque>
    Opaque(OpaqueOrigin),
    /// <https://html.spec.whatwg.org/multipage/browsers.html#concept-origin-tuple>
    Tuple {
        /// The scheme.
        scheme: String,
        /// The host.
        host: Host,
        /// The port, `None` when it is the scheme's default.
        port: Option<u16>,
    },
}

impl Origin {
    /// Creates a new, unique opaque origin.
    pub fn new_opaque() -> Origin {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Origin::Opaque(OpaqueOrigin(NEXT.fetch_add(1, Ordering::Relaxed)))
    }

    /// Whether this is an opaque origin.
    pub fn is_opaque(&self) -> bool {
        matches!(self, Origin::Opaque(_))
    }

    /// <https://html.spec.whatwg.org/multipage/browsers.html#ascii-serialisation-of-an-origin>
    pub fn ascii_serialization(&self) -> String {
        match self {
            Origin::Opaque(_) => "null".into(),
            Origin::Tuple { scheme, host, port } => match port {
                Some(p) => format!("{scheme}://{host}:{p}"),
                None => format!("{scheme}://{host}"),
            },
        }
    }

    /// <https://html.spec.whatwg.org/multipage/browsers.html#same-origin>
    pub fn is_same_origin(&self, other: &Origin) -> bool {
        self == other
    }

    /// <https://html.spec.whatwg.org/multipage/browsers.html#same-site>
    ///
    /// Tuple origins are same site when their schemes are equal and their
    /// hosts are schemelessly same site (equal registrable domains per the
    /// Public Suffix List, see [`crate::psl`]).
    pub fn is_same_site(&self, other: &Origin) -> bool {
        match (self, other) {
            (Origin::Opaque(a), Origin::Opaque(b)) => a == b,
            (
                Origin::Tuple {
                    scheme: s1,
                    host: h1,
                    ..
                },
                Origin::Tuple {
                    scheme: s2,
                    host: h2,
                    ..
                },
            ) => s1 == s2 && h1.is_schemelessly_same_site(h2),
            _ => false,
        }
    }

    /// The origin's site (scheme + registrable domain), `None` for opaque
    /// origins. <https://html.spec.whatwg.org/multipage/browsers.html#obtain-a-site>
    pub fn site(&self) -> Option<Site> {
        match self {
            Origin::Opaque(_) => None,
            Origin::Tuple { scheme, host, .. } => Some(Site::new(scheme, host)),
        }
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.ascii_serialization())
    }
}

#[cfg(test)]
mod tests {
    use crate::Url;

    #[test]
    fn origins() {
        let a = Url::parse("https://example.com:443/x").unwrap().origin();
        let b = Url::parse("https://example.com/y").unwrap().origin();
        assert!(a.is_same_origin(&b));
        assert_eq!(a.ascii_serialization(), "https://example.com");
        let c = Url::parse("http://example.com:8080/").unwrap().origin();
        assert_eq!(c.ascii_serialization(), "http://example.com:8080");
        assert!(!a.is_same_origin(&c) && !a.is_same_site(&c));
        let o1 = Url::parse("data:,x").unwrap().origin();
        let o2 = Url::parse("data:,x").unwrap().origin();
        assert!(o1.is_opaque() && !o1.is_same_origin(&o2));
        assert!(o1.is_same_origin(&o1.clone()));
        let blob = Url::parse("blob:https://a.com/uuid").unwrap().origin();
        assert_eq!(blob.ascii_serialization(), "https://a.com");
    }
}
