//! `Integrity-Policy`: documents and workers whose scripts or style sheets
//! must have integrity metadata, and where violations are reported.
//!
//! <https://w3c.github.io/webappsec-subresource-integrity/#integrity-policy-section>

use rustomium_url::Url;

use crate::Metadata;
use crate::fields::{Item, Member, get, parse_dictionary};

/// What a request is for, as far as the policy can block it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Destination {
    /// A script.
    Script,
    /// A style sheet.
    Style,
}

impl Destination {
    /// The Fetch name.
    pub fn as_str(self) -> &'static str {
        match self {
            Destination::Script => "script",
            Destination::Style => "style",
        }
    }
}

/// One policy; the default one blocks nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntegrityPolicy {
    script: bool,
    style: bool,
    endpoints: Vec<String>,
}

impl IntegrityPolicy {
    /// Parses the value of an `Integrity-Policy` header.
    pub fn parse(header: &str) -> IntegrityPolicy {
        let Some(members) = parse_dictionary(header) else {
            return IntegrityPolicy::default();
        };
        let tokens = |name: &str| -> Option<Vec<&str>> {
            let Member::List(items, _) = get(&members, name)? else {
                return Some(Vec::new());
            };
            Some(
                items
                    .iter()
                    .filter_map(|(item, _)| match item {
                        Item::Token(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect(),
            )
        };
        // Metadata in the request ("inline") is the only source there is.
        let inline = tokens("sources").is_none_or(|s| s.contains(&"inline"));
        let blocked = tokens("blocked-destinations").unwrap_or_default();
        IntegrityPolicy {
            script: inline && blocked.contains(&"script"),
            style: inline && blocked.contains(&"style"),
            endpoints: tokens("endpoints")
                .unwrap_or_default()
                .into_iter()
                .map(str::to_owned)
                .collect(),
        }
    }

    /// Whether requests for `destination` need integrity metadata.
    pub fn covers(&self, destination: Destination) -> bool {
        match destination {
            Destination::Script => self.script,
            Destination::Style => self.style,
        }
    }

    /// The names of the endpoints violations are reported to.
    pub fn endpoints(&self) -> &[String] {
        &self.endpoints
    }
}

/// The integrity policies of a document or worker, with its reporting
/// endpoints.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Policies {
    /// `Integrity-Policy`.
    pub enforced: IntegrityPolicy,
    /// `Integrity-Policy-Report-Only`.
    pub report_only: IntegrityPolicy,
    /// `Reporting-Endpoints`: names and URLs.
    pub endpoints: Vec<(String, String)>,
}

impl Policies {
    /// The policies of the response for `url` with these headers (the
    /// lines of each joined with `, `).
    pub fn from_headers(url: &str, header: &dyn Fn(&str) -> Option<String>) -> Policies {
        let policy = |name| {
            header(name)
                .map(|v| IntegrityPolicy::parse(&v))
                .unwrap_or_default()
        };
        Policies {
            enforced: policy("integrity-policy"),
            report_only: policy("integrity-policy-report-only"),
            endpoints: header("reporting-endpoints")
                .map(|v| reporting_endpoints(url, &v))
                .unwrap_or_default(),
        }
    }

    /// Whether a request may need a check ([`Policies::verdict`]).
    pub fn is_empty(&self) -> bool {
        let nothing = |p: &IntegrityPolicy| !p.script && !p.style;
        nothing(&self.enforced) && nothing(&self.report_only)
    }

    /// "Should request be blocked by integrity policy": whether the
    /// enforced and the report-only policy are violated by a request for
    /// `url`, made with CORS or not, with this integrity metadata.
    pub fn verdict(
        &self,
        destination: Destination,
        url: &str,
        cors: bool,
        integrity: &str,
    ) -> (bool, bool) {
        let scheme = url.split(':').next().unwrap_or_default();
        let local = ["about", "blob", "data"]
            .iter()
            .any(|s| scheme.eq_ignore_ascii_case(s));
        if self.is_empty() || local || (cors && !Metadata::parse(integrity).is_empty()) {
            return (false, false);
        }
        (
            self.enforced.covers(destination),
            self.report_only.covers(destination),
        )
    }

    /// The URLs of the endpoints of `policy` that the response defined.
    pub fn endpoints_of(&self, policy: &IntegrityPolicy) -> Vec<String> {
        policy
            .endpoints
            .iter()
            .filter_map(|name| get(&self.endpoints, name).cloned())
            .collect()
    }
}

/// Parses `Reporting-Endpoints` of the response for `url`. Insecure
/// responses define none, and insecure endpoints are left out.
pub fn reporting_endpoints(url: &str, header: &str) -> Vec<(String, String)> {
    let (Ok(base), Some(members)) = (Url::parse(url), parse_dictionary(header)) else {
        return Vec::new();
    };
    if !trustworthy(&base) {
        return Vec::new();
    }
    members
        .into_iter()
        .filter_map(|(name, member)| match member {
            Member::Item(Item::String(endpoint), _) => {
                let endpoint = base.join(&endpoint).ok()?;
                trustworthy(&endpoint).then(|| (name, endpoint.href()))
            }
            _ => None,
        })
        .collect()
}

/// Whether the origin of `url` is potentially trustworthy.
pub fn trustworthy(url: &Url) -> bool {
    let host = url.hostname();
    match url.scheme() {
        "https" | "wss" => true,
        "http" | "ws" => {
            host == "localhost"
                || host.ends_with(".localhost")
                || host == "[::1]"
                || (host.starts_with("127.") && host.parse::<std::net::Ipv4Addr>().is_ok())
        }
        _ => false,
    }
}

/// "Strip URL for use in reports".
pub fn strip_for_reports(url: &str) -> String {
    let Ok(url) = Url::parse(url) else {
        return String::new();
    };
    if !matches!(url.scheme(), "http" | "https") {
        return url.scheme().to_owned();
    }
    let mut url = url.without_fragment();
    url.set_username("");
    url.set_password("");
    url.href()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocks(header: &str) -> (bool, bool) {
        let p = IntegrityPolicy::parse(header);
        (p.covers(Destination::Script), p.covers(Destination::Style))
    }

    #[test]
    fn headers() {
        assert_eq!(blocks("blocked-destinations=(script)"), (true, false));
        assert_eq!(blocks("blocked-destinations=(style script)"), (true, true));
        assert_eq!(
            blocks("blocked-destinations=(script), sources=(inline)"),
            (true, false)
        );
        for nothing in [
            "",
            "blocked-destinations=script",
            "blocked-destinations=(\"script\")",
            "blocked-destinations=(script",
            "blocked-destinations=(script,style)",
            "blocked-destinations=(image)",
            "blocked-destinations=(script), sources=(telepathy)",
            "blocked-destinations=(script), sources=(invalid",
        ] {
            assert_eq!(blocks(nothing), (false, false), "{nothing}");
        }
    }

    #[test]
    fn verdicts() {
        let p = Policies {
            enforced: IntegrityPolicy::parse("blocked-destinations=(script)"),
            report_only: IntegrityPolicy::parse("blocked-destinations=(script style)"),
            endpoints: Vec::new(),
        };
        let digest = "sha256-AAAA";
        let url = "https://a.test/x";
        use Destination::{Script, Style};
        assert_eq!(p.verdict(Script, url, true, ""), (true, true));
        assert_eq!(p.verdict(Style, url, true, ""), (false, true));
        assert_eq!(p.verdict(Script, url, true, digest), (false, false));
        assert_eq!(p.verdict(Script, url, false, digest), (true, true));
        assert_eq!(p.verdict(Script, url, true, "foobar-AAAA"), (true, true));
        assert_eq!(p.verdict(Script, "data:,x", false, ""), (false, false));
        assert_eq!(p.verdict(Script, "about:blank", false, ""), (false, false));
        assert_eq!(
            Policies::default().verdict(Script, url, false, ""),
            (false, false)
        );
    }

    #[test]
    fn endpoints() {
        let from = |url: &str| {
            Policies::from_headers(url, &|name| match name {
                "integrity-policy" => Some("endpoints=(b none a)".to_owned()),
                "reporting-endpoints" => {
                    Some(r#"a="/r?x=1", b="https://b.test/", c="http://c.test/", d=1"#.to_owned())
                }
                _ => None,
            })
        };
        let p = from("https://a.test/dir/page");
        assert_eq!(p.endpoints.len(), 2);
        assert_eq!(
            p.endpoints_of(&p.enforced),
            ["https://b.test/", "https://a.test/r?x=1"]
        );
        assert!(from("http://a.test/").endpoints.is_empty());
        assert_eq!(from("http://127.0.0.1:80/").endpoints.len(), 2);
    }

    #[test]
    fn urls_in_reports() {
        assert_eq!(
            strip_for_reports("https://u:p@a.test/x?y#z"),
            "https://a.test/x?y"
        );
        assert_eq!(strip_for_reports("data:text/plain,x"), "data");
        assert_eq!(strip_for_reports("about:blank"), "about");
    }
}
