//! The Public Suffix List: public suffixes, registrable domains ("eTLD+1")
//! and sites.
//!
//! The list (`data/public_suffix_list.dat`, both the ICANN and the private
//! section) is the unmodified file from <https://publicsuffix.org/list/>,
//! embedded at build time and parsed on first use (about 10 000 rules, a
//! few milliseconds). The data is licensed under the Mozilla Public
//! License 2.0 (see the header of the file and `data/README.md`); it is
//! data shipped as a separate, unmodified file, no MPL code is part of
//! this crate.
//!
//! Matching follows <https://github.com/publicsuffix/list/wiki/Format#algorithm>:
//! exception rules win, otherwise the rule with the most labels prevails,
//! and the implicit default rule is `*`.

use std::collections::HashMap;
use std::fmt;
use std::sync::OnceLock;

use crate::host::Host;

const LIST: &str = include_str!("../data/public_suffix_list.dat");

/// Rule flags for one suffix.
const NORMAL: u8 = 1;
/// `*.suffix`: any single label below `suffix` is public.
const WILDCARD: u8 = 2;
/// `!suffix`: `suffix` is *not* public (its parent is).
const EXCEPTION: u8 = 4;

struct Rules(HashMap<String, u8>);

fn rules() -> &'static Rules {
    static RULES: OnceLock<Rules> = OnceLock::new();
    RULES.get_or_init(|| {
        let mut map: HashMap<String, u8> = HashMap::with_capacity(10_000);
        for line in LIST.lines() {
            // A rule is the first whitespace-free run of a non-comment line.
            let Some(rule) = line.split_whitespace().next() else {
                continue;
            };
            if rule.starts_with("//") {
                continue;
            }
            let (flag, rule) = if let Some(r) = rule.strip_prefix('!') {
                (EXCEPTION, r)
            } else if let Some(r) = rule.strip_prefix("*.") {
                (WILDCARD, r)
            } else {
                (NORMAL, rule)
            };
            let ascii = if rule.is_ascii() {
                rule.to_ascii_lowercase()
            } else {
                match idna::domain_to_ascii(rule) {
                    Ok(a) => a,
                    Err(_) => continue,
                }
            };
            *map.entry(ascii).or_default() |= flag;
        }
        Rules(map)
    })
}

fn flags(suffix: &str) -> u8 {
    rules().0.get(suffix).copied().unwrap_or(0)
}

/// Splits an ASCII domain into its labels; `None` for empty labels.
fn labels(domain: &str) -> Option<Vec<&str>> {
    let domain = domain.strip_suffix('.').unwrap_or(domain);
    if domain.is_empty() {
        return None;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    labels.iter().all(|l| !l.is_empty()).then_some(labels)
}

/// Number of trailing labels of `labels` that form the public suffix.
fn public_suffix_len(labels: &[&str]) -> usize {
    let n = labels.len();
    let suffix = |i: usize| labels[i..].join(".");
    // Exception rules take priority over everything else.
    for i in 0..n {
        if flags(&suffix(i)) & EXCEPTION != 0 {
            return n - i - 1;
        }
    }
    let mut best = 1; // the default rule "*"
    for i in 0..n {
        let f = flags(&suffix(i));
        if f & NORMAL != 0 {
            best = best.max(n - i);
        }
        if f & WILDCARD != 0 && i > 0 {
            best = best.max(n - i + 1);
        }
    }
    best.min(n)
}

/// The public suffix of an ASCII (punycode) domain, e.g. `co.uk` for
/// `www.example.co.uk`. Unlisted top-level domains are public suffixes
/// (the default rule `*`).
pub fn public_suffix(domain: &str) -> Option<String> {
    let lower = domain.to_ascii_lowercase();
    let labels = labels(&lower)?;
    let len = public_suffix_len(&labels);
    Some(labels[labels.len() - len..].join("."))
}

/// The registrable domain ("eTLD+1") of an ASCII (punycode) domain, e.g.
/// `example.co.uk` for `www.example.co.uk`. `None` if the domain is itself
/// a public suffix (`co.uk`, `github.io`) or malformed.
///
/// <https://url.spec.whatwg.org/#host-registrable-domain>
pub fn registrable_domain(domain: &str) -> Option<String> {
    let lower = domain.to_ascii_lowercase();
    let labels = labels(&lower)?;
    let len = public_suffix_len(&labels);
    (labels.len() > len).then(|| labels[labels.len() - len - 1..].join("."))
}

impl Host {
    /// The host's registrable domain (`None` for IP addresses, opaque and
    /// empty hosts, and public suffixes).
    ///
    /// <https://url.spec.whatwg.org/#host-registrable-domain>
    pub fn registrable_domain(&self) -> Option<String> {
        match self {
            Host::Domain(d) => registrable_domain(d),
            _ => None,
        }
    }

    /// The host's public suffix (`None` for non-domain hosts).
    ///
    /// <https://url.spec.whatwg.org/#host-public-suffix>
    pub fn public_suffix(&self) -> Option<String> {
        match self {
            Host::Domain(d) => public_suffix(d),
            _ => None,
        }
    }

    /// Whether two hosts are "schemelessly same site": equal, or with equal
    /// non-null registrable domains.
    ///
    /// <https://html.spec.whatwg.org/multipage/browsers.html#schemelessly-same-site>
    pub fn is_schemelessly_same_site(&self, other: &Host) -> bool {
        if self == other {
            return true;
        }
        match (self.registrable_domain(), other.registrable_domain()) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
    }

    /// Whether `host_suffix` (a string, parsed as a host of a special URL)
    /// "is a registrable domain suffix of or is equal to" this host: equal
    /// to it, or a parent domain of it that is not a public suffix (the
    /// `document.domain` setter's check). Returns the parsed host when so.
    ///
    /// <https://html.spec.whatwg.org/multipage/browsers.html#is-a-registrable-domain-suffix-of-or-is-equal-to>
    pub fn registrable_domain_suffix(&self, host_suffix: &str) -> Option<Host> {
        if host_suffix.is_empty() {
            return None;
        }
        let host = Host::parse(host_suffix, false).ok()?;
        if host == *self {
            return Some(host);
        }
        let (Host::Domain(suffix), Host::Domain(original)) = (&host, self) else {
            return None;
        };
        let dotted = format!(".{suffix}");
        if !original.ends_with(&dotted) {
            return None;
        }
        // A public suffix, or a suffix of the original's public suffix.
        if public_suffix(suffix).is_none_or(|ps| ps == *suffix)
            || public_suffix(original).is_some_and(|ps| ps.ends_with(&dotted))
        {
            return None;
        }
        Some(host)
    }
}

/// A site: scheme plus registrable domain (or the whole host when it has
/// none, such as an IP address, `localhost` or a public suffix). The unit
/// of process isolation (SEC-001) and of `SameSite` cookies.
///
/// <https://html.spec.whatwg.org/multipage/browsers.html#site>
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Site {
    scheme: String,
    host: String,
}

impl Site {
    /// The site of a tuple origin's scheme and host.
    pub fn new(scheme: &str, host: &Host) -> Site {
        Site {
            scheme: scheme.to_ascii_lowercase(),
            host: host
                .registrable_domain()
                .unwrap_or_else(|| host.to_string()),
        }
    }

    /// Parses the serialization produced by [`Site`]'s `Display`
    /// (`scheme://host`), e.g. from a message.
    pub fn parse(s: &str) -> Option<Site> {
        let (scheme, host) = s.split_once("://")?;
        let valid_scheme = !scheme.is_empty()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        let valid_host = !host.is_empty()
            && host.len() <= 255
            && host
                .bytes()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b'/' | b'?' | b'#' | b'@'));
        (valid_scheme && valid_host).then(|| Site {
            scheme: scheme.to_ascii_lowercase(),
            host: host.to_ascii_lowercase(),
        })
    }

    /// The scheme.
    pub fn scheme(&self) -> &str {
        &self.scheme
    }

    /// The registrable domain, or the host if it has none.
    pub fn host(&self) -> &str {
        &self.host
    }
}

impl fmt::Display for Site {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}://{}", self.scheme, self.host)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Url;

    fn rd(d: &str) -> Option<String> {
        registrable_domain(d)
    }

    /// From the PSL's own test vectors (tests/test_psl.txt), ASCII subset.
    #[test]
    fn registrable_domains() {
        assert_eq!(rd("com"), None);
        assert_eq!(rd("example.com").as_deref(), Some("example.com"));
        assert_eq!(rd("b.example.com").as_deref(), Some("example.com"));
        assert_eq!(rd("a.b.example.com").as_deref(), Some("example.com"));
        assert_eq!(rd("uk.com"), None);
        assert_eq!(rd("example.uk.com").as_deref(), Some("example.uk.com"));
        assert_eq!(rd("b.example.uk.com").as_deref(), Some("example.uk.com"));
        assert_eq!(rd("test.ac").as_deref(), Some("test.ac"));
        // Wildcards and exceptions.
        assert_eq!(rd("er"), None);
        assert_eq!(rd("c.er"), None);
        assert_eq!(rd("b.c.er").as_deref(), Some("b.c.er"));
        assert_eq!(rd("a.b.c.er").as_deref(), Some("b.c.er"));
        assert_eq!(rd("city.kobe.jp").as_deref(), Some("city.kobe.jp"));
        assert_eq!(rd("www.city.kobe.jp").as_deref(), Some("city.kobe.jp"));
        assert_eq!(rd("c.kobe.jp"), None);
        assert_eq!(rd("ck"), None);
        assert_eq!(rd("test.ck"), None);
        assert_eq!(rd("b.test.ck").as_deref(), Some("b.test.ck"));
        assert_eq!(rd("www.ck").as_deref(), Some("www.ck"));
        assert_eq!(rd("www.www.ck").as_deref(), Some("www.ck"));
        // Unlisted TLD: default rule.
        assert_eq!(rd("example").as_deref(), None);
        assert_eq!(rd("example.example").as_deref(), Some("example.example"));
        assert_eq!(rd("b.example.example").as_deref(), Some("example.example"));
        // Multi-level and private-section suffixes.
        assert_eq!(rd("www.example.co.uk").as_deref(), Some("example.co.uk"));
        assert_eq!(rd("co.uk"), None);
        assert_eq!(rd("github.io"), None);
        assert_eq!(rd("user.github.io").as_deref(), Some("user.github.io"));
        assert_eq!(rd("a.user.github.io").as_deref(), Some("user.github.io"));
        // Case, trailing dot, malformed.
        assert_eq!(rd("WWW.Example.COM").as_deref(), Some("example.com"));
        assert_eq!(rd("www.example.com.").as_deref(), Some("example.com"));
        assert_eq!(rd(""), None);
        assert_eq!(rd(".com"), None);
        assert_eq!(rd("a..com"), None);
        // IDN rules are matched in punycode: 公司.cn / xn--55qx5d.cn.
        assert_eq!(rd("xn--55qx5d.cn"), None);
        assert_eq!(
            rd("shishi.xn--55qx5d.cn").as_deref(),
            Some("shishi.xn--55qx5d.cn")
        );
        assert_eq!(public_suffix("www.example.co.uk").as_deref(), Some("co.uk"));
    }

    #[test]
    fn sites_and_same_site() {
        let site = |u: &str| Url::parse(u).unwrap().origin().site().unwrap();
        assert_eq!(
            site("https://www.example.co.uk/x").to_string(),
            "https://example.co.uk"
        );
        assert_eq!(
            site("https://a.example.com/"),
            site("https://b.example.com:8443/")
        );
        assert_ne!(site("https://example.com/"), site("http://example.com/"));
        assert_ne!(site("https://a.github.io/"), site("https://b.github.io/"));
        assert_eq!(
            site("http://127.0.0.1:8000/").to_string(),
            "http://127.0.0.1"
        );
        assert_eq!(site("http://localhost:1/").to_string(), "http://localhost");
        assert_eq!(site("http://[::1]/").to_string(), "http://[::1]");
        assert!(Url::parse("data:,x").unwrap().origin().site().is_none());
        assert_eq!(
            Site::parse("https://example.com"),
            Some(site("https://example.com"))
        );
        assert_eq!(Site::parse("https://"), None);
        assert_eq!(Site::parse("https://a/b"), None);

        let o = |u: &str| Url::parse(u).unwrap().origin();
        assert!(o("https://a.example.com/").is_same_site(&o("https://b.example.com/")));
        assert!(!o("https://a.example.com/").is_same_site(&o("http://a.example.com/")));
        assert!(!o("https://a.github.io/").is_same_site(&o("https://b.github.io/")));
        assert!(o("https://example.com:1/").is_same_site(&o("https://example.com:2/")));
        let h = |s: &str| Url::parse(s).unwrap().host().cloned().unwrap();
        assert!(h("https://x.example.org/").is_schemelessly_same_site(&h("http://example.org/")));
    }
}

#[cfg(test)]
mod domain_suffix_tests {
    use super::*;
    use crate::Url;

    #[test]
    fn registrable_domain_suffix() {
        let h = |s: &str| Url::parse(s).unwrap().host().cloned().unwrap();
        let ok = |orig: &str, s: &str| h(orig).registrable_domain_suffix(s).map(|x| x.to_string());
        assert_eq!(
            ok("http://a.b.example.com/", "example.com").as_deref(),
            Some("example.com")
        );
        assert_eq!(
            ok("http://a.b.example.com/", "B.Example.COM").as_deref(),
            Some("b.example.com")
        );
        assert_eq!(
            ok("http://example.com/", "example.com").as_deref(),
            Some("example.com")
        );
        assert_eq!(ok("http://example.com/", "com"), None);
        assert_eq!(ok("http://example.com/", ".com"), None);
        assert_eq!(ok("http://example.com/", ""), None);
        assert_eq!(ok("http://example.com/", "ample.com"), None);
        assert_eq!(ok("http://www.example.co.uk/", "co.uk"), None);
        assert_eq!(ok("http://a.github.io/", "github.io"), None);
        assert_eq!(ok("http://web-platform.test/", "test"), None);
        assert_eq!(
            ok("http://www1.web-platform.test/", "web-platform.test").as_deref(),
            Some("web-platform.test")
        );
        assert_eq!(
            ok("http://127.0.0.1/", "127.0.0.1").as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(ok("http://127.0.0.1/", "0.0.1"), None);
        assert_eq!(ok("http://example.com/", "example.com:80"), None);
    }
}
